// Copyright 2017 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Guests of the x86 hypervisor.

use core::pin::Pin;
use fbl::{Recyclable, RefPtr, UniquePtr};
use id_allocator::IdAllocator;
use pin_init::{PinInit, pin_data, pin_init};
use zr::static_assert;
use zx_status::Status;
use zx_types::{ZX_GUEST_TRAP_BELL, ZX_GUEST_TRAP_IO, ZX_GUEST_TRAP_MEM, zx_vaddr_t};

use super::svm::cpu_state::SvmInfo;
use super::svm::guest::SvmGuestState;
use super::vmx::guest::VmxGuestState;
use crate::arch_rs::x86::feature::{X86_FEATURE_VMX, x86_feature_test};
use crate::arch_rs::x86::mmu::{X86ArchVmAspace, guest_uses_npt};
use crate::hypervisor::aspace::GuestPhysicalAspace;
use crate::hypervisor::trap_map::TrapMap;
use crate::ksync_kernel::TrackedMutex;
use crate::object::PortDispatcher;
use crate::vm::vm_address_region::VmAddressRegion;

/// Maximum VCPUs per guest.
pub(super) const MAX_GUEST_VCPUS: usize = 64;

/// VCPU IDs (used as VPIDs on VMX) of a guest's VCPUs are allocated in the range
/// [`MIN_VPID`, `MAX_VPID`). ID 0 is reserved for the host.
const MIN_VPID: usize = 1;
const MAX_VPID: usize = MAX_GUEST_VCPUS + 1;
const VPID_BITMAP_WORDS: usize = MAX_VPID.div_ceil(usize::BITS as usize);

/// Allocates the 1-based VCPU IDs / VPIDs of a guest's VCPUs.
type VpidAllocator = IdAllocator<u16, TrackedMutex, MAX_VPID, MIN_VPID, VPID_BITMAP_WORDS>;

// `VpidAllocator::init` only fails if the largest VPID does not fit in a `u16`.
static_assert!(MAX_VPID - 1 <= u16::MAX as usize);

/// Hardware virtualization backend state owned by a [`Guest`].
pub(super) enum GuestBackend {
    /// Intel VMX guest state.
    Vmx(VmxGuestState),
    /// AMD SVM guest state.
    Svm(SvmGuestState),
}

/// Represents a guest within the hypervisor.
///
/// `backend` is declared first so that dropping a guest tears down its hardware backend state
/// (`free_vmx_state` or `free_svm_state`) before dropping `gpa`, `traps`, and `vpid_allocator`.
///
/// # Safety-usable invariant
///
/// Any live `Guest` returned by [`Guest::create`] guarantees:
///
/// - When `backend` is `GuestBackend::Vmx(vmx)`: every CPU supports VMX
///   (`x86_feature_test(X86_FEATURE_VMX)`), and `vmx` holds an active reference on the per-CPU VMX
///   state, keeping VMXON active on all online CPUs (assuming no CPU hotplug while guests are
///   active; see TODO on `alloc_vmx_state`) with `VmxInfo::vmx_controls` verified, and owns an
///   allocated 4-KiB MSR bitmaps page, until `Guest` is dropped.
/// - When `backend` is `GuestBackend::Svm(svm)`: every CPU supports SVM
///   (`x86_feature_test(X86_FEATURE_SVM)`) with verified [`SvmInfo`] (`revision >= 1`,
///   `nasid >= 2`, `NP`, `NRIPS`, `DecodeAssists`), and `svm` holds an active reference on the
///   per-CPU SVM state (`EFER.SVME`, `VM_HSAVE_PA`, and per-CPU host VMCB pages active on all
///   online CPUs, assuming no CPU hotplug while guests are active), and owns allocated 12-KiB IOPM
///   and 8-KiB MSRPM pages, until `Guest` is dropped.
/// - `LK_INIT_LEVEL_KERNEL` initialization has completed (pre-existing assumption of
///   `Guest::create`, which is only invoked from userspace syscalls or kernel unit tests).
#[pin_data]
#[derive(Recyclable)]
pub struct Guest {
    backend: GuestBackend,
    gpa: GuestPhysicalAspace,
    #[pin]
    traps: TrapMap,
    #[pin]
    vpid_allocator: VpidAllocator,
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<VmxGuestState>();
    assert_send_sync::<SvmGuestState>();
    assert_send_sync::<GuestBackend>();
};

