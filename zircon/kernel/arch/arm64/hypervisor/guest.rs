// Copyright 2017 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! ARM64 hypervisor `Guest` implementation.
//!
//! Layouts shared with the C++ `<arch/hypervisor.h>` header are asserted at compile time against
//! the definitions bindgen generates (the `guest_bindings` crate).

use core::mem::{align_of, offset_of, size_of};
use core::pin::Pin;
use fbl::{Recyclable, RefPtr, UniquePtr};
use guest_bindings as bindings;
use id_allocator::IdAllocator;
use pin_init::{PinInit, pin_data, pin_init, pinned_drop};
use zr::static_assert;
use zx_status::Status;
use zx_types::{ZX_GUEST_TRAP_BELL, ZX_GUEST_TRAP_IO, ZX_GUEST_TRAP_MEM, zx_gpaddr_t, zx_vaddr_t};

use super::el2_cpu_state_ffi::{alloc_vmid, free_vmid};
use crate::arch_rs::arm64::{arm64_get_boot_el, arm64_mmu_features_vhe};
use crate::arch_rs::ops::num_spinlocks_held;
use crate::arch_rs::{blocking_disallowed, ints_disabled};
use crate::gic_common::gic_get_gicv;
use crate::hypervisor::aspace::GuestPhysicalAspace;
use crate::hypervisor::trap_map::TrapMap;
use crate::ksync_kernel::TrackedMutex;
use crate::object::PortDispatcher;
use crate::vm::vm_address_region::VmAddressRegion;

const GICV_ADDRESS: zx_gpaddr_t = 0x8_0000_1000;
const GICV_SIZE: usize = 0x2000;

/// Returns the size in bytes of the field projected from `S` by `f`.
const fn field_size<S, T>(_: fn(&S) -> &T) -> usize {
    size_of::<T>()
}

/// Returns the alignment in bytes of the field projected from `S` by `f`.
const fn field_align<S, T>(_: fn(&S) -> &T) -> usize {
    align_of::<T>()
}

/// Asserts that the field `$field` of the Rust struct `$ty` has the same offset, size and
/// alignment as the field `$cpp_field` of the bindgen-generated struct `$cpp_ty`.
macro_rules! static_assert_field_layout {
    ($ty:ty, $field:ident, $cpp_ty:ty, $cpp_field:ident) => {
        static_assert!(offset_of!($ty, $field) == offset_of!($cpp_ty, $cpp_field));
        static_assert!(
            field_size::<$ty, _>(|s| &s.$field) == field_size::<$cpp_ty, _>(|s| &s.$cpp_field)
        );
        static_assert!(
            field_align::<$ty, _>(|s| &s.$field) == field_align::<$cpp_ty, _>(|s| &s.$cpp_field)
        );
    };
}

/// Maximum VCPUs per guest.
pub const MAX_GUEST_VCPUS: usize = 8;

static_assert!(MAX_GUEST_VCPUS == bindings::Guest_kMaxGuestVcpus);

/// VPIDs of a guest's VCPUs are allocated in the range [`MIN_VPID`, `MAX_VPID`).
const MIN_VPID: usize = 0;
const MAX_VPID: usize = MAX_GUEST_VCPUS;
const VPID_BITMAP_WORDS: usize = MAX_VPID.div_ceil(usize::BITS as usize);

/// Allocates the VPIDs of a guest's VCPUs.
///
/// The C++ `VpidAllocator` in `<arch/hypervisor.h>` is a facade over this type.
pub(super) type VpidAllocator =
    IdAllocator<u16, TrackedMutex, MAX_VPID, MIN_VPID, VPID_BITMAP_WORDS>;

// `VpidAllocator::init` only fails if the largest VPID does not fit in a `u16`.
static_assert!(MAX_VPID - 1 <= u16::MAX as usize);

// The C++ `VpidAllocator` facade stores the Rust `VpidAllocator` in place.
static_assert!(size_of::<VpidAllocator>() == size_of::<bindings::VpidAllocator>());
static_assert!(align_of::<VpidAllocator>() == align_of::<bindings::VpidAllocator>());