impl Guest {
    fn init(backend: GuestBackend, gpa: GuestPhysicalAspace) -> impl PinInit<Self, Status> {
        pin_init!(Self {
            backend,
            gpa,
            traps <- TrapMap::new(),
            vpid_allocator <- VpidAllocator::init(),
        }? Status)
    }

    /// Creates a guest.
    ///
    /// # Safety-usable invariant
    ///
    /// On `Ok(guest)`, `guest` satisfies the [`Guest`] type invariants for its active
    /// [`GuestBackend`] (`Vmx` or `Svm`): the hardware backend is active on all online CPUs until
    /// `guest` is dropped (assuming no CPU hotplug while guests are active), its permission maps
    /// are allocated, and `LK_INIT_LEVEL_KERNEL` initialization has completed (pre-existing
    /// assumption of `Guest::create`).
    pub fn create() -> Result<Pin<UniquePtr<Guest>>, Status> {
        // Match `X86ArchVmAspace`'s guest page-table selection via `guest_uses_npt()` (preferring
        // Intel VMX/EPT when both VMX and SVM are advertised) and verify required SVM features
        // before allocating the guest physical address space.
        let (gpa, backend) = if guest_uses_npt() {
            SvmInfo::read()?;
            let gpa = GuestPhysicalAspace::create()?;
            // SAFETY: `gpa.arch_aspace()` is structurally pinned inside `gpa`'s `VmAspace` for
            // the lifetime of `gpa` and stays valid for this read-only `is_npt()` check.
            assert!(
                unsafe { X86ArchVmAspace::from_arch_aspace(Pin::new_unchecked(gpa.arch_aspace())) }
                    .is_npt(),
                "SVM guest physical address space must use NptPolicy"
            );
            // SAFETY: `SvmInfo::read()` succeeded above, `Guest::create` is only invoked from
            // userspace syscalls or kernel unit tests after `LK_INIT_LEVEL_KERNEL` initialization
            // has completed, and CPU hotplug does not unplug or hotplug-online CPUs across
            // `SvmGuestState::create` (including failure rollback) through `SvmGuestState::drop`.
            // Every `Vcpu` must be dropped before its `Guest` (`Vcpu::create`).
            let svm = unsafe { SvmGuestState::create() }?;
            (gpa, GuestBackend::Svm(svm))
        } else if x86_feature_test(X86_FEATURE_VMX) {
            let gpa = GuestPhysicalAspace::create()?;
            // SAFETY: `x86_feature_test(X86_FEATURE_VMX)` succeeded above, `Guest::create` is
            // only invoked from userspace syscalls or kernel unit tests after
            // `LK_INIT_LEVEL_KERNEL` initialization has completed, and CPU hotplug does not unplug
            // CPUs across `VmxGuestState::create` (including failure rollback) through
            // `VmxGuestState::drop` (see TODO on `alloc_vmx_state`). Every `Vcpu` must be dropped
            // (having `VMCLEAR`ed its VMCS) before its `Guest` (`Vcpu::create`).
            let vmx = unsafe { VmxGuestState::create(&gpa) }?;
            (gpa, GuestBackend::Vmx(vmx))
        } else {
            return Err(Status::NOT_SUPPORTED);
        };

        let guest = kalloc::Box::try_pin_init(Self::init(backend, gpa))?;
        // SAFETY: Only the pointer to the guest moves, not the guest, and the guest is pinned again
        // below.
        let guest = unsafe { Pin::into_inner_unchecked(guest) };
        // SAFETY: `kalloc::Box::into_raw` returns a valid, non-null pointer that is the sole owner
        // of the guest, and `Recyclable for Guest` frees the guest as a `kalloc::Box`.
        let guest = unsafe { UniquePtr::from_raw(kalloc::Box::into_raw(guest)) };
        // SAFETY: `UniquePtr` never moves its pointee, and drops it in place. The guest was pinned
        // above.
        Ok(unsafe { Pin::new_unchecked(guest) })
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
            ZX_GUEST_TRAP_IO => {
                if port.is_some() {
                    return Err(Status::INVALID_ARGS);
                }
                return self.traps.insert_trap(kind, addr, len, None, key);
            }
            _ => return Err(Status::INVALID_ARGS),
        }