/// Represents a guest within the hypervisor.
///
/// The C++ `Guest` in `<arch/hypervisor.h>` is a layout-compatible view of this type, through which
/// C++ `Vcpu` accesses its guest. C++ must only mutate the guest through Rust exports that take
/// shared references and rely on interior mutability, as Rust may hold a `&Guest` concurrently.
///
/// Dropping a guest drops `gpa` (calling `VmAspace::destroy()` to unmap and flush Stage-2
/// mappings, and destroying `ArmArchVmAspace` immediately if no `VmAddressRegion` handle outlives
/// the guest) before freeing `vmid` (`free_vmid`) and dropping the remaining fields.
///
/// # Safety-usable invariant
///
/// Any live `Guest` returned by [`Guest::create`] guarantees:
///
/// - The kernel is executing at EL2 with `FEAT_VHE` enabled (`arm64_get_boot_el() >= 2 &&
///   arm64_mmu_features_vhe()`).
/// - `El2CpuState` is active with `VTCR_EL2` (including `VTCR_EL2.VS` matching `vmid`'s width)
///   configured and `kMaintenanceVector` unmasked on all CPUs online at creation (and on all
///   online CPUs provided no CPU hotplug or cold secondary-CPU bringup occurs while guests are
///   active; see TODO on `alloc_vmid`), and remains active until `Guest` is dropped.
/// - A GIC hardware interface is registered (`arm_gic_hw_interface_register`).
/// - `gpa.arch_aspace()` is an initialized guest Stage-2 (`ARCH_ASPACE_FLAG_GUEST`) `ArchVmAspace`
///   assigned a valid, unique non-zero VMID (`vmid`).
#[pin_data(PinnedDrop)]
#[derive(Recyclable)]
#[repr(C)]
pub struct Guest {
    // Safety invariant: Holds a currently allocated, unfreed VMID returned by `alloc_vmid()` that
    // is assigned exclusively to `gpa` and freed only in `PinnedDrop::drop` after `gpa` is
    // destroyed and released.
    vmid: u16,
    // Safety invariant: Initialized on construction and destroyed in `PinnedDrop::drop` (by
    // assigning `GuestPhysicalAspace::default()`) before `free_vmid(vmid)`.
    gpa: GuestPhysicalAspace,
    #[pin]
    traps: TrapMap,
    #[pin]
    vpid_allocator: VpidAllocator,
}

static_assert!(size_of::<Guest>() == size_of::<bindings::Guest>());
static_assert!(align_of::<Guest>() == align_of::<bindings::Guest>());
static_assert_field_layout!(Guest, vmid, bindings::Guest, vmid_);
static_assert_field_layout!(Guest, gpa, bindings::Guest, gpa_);
static_assert_field_layout!(Guest, traps, bindings::Guest, traps_);
static_assert_field_layout!(Guest, vpid_allocator, bindings::Guest, vpid_allocator_);

impl Guest {
    fn init(vmid: u16, gpa: GuestPhysicalAspace) -> impl PinInit<Self, Status> {
        pin_init!(Self {
            vmid,
            gpa,
            traps <- TrapMap::new(),
            vpid_allocator <- VpidAllocator::init(),
        }? Status)
    }

    /// Creates a guest.
    ///
    /// # Safety-usable invariant
    ///
    /// On `Ok(guest)`, `guest` satisfies the [`Guest`] type invariants: the kernel is executing at
    /// EL2 with `FEAT_VHE` enabled, `El2CpuState` is active with `VTCR_EL2` (matching `vmid`'s
    /// width) and `kMaintenanceVector` configured on all CPUs online at creation (assuming no CPU
    /// hotplug or cold secondary-CPU bringup while guests are active; see TODO on `alloc_vmid`), a
    /// GIC hardware interface is registered, and `gpa.arch_aspace()` is assigned a valid, unique
    /// non-zero VMID.
    pub fn create() -> Result<Pin<UniquePtr<Guest>>, Status> {
        // Check that the CPU supports VHE.
        if arm64_get_boot_el() < 2 || !arm64_mmu_features_vhe() {
            return Err(Status::NOT_SUPPORTED);
        }
        assert!(!ints_disabled() && !blocking_disallowed() && num_spinlocks_held() == 0);

        // SAFETY:
        // - `arm64_get_boot_el() >= 2 && arm64_mmu_features_vhe()` was checked above.
        // - The assertion above guarantees a normal thread context (`!ints_disabled()`,
        //   `!blocking_disallowed()`, and no spinlocks held).
        // - `Guest::create` is only invoked from userspace syscalls or kernel unit tests after
        //   `platform_driver_handoff_early` / `platform_driver_handoff_post_vm` (which register
        //   the GIC with `pdev_interrupt` and `arm_gic_hw_interface_register`) and
        //   `LK_INIT_LEVEL_SMP_READY` have completed so all boot CPUs are online (CPU hotplug and
        //   cold secondary-CPU bringup are not used while guests are active; see TODO on
        //   `alloc_vmid`).
        let vmid = unsafe { alloc_vmid() }?;
        let guest = (|| {
            let gpa = GuestPhysicalAspace::create()?;
            // SAFETY:
            // - By `GuestPhysicalAspace::create`'s `# Safety-usable invariant`, `gpa` exclusively
            //   owns a freshly initialized, undestroyed guest (`ARCH_ASPACE_FLAG_GUEST`)
            //   `ArchVmAspace` with no mappings installed yet and no concurrent operations on
            //   `gpa.arch_aspace()`.
            // - `arm64_get_boot_el() >= 2 && arm64_mmu_features_vhe()` checked above guarantees the
            //   kernel is executing at EL2 with `FEAT_VHE` enabled.
            // - By `alloc_vmid()`'s postconditions, `vmid` is a freshly allocated, non-zero VMID
            //   within the active hardware VMID width (`VTCR_EL2.VS`).
            // - `vmid` is not reassigned to another guest until `gpa` is dropped (either on early
            //   error return or in `PinnedDrop::drop` before `free_vmid`), which runs
            //   `VmAspace::destroy()` to unmap and flush all Stage-2 mappings before `vmid` can be
            //   reused (deferred `ArmArchVmAspace::destroy()` if a `VmAddressRegion` handle
            //   outlives `Guest` only runs a benign redundant `arm64_el2_tlbi_vmid` on `vmid`).
            unsafe { gpa.arch_aspace().arch_set_asid(vmid) };

            kalloc::Box::try_pin_init(Self::init(vmid, gpa))
        })()
        .inspect_err(|_| {
            // SAFETY: `vmid` was just allocated by `alloc_vmid` above, has not yet been freed, no
            // `Vcpu` has been created before `guest` is constructed, any `gpa` created above is
            // already dropped before this cleanup runs, and the assertion above verified normal
            // thread context.
            unsafe { free_vmid(vmid) }.expect("failed to free VMID");
        })?;

        // SAFETY: Only the pointer to the guest moves, not the guest, and the guest is pinned again
        // below.
        let guest = unsafe { Pin::into_inner_unchecked(guest) };
        // SAFETY: `kalloc::Box::into_raw` returns a valid, non-null pointer that is the sole owner
        // of the guest, and `Recyclable for Guest` frees the guest as a `kalloc::Box`.
        let guest = unsafe { UniquePtr::from_raw(kalloc::Box::into_raw(guest)) };
        // SAFETY: `guest` was pinned in place above and nothing moved or dropped it since
        // `Pin::into_inner_unchecked`. `UniquePtr`'s `Deref`, `DerefMut`, and `Drop`
        // (`Recyclable::recycle`, which reclaims the `kalloc::Box` in place) never move the
        // pointee out and drop it in place before deallocation.
        let guest = unsafe { Pin::new_unchecked(guest) };

        // If `gic_get_gicv` returns `Ok(gicv_paddr)`, we are running GICv2 and need to map GICV. If
        // it returns `Err(Status::NOT_FOUND)`, we are running GICv3. `Guest::create` only runs
        // after `platform_driver_handoff_post_vm` (`arm_gic_hw_interface_register`) and in a
        // normal blockable thread context (asserted above) for `vaddr_to_paddr` on GICv2.
        match gic_get_gicv() {
            Ok(gicv_paddr) => {
                guest.gpa.map_interrupt_controller(GICV_ADDRESS, gicv_paddr, GICV_SIZE)?;
            }
            Err(Status::NOT_FOUND) => {}
            Err(status) => return Err(status),
        }

        Ok(guest)
    }

    /// Sets a trap on the guest within the specified address range.
    pub fn set_trap(
        &self,
        kind: u32,
        addr: zx_vaddr_t,
        len: usize,
        port: Option<RefPtr<PortDispatcher>>,
        key: u64,
    ) -> Result<(), Status> {
        match kind {
            ZX_GUEST_TRAP_MEM => {
                if port.is_some() {
                    return Err(Status::INVALID_ARGS);
                }
            }
            ZX_GUEST_TRAP_BELL => {
                if port.is_none() {
                    return Err(Status::INVALID_ARGS);
                }
            }
            ZX_GUEST_TRAP_IO => return Err(Status::NOT_SUPPORTED),
            _ => return Err(Status::INVALID_ARGS),
        }

        if !page::is_page_rounded(addr) || !page::is_page_rounded(len) {
            return Err(Status::INVALID_ARGS);
        }
        self.gpa.unmap_range(addr, len)?;
        self.traps.insert_trap(kind, addr, len, port, key)
    }