        // Common logic for memory-based traps.
        if !page::is_page_rounded(addr) || !page::is_page_rounded(len) {
            return Err(Status::INVALID_ARGS);
        }
        self.gpa.unmap_range(addr, len)?;
        self.traps.insert_trap(kind, addr, len, port, key)
    }

    /// Returns the guest physical address space.
    #[inline]
    pub(super) fn physical_aspace(&self) -> &GuestPhysicalAspace {
        &self.gpa
    }

    /// Returns the root `VmAddressRegion` of the guest physical address space.
    #[inline]
    pub fn root_vmar(&self) -> RefPtr<VmAddressRegion> {
        self.gpa.root_vmar()
    }

    /// Returns the traps of the guest.
    #[inline]
    pub(super) fn traps(&self) -> &TrapMap {
        &self.traps
    }

    /// Returns the hardware backend-specific guest state.
    #[inline]
    pub(super) fn backend(&self) -> &GuestBackend {
        &self.backend
    }

    /// Allocates a VPID / VCPU ID for a VCPU of the guest.
    pub(super) fn try_alloc_vpid(&self) -> Result<u16, Status> {
        self.vpid_allocator.try_alloc()
    }

    /// Frees a VPID / VCPU ID allocated by `try_alloc_vpid`.
    pub(super) fn free_vpid(&self, vpid: u16) -> Result<(), Status> {
        self.vpid_allocator.free(vpid)
    }
}

/// Unit tests for `Guest`.
#[cfg(ktest)]
#[unittest::suite(name = "x86_hypervisor_guest")]
mod tests {
    use super::{Guest, MAX_GUEST_VCPUS, MAX_VPID, VpidAllocator};
    use crate::kernel::deadline::{Deadline, DurationMono, TimerSlack};
    use crate::kernel::thread::{
        preempt_clear_timeslice_extension, preempt_set_pending, preempt_set_timeslice_extension,
    };
    use crate::kernel::timer::{Timer, ZX_CLOCK_MONOTONIC};
    use crate::object::Vcpu;
    use crate::vm::arch_vm_aspace::{
        ARCH_MMU_FLAG_PERM_EXECUTE, ARCH_MMU_FLAG_PERM_READ, ARCH_MMU_FLAG_PERM_WRITE,
    };
    use crate::vm::pmm;
    use crate::vm::vm_address_region::flag as vmar_flag;
    use crate::vm::vm_object::VmObjectInterface;
    use crate::vm::vm_object_paged::VmObjectPaged;
    use core::ffi::c_void;
    use pin_init::{stack_pin_init, stack_try_pin_init};
    use unittest::{
        assert_ge, assert_le, expect_eq, expect_err, expect_false, expect_ok, unwrap_ok,
        unwrap_some,
    };
    use zx_status::Status;
    use zx_types::{ZX_GUEST_TRAP_MEM, zx_gpaddr_t, zx_packet_type_t, zx_port_packet_t};

    // Page table entry flags, from `<page_tables/x86/constants.h>`.
    /// P    Valid
    const X86_MMU_PG_P: u64 = 0x0001;
    /// R/W  Read/Write
    const X86_MMU_PG_RW: u64 = 0x0002;
    /// U/S  User/Supervisor
    const X86_MMU_PG_U: u64 = 0x0004;
    /// PS   Page size (0=4k,1=4M)
    const X86_MMU_PG_PS: u64 = 0x0080;

    /// Allocate and free VPIDs.
    #[test]
    fn vpid_allocator() {
        stack_try_pin_init!(let allocator = VpidAllocator::init());
        let allocator = unwrap_ok!(allocator);

        // VPIDs are allocated from [1, MAX_GUEST_VCPUS], as VPID 0 is reserved for the host.
        let mut allocated = [false; MAX_GUEST_VCPUS + 1];
        for _ in 0..MAX_GUEST_VCPUS {
            let vpid = unwrap_ok!(allocator.try_alloc());
            assert_ge!(vpid, 1);
            assert_le!(usize::from(vpid), MAX_GUEST_VCPUS);
            expect_false!(allocated[usize::from(vpid)]);
            allocated[usize::from(vpid)] = true;
        }
        expect_err!(allocator.try_alloc(), Status::NO_RESOURCES);

        // VPID 0 is reserved for the host, so is never allocated and cannot be freed.
        expect_err!(allocator.free(0), Status::INVALID_ARGS);
        // Neither can a VPID beyond the maximum.
        let beyond_max = unwrap_some!(u16::try_from(MAX_VPID).ok());
        expect_err!(allocator.free(beyond_max), Status::INVALID_ARGS);

        // A freed VPID can be allocated again, but not freed twice.
        expect_ok!(allocator.free(1));
        expect_err!(allocator.free(1), Status::INVALID_ARGS);
        let vpid = unwrap_ok!(allocator.try_alloc());
        expect_eq!(vpid, 1);
    }

    /// Verifies that a VCPU runs guest code until the guest accesses a memory trap.
    #[test]
    fn vcpu_enter() {
        let guest = match Guest::create() {
            Err(Status::NOT_SUPPORTED) => return true,
            guest => unwrap_ok!(guest, "Failed to create Guest"),
        };

        // Map 3 pages at GPA 0x0:
        //   [0x0000, 0x1000): PML4
        //   [0x1000, 0x2000): PDP
        //   [0x2000, 0x3000): Guest entry code
        const VMO_PAGES: usize = 3;
        const ENTRY_ADDR: zx_gpaddr_t = page::SIZE * 2;
        const TRAP_ADDR: zx_gpaddr_t = page::SIZE * 3;
        const TRAP_KEY: u64 = 0x1234;

        let vmo = unwrap_ok!(
            VmObjectPaged::create(pmm::ALLOC_FLAG_ANY, 0, (page::SIZE * VMO_PAGES) as u64),
            "Failed to create VMO"
        );
        unwrap_ok!(vmo.commit_range(0, vmo.size()), "Failed to commit VMO");

        // Set up a 1 GiB identity mapping in the first two pages for the guest's initial CR3 (0x0).
        let pml4_entry = page::SIZE as u64 | X86_MMU_PG_P | X86_MMU_PG_U | X86_MMU_PG_RW;
        unwrap_ok!(vmo.write(0, &pml4_entry.to_ne_bytes()), "Failed to write PML4 entry");
        let pdp_entry = X86_MMU_PG_PS | X86_MMU_PG_P | X86_MMU_PG_U | X86_MMU_PG_RW;
        unwrap_ok!(
            vmo.write(page::SIZE as u64, &pdp_entry.to_ne_bytes()),
            "Failed to write PDP entry"
        );

        // Guest code at ENTRY_ADDR (0x2000):
        //   mov $0x1, %eax             (b8 01 00 00 00)
        //   mov $0x2, %ebx             (bb 02 00 00 00)
        //   add %ebx, %eax             (01 d8)
        //   movq $0, (0x3000)          (48 c7 04 25 00 30 00 00 00 00 00 00)
        const GUEST_CODE: [u8; 24] = [
            0xb8, 0x01, 0x00, 0x00, 0x00, 0xbb, 0x02, 0x00, 0x00, 0x00, 0x01, 0xd8, //
            0x48, 0xc7, 0x04, 0x25, 0x00, 0x30, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];
        unwrap_ok!(vmo.write(ENTRY_ADDR as u64, &GUEST_CODE), "Failed to write guest code to VMO");

        let vmo_size = vmo.size() as usize;
        let mapping = guest.root_vmar().create_vm_mapping_no_overwrite(
            0,
            vmo_size,
            0,
            vmar_flag::SPECIFIC,
            VmObjectPaged::into_vm_object(vmo),
            0,
            ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_PERM_WRITE | ARCH_MMU_FLAG_PERM_EXECUTE,
        );
        unwrap_ok!(mapping, "Failed to map guest code into GPA");

        unwrap_ok!(
            guest.set_trap(ZX_GUEST_TRAP_MEM, TRAP_ADDR, page::SIZE, None, TRAP_KEY),
            "Failed to set trap"
        );

        // SAFETY: `guest` outlives `vcpu` (declared after it), neither `guest` nor `vcpu` is
        // accessed via `&mut`, and this ktest runs in normal, blocking-permitted thread context
        // after `LK_INIT_LEVEL_KERNEL` (also guaranteed by `Guest`'s `# Safety-usable invariant`)
        // with no spinlocks, scheduler `queue_lock_`, or active `ChainLockTransaction` held.
        let vcpu = match unsafe { Vcpu::create(&guest, ENTRY_ADDR) } {
            Err(Status::NOT_SUPPORTED) => return true,
            vcpu => unwrap_ok!(vcpu, "Failed to create Vcpu"),
        };

        let mut packet = zx_port_packet_t::default();
        unwrap_ok!(vcpu.enter(&mut packet), "Failed to enter Vcpu");
        expect_eq!(zx_packet_type_t::ZX_PKT_TYPE_GUEST_MEM, packet.packet_type);
        expect_eq!(TRAP_KEY, packet.key);
        // `zx_packet_guest_mem_t::addr` is the first field of the packet's union.
        let guest_mem_addr = u64::from_ne_bytes(packet.union[..8].try_into().unwrap());
        expect_eq!(TRAP_ADDR as u64, guest_mem_addr);

        let vcpu_state = unwrap_ok!(vcpu.read_state(), "Failed to read Vcpu state");
        expect_eq!(3, vcpu_state.rax, "Expected guest rax to be 3");
        expect_eq!(2, vcpu_state.rbx, "Expected guest rbx to be 2");
    }