    /// Returns the root `VmAddressRegion` of the guest physical address space.
    pub fn root_vmar(&self) -> RefPtr<VmAddressRegion> {
        self.gpa.root_vmar()
    }

    /// Returns a mutable raw pointer to this `Guest`, for passing to `cpp_vcpu_create`.
    ///
    /// C++ never writes to the guest directly: it only reads its fields, or mutates its state
    /// through Rust exports that take shared references and rely on interior mutability.
    // TODO(https://fxbug.dev/572853263): Remove once `vcpu.cc` is ported to Rust.
    #[inline]
    pub fn as_ffi_mut(this: &Pin<UniquePtr<Self>>) -> *mut Self {
        // SAFETY: `Pin<P>` is `#[repr(transparent)]` over `P`, and `UniquePtr::as_ptr` only
        // reads the raw pointer without moving or dereferencing the pinned `UniquePtr<Self>`.
        UniquePtr::as_ptr(unsafe { &*core::ptr::from_ref(this).cast::<UniquePtr<Self>>() })
            .cast_mut()
    }
}

#[pinned_drop]
impl PinnedDrop for Guest {
    fn drop(self: Pin<&mut Self>) {
        assert!(!ints_disabled() && !blocking_disallowed() && num_spinlocks_held() == 0);
        let this = self.project();
        let vmid = *this.vmid;
        // Destroy and release `gpa` before freeing `vmid`. Assigning
        // `GuestPhysicalAspace::default()` drops the live `GuestPhysicalAspace`
        // (`VmAspace::destroy()`), unmapping and flushing Stage-2 mappings via
        // `ConsistencyManager` before returning; `ArmArchVmAspace::destroy()`
        // (`arm64_el2_tlbi_vmid`) runs in `VmAspace::drop`, either immediately or once the last
        // `RefPtr<VmAspace>` drops if a `VmAddressRegion` handle outlives `Guest`.
        *this.gpa = GuestPhysicalAspace::default();
        // SAFETY: `vmid` was allocated by `alloc_vmid` in `Guest::create`, has not yet been freed,
        // `gpa` has been destroyed above, `crate::object::Vcpu::create`'s `# Safety` contract
        // requires all `Vcpu`s referencing this `Guest` to be destroyed before `Guest` is dropped,
        // and the assertion above verified normal thread context.
        unsafe { free_vmid(vmid) }.expect("failed to free VMID");
    }
}

/// Unit tests for `Guest` and `VpidAllocator`.
#[cfg(ktest)]
#[unittest::suite(name = "arm64_hypervisor_guest")]
mod tests {
    use super::{Guest, MAX_GUEST_VCPUS, VpidAllocator};
    use crate::object::PortDispatcher;
    use crate::vm::arch_vm_aspace::{ARCH_MMU_FLAG_PERM_READ, ARCH_MMU_FLAG_PERM_WRITE};
    use crate::vm::pmm;
    use crate::vm::scanner::AutoVmScannerDisable;
    use crate::vm::vm_address_region::flag as vmar_flag;
    use crate::vm::vm_object::VmObjectInterface;
    use crate::vm::vm_object_paged::VmObjectPaged;
    use pin_init::stack_try_pin_init;
    use unittest::{
        assert_lt, assert_ok, expect_eq, expect_err, expect_false, expect_ok, unwrap_ok,
    };
    use zx_status::Status;
    use zx_types::{ZX_GUEST_TRAP_BELL, ZX_GUEST_TRAP_IO, ZX_GUEST_TRAP_MEM};

    /// Verifies allocating and freeing VPIDs across `[0, MAX_GUEST_VCPUS)`.
    #[test]
    fn vpid_allocator() {
        stack_try_pin_init!(let allocator = VpidAllocator::init());
        let allocator = unwrap_ok!(allocator);

        let mut allocated = [false; MAX_GUEST_VCPUS];
        for _ in 0..MAX_GUEST_VCPUS {
            let vpid = unwrap_ok!(allocator.try_alloc());
            assert_lt!(vpid as usize, MAX_GUEST_VCPUS);
            expect_false!(allocated[vpid as usize]);
            allocated[vpid as usize] = true;
        }
        expect_err!(allocator.try_alloc(), Status::NO_RESOURCES);

        // A VPID at or beyond `MAX_GUEST_VCPUS` cannot be freed.
        expect_err!(allocator.free(MAX_GUEST_VCPUS as u16), Status::INVALID_ARGS);

        // A freed VPID can be allocated again, but not freed twice.
        assert_ok!(allocator.free(0));
        expect_err!(allocator.free(0), Status::INVALID_ARGS);
        let vpid = unwrap_ok!(allocator.try_alloc());
        expect_eq!(vpid, 0);
    }