    /// Verifies that VM exit handles external interrupts before re-enabling preemption.
    #[test]
    fn vcpu_enter_preemption() {
        let guest = match Guest::create() {
            Err(Status::NOT_SUPPORTED) => return true,
            guest => unwrap_ok!(guest, "Failed to create Guest"),
        };

        // Map 3 pages at GPA 0x0:
        //   [0x0000, 0x1000): PML4
        //   [0x1000, 0x2000): PDP
        //   [0x2000, 0x3000): Guest entry code
        const VMO_PAGES: usize = 3;
        const ENTRY_ADDR: zx_gpaddr_t = page::SIZE * 2;

        let vmo = unwrap_ok!(
            VmObjectPaged::create(pmm::ALLOC_FLAG_ANY, 0, (page::SIZE * VMO_PAGES) as u64),
            "Failed to create VMO"
        );
        unwrap_ok!(vmo.commit_range(0, vmo.size()), "Failed to commit VMO");

        // Set up a 1 GiB identity mapping in the first two pages for the guest's initial CR3 (0x0).
        let pml4_entry = page::SIZE as u64 | X86_MMU_PG_P | X86_MMU_PG_U | X86_MMU_PG_RW;
        unwrap_ok!(vmo.write(0, &pml4_entry.to_ne_bytes()), "Failed to write PML4 entry");
        let pdp_entry = X86_MMU_PG_PS | X86_MMU_PG_P | X86_MMU_PG_U | X86_MMU_PG_RW;
        unwrap_ok!(
            vmo.write(page::SIZE as u64, &pdp_entry.to_ne_bytes()),
            "Failed to write PDP entry"
        );

        // Guest code at ENTRY_ADDR (0x2000):
        //   jmp .                      (eb fe)
        const GUEST_CODE: [u8; 2] = [0xeb, 0xfe];
        unwrap_ok!(vmo.write(ENTRY_ADDR as u64, &GUEST_CODE), "Failed to write guest code to VMO");

        let vmo_size = vmo.size() as usize;
        let mapping = guest.root_vmar().create_vm_mapping_no_overwrite(
            0,
            vmo_size,
            0,
            vmar_flag::SPECIFIC,
            VmObjectPaged::into_vm_object(vmo),
            0,
            ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_PERM_WRITE | ARCH_MMU_FLAG_PERM_EXECUTE,
        );
        unwrap_ok!(mapping, "Failed to map guest code into GPA");

        // SAFETY: `vcpu` is declared after `guest` (dropped first), neither `guest` nor `vcpu` is
        // accessed via `&mut`, and this ktest runs in normal, blocking-permitted thread context
        // after `LK_INIT_LEVEL_KERNEL` (also guaranteed by `Guest`'s `# Safety-usable invariant`)
        // with no spinlocks, scheduler `queue_lock_`, or active `ChainLockTransaction` held.
        let vcpu = match unsafe { Vcpu::create(&guest, ENTRY_ADDR) } {
            Err(Status::NOT_SUPPORTED) => return true,
            vcpu => unwrap_ok!(vcpu, "Failed to create Vcpu"),
        };

        // Install a 1ms timeslice extension. When timer1 fires at 1ms during guest
        // execution, it sets preempts_pending_ and activates the extension without
        // flushing, so the VCPU re-enters the guest with preempts_pending_ set. When
        // timer2 fires at 3ms after the extension has expired, the VM exit handler
        // must dispatch the interrupt and issue EOI before re-enabling preemption and
        // flushing.
        preempt_set_timeslice_extension(DurationMono::from_millis(1));

        unsafe extern "C" fn set_preempt_pending(_: *mut Timer, _: i64, _: *mut c_void) {
            preempt_set_pending();
        }

        /// # Safety
        ///
        /// The caller must ensure `arg` is non-null, properly aligned for `Vcpu`, and points to a
        /// valid, initialized `Vcpu` that outlives the callback without exclusive aliases.
        unsafe extern "C" fn set_preempt_pending_and_kick(_: *mut Timer, _: i64, arg: *mut c_void) {
            preempt_set_pending();
            // SAFETY: The caller guarantees `arg` is non-null, aligned, and points to a valid
            // `Vcpu` that outlives the callback without exclusive aliases.
            unsafe { &*arg.cast::<Vcpu>() }.kick();
        }

        stack_pin_init!(let timer1 = Timer::init(ZX_CLOCK_MONOTONIC));
        stack_pin_init!(let timer2 = Timer::init(ZX_CLOCK_MONOTONIC));

        // SAFETY: `timer1` is stack-pinned and canceled before going out of scope, is not modified
        // concurrently, and `set_preempt_pending` is a valid timer callback that ignores `arg`.
        unsafe {
            timer1.as_ref().set_deadline(
                &Deadline::after_mono(DurationMono::from_millis(1), TimerSlack::none()),
                set_preempt_pending,
                core::ptr::null_mut(),
            );
        }
        // SAFETY: `timer2` is stack-pinned and canceled before either `timer2` or `vcpu` goes out
        // of scope, is not modified concurrently, and `&*vcpu` is a non-null, aligned pointer to
        // an initialized `Vcpu` with no exclusive references while the timer is active.
        unsafe {
            timer2.as_ref().set_deadline(
                &Deadline::after_mono(DurationMono::from_millis(3), TimerSlack::none()),
                set_preempt_pending_and_kick,
                core::ptr::from_ref::<Vcpu>(&vcpu).cast_mut().cast(),
            );
        }

        let mut packet = zx_port_packet_t::default();
        let enter_result = vcpu.enter(&mut packet);
        timer1.cancel();
        timer2.cancel();
        preempt_clear_timeslice_extension();
        expect_err!(enter_result, Status::CANCELED);
    }
}