    /// Verifies `Guest::set_trap` argument validation, unmapping, and trap insertion.
    #[test]
    fn guest_set_trap() {
        let guest = match Guest::create() {
            Err(Status::NOT_SUPPORTED) => return true,
            guest => unwrap_ok!(guest, "Failed to create Guest"),
        };

        let (port_handle, _) = unwrap_ok!(PortDispatcher::create(0));
        let port = port_handle.dispatcher();

        // `ZX_GUEST_TRAP_IO` is not supported on ARM64.
        expect_err!(
            guest.set_trap(ZX_GUEST_TRAP_IO, 0, page::SIZE, None, 0),
            Status::NOT_SUPPORTED
        );
        // Unknown trap kinds are rejected.
        expect_err!(guest.set_trap(u32::MAX, 0, page::SIZE, None, 0), Status::INVALID_ARGS);

        // `ZX_GUEST_TRAP_MEM` requires `port` to be `None`; `ZX_GUEST_TRAP_BELL` requires `Some`.
        expect_err!(
            guest.set_trap(ZX_GUEST_TRAP_MEM, 0, page::SIZE, Some(port.clone()), 0),
            Status::INVALID_ARGS
        );
        expect_err!(
            guest.set_trap(ZX_GUEST_TRAP_BELL, 0, page::SIZE, None, 0),
            Status::INVALID_ARGS
        );

        // Unaligned `addr` or `len`, or zero `len`, is rejected.
        expect_err!(
            guest.set_trap(ZX_GUEST_TRAP_MEM, 1, page::SIZE, None, 0),
            Status::INVALID_ARGS
        );
        expect_err!(guest.set_trap(ZX_GUEST_TRAP_MEM, 0, 1, None, 0), Status::INVALID_ARGS);
        expect_err!(guest.set_trap(ZX_GUEST_TRAP_MEM, 0, 0, None, 0), Status::INVALID_ARGS);

        // Map a committed page at GPA 0x1000, then verify `set_trap` unmaps it and inserts the
        // trap.
        let vmo = unwrap_ok!(VmObjectPaged::create(pmm::ALLOC_FLAG_ANY, 0, page::SIZE as u64));
        unwrap_ok!(vmo.commit_range(0, vmo.size()));
        let mapping = unwrap_ok!(guest.root_vmar().create_vm_mapping_no_overwrite(
            page::SIZE,
            page::SIZE,
            0,
            vmar_flag::SPECIFIC,
            VmObjectPaged::into_vm_object(vmo),
            0,
            ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_PERM_WRITE,
        ));
        // Disable the VM scanner so page harvesting cannot unmap the test mapping concurrently
        // between `map_range` and `arch_aspace().query`.
        let _scanner_disable = AutoVmScannerDisable::new();
        unwrap_ok!(mapping.mapping.map_range(0, page::SIZE, true, false));
        expect_ok!(guest.gpa.arch_aspace().query(page::SIZE).map(|_| ()));

        expect_ok!(guest.set_trap(ZX_GUEST_TRAP_MEM, page::SIZE, page::SIZE, None, 0x11));
        expect_err!(guest.gpa.arch_aspace().query(page::SIZE), Status::NOT_FOUND);
        let mem_trap = unwrap_ok!(guest.traps.find_trap(ZX_GUEST_TRAP_MEM, page::SIZE));
        expect_eq!(mem_trap.kind(), ZX_GUEST_TRAP_MEM);
        expect_eq!(mem_trap.key(), 0x11);
        expect_ok!(guest.set_trap(
            ZX_GUEST_TRAP_BELL,
            page::SIZE * 2,
            page::SIZE,
            Some(port.clone()),
            0x22,
        ));
        let bell_trap = unwrap_ok!(guest.traps.find_trap(ZX_GUEST_TRAP_BELL, page::SIZE * 2));
        expect_eq!(bell_trap.kind(), ZX_GUEST_TRAP_BELL);
        expect_eq!(bell_trap.key(), 0x22);
    }
}
