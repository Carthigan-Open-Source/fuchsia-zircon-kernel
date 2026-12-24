// Copyright 2017 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Guest physical address space management.

use core::mem::{MaybeUninit, size_of};
use core::ptr::with_exposed_provenance_mut;
use fbl::{NameArray, RefPtr};
use ksync::LockToken;
use range_check::in_range_max;
use zx_status::Status;
use zx_types::{zx_gpaddr_t, zx_vaddr_t};

use crate::kernel::types::{PAddr, VAddr};
use crate::vm::arch_vm_aspace::{ArchMmuFlags, ArchVmAspace, CachePolicy};
use crate::vm::fault::flag as pf_flag;
use crate::vm::page_source::MultiPageRequest;
use crate::vm::pinned_vm_object::PinnedVmObject;
use crate::vm::vm_address_region::{VmAddressRegion, VmAddressRegionOpChildren, flag as vmar_flag};
use crate::vm::vm_aspace::{Type, VmAspace, VmAspaceLockClass};
use crate::vm::vm_mapping::VmMapping;
use crate::vm::vm_object::VmObjectInterface;
use crate::vm::vm_object_physical::VmObjectPhysical;

const INTERRUPT_MMU_FLAGS: ArchMmuFlags =
    ArchMmuFlags { read: true, write: true, ..ArchMmuFlags::new() };
const GUEST_MMU_FLAGS: ArchMmuFlags =
    ArchMmuFlags { read: true, write: true, ..ArchMmuFlags::new() };

/// Maximum aligned window committed per guest physical page fault.
///
/// Guest RAM VMOs are typically uncommitted and demand-faulted via EPT/Stage-2
/// exits. Committing a 2 MiB (512-page) aligned window matches a single leaf
/// page table (PT_L on x86, L3 on 4 KiB arm64): it amortizes VMEXIT overhead for
/// both upward (kernel decompression, buddy allocation) and downward (top-down
/// memblock) access patterns, populates each newly allocated leaf table in one
/// pass (avoiding repeated nested-hypervisor write-protection traps on later
/// writes to the same table), and aligns with 2 MiB `VIRTIO_BALLOON_F_REPORTING`
/// free-page-reporting pageblocks (note: 4 KiB balloon inflate pages share the
/// enclosing window if a sibling page is later faulted).
const GUEST_FAULT_WINDOW_SIZE: usize = 2 * 1024 * 1024;
zr::static_assert!(GUEST_FAULT_WINDOW_SIZE.is_power_of_two());
zr::static_assert!(GUEST_FAULT_WINDOW_SIZE >= page::SIZE);

/// RAII object that holds a mapping of guest physical address space to the host
/// kernel virtual address space. Can be used to map a frequently accessed
/// portion of guest physical memory for faster access.
#[derive(Default)]
pub struct GuestPtr {
    mapping: Option<RefPtr<VmMapping>>,
    pinned_vmo: PinnedVmObject,
    offset: zx_vaddr_t,
}

impl GuestPtr {
    /// Creates a new `GuestPtr` from an active host `mapping`, `pinned_vmo`, and intra-page
    /// `offset`.
    fn new(mapping: RefPtr<VmMapping>, pinned_vmo: PinnedVmObject, offset: zx_vaddr_t) -> Self {
        Self { mapping: Some(mapping), pinned_vmo, offset }
    }

    /// Destroys the host mapping and unpins the underlying VMO pages.
    pub fn reset(&mut self) {
        if let Some(mapping) = self.mapping.take() {
            let _ = mapping.destroy();
        }
        self.pinned_vmo = PinnedVmObject::default();
    }

    /// Returns a typed pointer to the mapped guest memory, or null if `size_of::<T>()` exceeds
    /// the remaining mapped size from `offset`.
    ///
    /// # Safety-usable invariant
    ///
    /// When this returns a non-null pointer `ptr`, `[ptr.addr(), ptr.addr() + size_of::<T>())`
    /// lies within a single writable kernel mapping backed by pinned VMO pages (kept mapped and
    /// pinned until `self` is reset or dropped) and does not wrap the address space.
    pub fn as_ptr<T>(&self) -> *mut T {
        let mapping = self.mapping.as_ref().expect("GuestPtr is not initialized");
        if self.offset.checked_add(size_of::<T>()).is_none_or(|end| end > mapping.size()) {
            return core::ptr::null_mut();
        }
        with_exposed_provenance_mut(mapping.base().0 + self.offset)
    }
}

impl Drop for GuestPtr {
    fn drop(&mut self) {
        self.reset();
    }
}

/// Manages the guest physical address space (`VmAspace::Type::GuestPhysical`) for a hypervisor
/// guest.
#[derive(Default)]
pub struct GuestPhysicalAspace {
    physical_aspace: Option<RefPtr<VmAspace>>,
}

impl GuestPhysicalAspace {
    /// Creates a new `GuestPhysicalAspace`.
    ///
    /// # Safety-usable invariant
    ///
    /// On `Ok(gpa)`, `gpa` exclusively owns a freshly initialized, undestroyed guest
    /// (`ARCH_ASPACE_FLAG_GUEST`) `ArchVmAspace` with no mappings installed and no concurrent
    /// operations on `gpa.arch_aspace()`.
    pub fn create() -> Result<Self, Status> {
        let physical_aspace = VmAspace::create(
            Type::GuestPhysical,
            &const { NameArray::from_bytes(b"guest_physical") },
        )
        .ok_or(Status::NO_MEMORY)?;
        Ok(Self { physical_aspace: Some(physical_aspace) })
    }

    #[inline]
    fn physical_aspace(&self) -> &RefPtr<VmAspace> {
        self.physical_aspace.as_ref().expect("GuestPhysicalAspace is not initialized")
    }

    /// Returns the size of the guest physical address space in bytes.
    pub fn size(&self) -> usize {
        self.physical_aspace().size()
    }

    /// Returns a reference to the underlying `ArchVmAspace`.
    pub fn arch_aspace(&self) -> &ArchVmAspace {
        self.physical_aspace().arch_aspace()
    }

    /// Returns the root `VmAddressRegion` of the guest physical address space.
    pub fn root_vmar(&self) -> RefPtr<VmAddressRegion> {
        self.physical_aspace().root_vmar().expect("GuestPhysicalAspace has no root VMAR")
    }

    /// Returns true if `guest_paddr` is backed by a `VmMapping` in this guest physical address
    /// space.
    #[cfg(ktest)]
    fn is_mapped(&self, guest_paddr: zx_gpaddr_t) -> bool {
        ksync::lock!(let guard = self.physical_aspace().lock().lock());
        self.find_mapping(guard.token(), guest_paddr).is_some()
    }

    /// Maps the physical interrupt controller range `[host_paddr, host_paddr + len)` at
    /// `guest_paddr` in the guest physical address space.
    ///
    /// # Safety
    ///
    /// Mapping `[host_paddr, host_paddr + len)`, rounded out to page boundaries, as
    /// `CachePolicy::UncachedDevice` does not introduce conflicting memory attributes for that
    /// physical memory.
    pub unsafe fn map_interrupt_controller(
        &self,
        guest_paddr: zx_gpaddr_t,
        host_paddr: PAddr,
        len: usize,
    ) -> Result<(), Status> {
        let vmo = VmObjectPhysical::create(host_paddr, len)?;
        // SAFETY: The caller guarantees that mapping the range of `vmo` as
        // `CachePolicy::UncachedDevice` does not introduce conflicting memory attributes.
        unsafe {
            vmo.set_mapping_cache_policy(CachePolicy::UncachedDevice)?;
        }
        let vmo_size = vmo.size() as usize;

        // The root VMAR will maintain a reference to the VmMapping internally so
        // we don't need to maintain a long-lived reference to the mapping here.
        let mapping_result = self.root_vmar().create_vm_mapping_no_overwrite(
            guest_paddr,
            vmo_size,
            /* align_pow2*/ 0,
            vmar_flag::SPECIFIC,
            VmObjectPhysical::into_vm_object(vmo),
            /* vmo_offset */ 0,
            INTERRUPT_MMU_FLAGS,
        )?;

        // Write mapping to page table.
        if let Err(status) = mapping_result.mapping.map_range(0, vmo_size, true, false) {
            let _ = mapping_result.mapping.destroy();
            return Err(status);
        }

        Ok(())
    }

    /// Unmaps `[guest_paddr, guest_paddr + len)` from the deepest containing VMAR in the guest
    /// physical address space.
    pub fn unmap_range(&self, guest_paddr: zx_gpaddr_t, len: usize) -> Result<(), Status> {
        // Walk from the root down through any child VMARs for this range so we can do an unmap.
        let mut vmar = self.root_vmar();
        while let Some(next) = vmar.find_region(VAddr(guest_paddr)) {
            let Some(next_vmar) = next.into_vm_address_region() else {
                break;
            };
            vmar = next_vmar;
        }
        // SAFETY: Unmaps a guest physical address range rather than active host kernel memory.
        unsafe { vmar.unmap(VAddr(guest_paddr), len, VmAddressRegionOpChildren::No) }
    }

    /// Resolves a guest physical page fault at `guest_paddr`.
    pub fn page_fault(&self, guest_paddr: zx_gpaddr_t) -> Result<(), Status> {
        pin_init::stack_pin_init!(let page_request = MultiPageRequest::new());

        let guest_paddr = page::round_down(guest_paddr);
        let mut try_read_ahead = true;

        loop {
            let (object, mapping, start_addr, pf_flags, additional_pages) = {
                ksync::lock!(let guard = self.physical_aspace().lock().lock());
                let token = guard.token();
                let mapping = self.find_mapping(token, guest_paddr).ok_or(Status::NOT_FOUND)?;
                let object = mapping.live_object_locked(token).clone();

                // In order to avoid re-faulting if the guest changes how it accesses
                // guest physical memory, and to avoid the need for invalidation of the
                // guest physical address space on x86 (through the use of INVEPT), we
                // fault the page with the maximum allowable permissions of the mapping.
                let fault_range = mapping.arch_mmu_flags_range_locked(token, guest_paddr);
                let mmu_flags = fault_range.mmu_flags;
                // `|` compiles to one test here, `&&` to two.
                if !(mmu_flags.read | mmu_flags.write) {
                    return Err(Status::ACCESS_DENIED);
                }
                let mut pf_flags = pf_flag::GUEST | pf_flag::HW_FAULT;
                if mmu_flags.write {
                    pf_flags |= pf_flag::WRITE;
                }
                if mmu_flags.execute {
                    pf_flags |= pf_flag::INSTRUCTION;
                }

                let (start_addr, additional_pages) = if try_read_ahead {
                    let window_start = guest_paddr & !(GUEST_FAULT_WINDOW_SIZE - 1);
                    let clamped_start = window_start.max(mapping.base().0);
                    // Only fault backwards into `clamped_start` if it belongs to the exact same
                    // protection region as `guest_paddr`.
                    let start_addr = if clamped_start < guest_paddr
                        && mapping.arch_mmu_flags_range_locked(token, clamped_start).region_top
                            == fault_range.region_top
                    {
                        clamped_start
                    } else {
                        guest_paddr
                    };
                    let window_end = window_start
                        .saturating_add(GUEST_FAULT_WINDOW_SIZE)
                        .min(fault_range.region_top as usize);
                    let pages = window_end.saturating_sub(start_addr) / page::SIZE;
                    (start_addr, pages.saturating_sub(1))
                } else {
                    (guest_paddr, 0)
                };

                (object, mapping, start_addr, pf_flags, additional_pages)
            };

            // SAFETY: `object` is `mapping`'s object, or was until `mapping`'s object was reset,
            // and the object lock is not held. `start_addr` is page-aligned and within `mapping`,
            // `additional_pages` is less than `usize::MAX`, and `page_request` does not hold an
            // active request. `mapping`'s aspace is a guest-physical aspace.
            let (status, pages_mapped) = unsafe {
                mapping.page_fault(
                    VAddr(start_addr),
                    pf_flags,
                    additional_pages,
                    &object,
                    page_request.as_ref(),
                )
            };

            if status == Err(Status::UNAVAILABLE) {
                // Raced with `mapping` being destroyed or split after dropping the aspace lock;
                // re-lookup the mapping.
                continue;
            }

            // If speculative read-ahead failed (including a pager/PMM wait) or truncated before
            // covering `guest_paddr` (e.g., VMO shorter than mapping), cancel any speculative
            // request and fall back to faulting only `guest_paddr`.
            let covered_fault = status.is_ok()
                && start_addr.saturating_add((pages_mapped as usize).saturating_mul(page::SIZE))
                    > guest_paddr;
            if try_read_ahead && additional_pages > 0 && !covered_fault {
                page_request.as_ref().cancel_requests();
                try_read_ahead = false;
                continue;
            }

            if status == Err(Status::ACCESS_DENIED)
                && (pf_flags & (pf_flag::WRITE | pf_flag::INSTRUCTION)) != 0
            {
                // Raced with a concurrent `protect()` reducing permissions after releasing the
                // aspace lock; re-read permissions and retry exact `guest_paddr`.
                try_read_ahead = false;
                continue;
            }

            if status == Err(Status::SHOULD_WAIT) {
                page_request.as_ref().wait(true)?;
                try_read_ahead = false;
            } else {
                return status;
            }
        }
    }

    /// Creates a pinned host kernel mapping (`GuestPtr`) for `[guest_paddr, guest_paddr + len)`.
    ///
    /// Returns `Err(Status::INVALID_ARGS)` if `len == 0` or the page-rounded range overflows or
    /// exceeds `self.size()`, `Err(Status::NOT_FOUND)` if `guest_paddr` is unmapped,
    /// `Err(Status::OUT_OF_RANGE)` if the range is not contained within a single guest mapping,
    /// and `Err(Status::ACCESS_DENIED)` if any page in the page-rounded range lacks
    /// write permission in the guest mapping.
    ///
    /// Until the returned `GuestPtr` is reset or dropped, the range is mapped writable in the
    /// kernel address space and its pages are pinned, so a non-null pointer returned by
    /// `GuestPtr::as_ptr` points to `[guest_paddr, guest_paddr + len)` mapped read-write. Because
    /// the underlying VMO pages may be concurrently accessed by the guest, other VCPUs, or host
    /// VMO operations (`VmObjectPaged::read`/`write`/`zero_range`, which use relaxed
    /// `AtomicU8`/`AtomicU64` physmap accesses), callers must not form Rust references or issue
    /// non-atomic or conflicting mixed-size Rust accesses to shared guest memory; perform such
    /// accesses through assembly outside the Rust abstract machine (unless the backing VMO is
    /// known to have no concurrent accesses).
    pub fn create_guest_ptr(
        &self,
        guest_paddr: zx_gpaddr_t,
        len: usize,
    ) -> Result<GuestPtr, Status> {
        if len == 0 {
            return Err(Status::INVALID_ARGS);
        }
        let begin = page::round_down(guest_paddr);
        let Some(end) = guest_paddr
            .checked_add(len)
            .and_then(|raw_end| raw_end.checked_add(page::MASK))
            .map(|rounded| rounded & !page::MASK)
        else {
            return Err(Status::INVALID_ARGS);
        };
        let mapping_len = end - begin;
        if !in_range_max(begin as u64, mapping_len as u64, self.size() as u64) {
            return Err(Status::INVALID_ARGS);
        }

        let lookup: Result<_, Status> = {
            ksync::lock!(let guard = self.physical_aspace().lock().lock());
            let token = guard.token();
            (|| {
                let guest_mapping = self.find_mapping(token, begin).ok_or(Status::NOT_FOUND)?;
                let intra_mapping_offset = (begin - guest_mapping.base().0) as u64;
                if !in_range_max(
                    intra_mapping_offset,
                    mapping_len as u64,
                    guest_mapping.size() as u64,
                ) {
                    // The address range is not contained within a single mapping.
                    return Err(Status::OUT_OF_RANGE);
                }
                // Ensure the guest mapping permits writes across the entire requested range before
                // creating a writable host kernel mapping to its backing VMO.
                let mut cursor = begin;
                while cursor < end {
                    let range = guest_mapping.arch_mmu_flags_range_locked(token, cursor);
                    if !range.mmu_flags.write {
                        return Err(Status::ACCESS_DENIED);
                    }
                    cursor = range.region_top as usize;
                }
                let mapping_object_offset = guest_mapping.object_offset();
                let vmo = guest_mapping.live_object_locked(token).clone();
                Ok((intra_mapping_offset, mapping_object_offset, vmo))
            })()
        };
        let (intra_mapping_offset, mapping_object_offset, vmo) = lookup?;

        // Pin the range of the guest VMO to ensure the user cannot manipulate it to cause our
        // kernel mapping to become invalidate and generate faults.
        let pinned_vmo = PinnedVmObject::create(
            vmo.clone(),
            mapping_object_offset + intra_mapping_offset,
            mapping_len as u64,
            true,
        )?;

        let kernel_vmar =
            VmAspace::kernel_aspace().root_vmar().expect("kernel aspace has no root VMAR");
        let host_mapping_result = kernel_vmar.create_vm_mapping_no_overwrite(
            /* mapping_offset */ 0,
            mapping_len,
            /* align_pow2 */ 0,
            /* vmar_flags */ 0,
            vmo,
            mapping_object_offset + intra_mapping_offset,
            GUEST_MMU_FLAGS,
        )?;
        // Pre-populate the page tables so there's no need for kernel page faults. Destroy the
        // mapping on error before `pinned_vmo` drops and unpins the backing range.
        if let Err(status) = host_mapping_result.mapping.map_range(0, mapping_len, true, false) {
            core::hint::cold_path();
            let _ = host_mapping_result.mapping.destroy();
            return Err(status);
        }

        Ok(GuestPtr::new(host_mapping_result.mapping, pinned_vmo, guest_paddr - begin))
    }

    /// Reads `buf.len()` bytes from `[guest_paddr, guest_paddr + buf.len())` into `buf` without
    /// returning the slice (keeping the out-of-line ABI to a 4-byte `Result<(), Status>`).
    ///
    /// # Safety-usable invariant
    ///
    /// When this returns `Ok(())`, all `buf.len()` bytes of `buf` have been initialized in place
    /// (no short reads).
    fn read_uninit(
        &self,
        guest_paddr: zx_gpaddr_t,
        buf: &mut [MaybeUninit<u8>],
    ) -> Result<(), Status> {
        if !in_range_max(guest_paddr as u64, buf.len() as u64, self.size() as u64) {
            core::hint::cold_path();
            return Err(Status::OUT_OF_RANGE);
        }
        // Maintain the `# Safety-usable invariant`: `rest` starts as all of `buf` and is
        // partitioned into disjoint prefix slices `chunk` via `split_at_mut(chunk_len)` with
        // `chunk_len <= rest.len()`. Each `chunk` is initialized in place by sealed
        // `<VmObject as VmObjectInterface>::read` (per `VmObjectInterface::read`'s
        // `# Safety-usable invariant`, returning early on any `Err`), nothing writes uninitialized
        // bytes back into prior prefixes, and the loop returns `Ok(())` only once
        // `rest.is_empty()`.
        let mut remaining_gpa = guest_paddr;
        let mut rest = buf;
        while !rest.is_empty() {
            let (vmo_offset, chunk_len, vmo) = {
                ksync::lock!(let guard = self.physical_aspace().lock().lock());
                (|| -> Result<_, Status> {
                    let root = self
                        .physical_aspace()
                        .root_vmar_locked(guard.token())
                        .ok_or(Status::NOT_FOUND)?;
                    let mapping = root
                        .find_mapping_locked(guard.token(), VAddr(remaining_gpa))
                        .ok_or(Status::NOT_FOUND)?;
                    let intra_mapping_offset = remaining_gpa - mapping.base().0;
                    let available_len = mapping.size() - intra_mapping_offset;
                    let chunk_len = available_len.min(rest.len());
                    let vmo_offset = mapping
                        .object_offset()
                        .checked_add(intra_mapping_offset as u64)
                        .ok_or(Status::OUT_OF_RANGE)?;
                    let vmo = mapping.live_object_locked(guard.token()).clone();
                    Ok((vmo_offset, chunk_len, vmo))
                })()
            }?;
            let (chunk, tail) = rest.split_at_mut(chunk_len);
            vmo.read(vmo_offset, chunk)?;
            remaining_gpa += chunk_len;
            rest = tail;
        }
        Ok(())
    }

    /// Reads `buf.len()` bytes from `[guest_paddr, guest_paddr + buf.len())` into `buf` and
    /// returns the initialized slice.
    ///
    /// Supports ranges spanning multiple contiguous paged guest mappings without creating a
    /// temporary kernel VMAR mapping or pinning pages. Returns `Err(Status::OUT_OF_RANGE)` if the
    /// range overflows or exceeds `self.size()` (including empty reads past `self.size()`),
    /// `Err(Status::NOT_FOUND)` if any byte in the range is unmapped, `Err(Status::NOT_SUPPORTED)`
    /// if a backing VMO is not paged (for example, physical MMIO), and `Err(Status::BAD_STATE)` if
    /// a backing paged VMO is not cached. Also propagates underlying [`VmObjectInterface::read`]
    /// errors (such as `Status::OUT_OF_RANGE` when a backing VMO is shorter than its mapping,
    /// `Status::INTERRUPTED_RETRY`, `ZX_ERR_INTERNAL_INTR_KILLED`, `Status::IO`, and
    /// `Status::NO_MEMORY`).
    ///
    /// May block on user pager requests and must be called with interrupts enabled, blocking
    /// permitted, and no locks held.
    ///
    /// # Panics
    ///
    /// Panics if `self` was created with [`Default::default()`] rather than [`Self::create`].
    ///
    /// # Safety-usable invariant
    ///
    /// When this returns `Ok(slice)`, all `buf.len()` bytes of `buf` have been initialized in
    /// place (no short reads) and `slice.len() == buf.len()`, referencing `buf` in place.
    #[inline]
    pub fn read<'a>(
        &self,
        guest_paddr: zx_gpaddr_t,
        buf: &'a mut [MaybeUninit<u8>],
    ) -> Result<&'a mut [u8], Status> {
        self.read_uninit(guest_paddr, buf)?;
        // SAFETY: `<[MaybeUninit<u8>]>::assume_init_mut` requires every element of `buf` to be an
        // initialized valid `u8`. `Self::read_uninit` returned `Ok(())`, so by its
        // `# Safety-usable invariant`, all `buf.len()` bytes of `buf` are initialized in place, and
        // every initialized byte is a valid `u8`. Postcondition: exposes `buf` in place as an
        // initialized `&'a mut [u8]`.
        Ok(unsafe { buf.assume_init_mut() })
    }

    fn find_mapping(
        &self,
        token: &LockToken<'_, VmAspaceLockClass>,
        guest_paddr: zx_gpaddr_t,
    ) -> Option<RefPtr<VmMapping>> {
        self.physical_aspace()
            .root_vmar_locked(token)?
            .find_mapping_locked(token, VAddr(guest_paddr))
            .map(RefPtr::from_ref)
    }
}

impl Drop for GuestPhysicalAspace {
    fn drop(&mut self) {
        if let Some(physical_aspace) = self.physical_aspace.take() {
            // VmAspace maintains a circular reference with it's root VMAR. We need to
            // destroy the VmAspace in order to break that reference and allow the
            // VmAspace to be destructed.
            let _ = physical_aspace.destroy();
        }
    }
}

/// Unit tests for `GuestPhysicalAspace` and `GuestPtr`.
#[cfg(ktest)]
#[unittest::suite(name = "aspace_rust")]
mod tests {
    use super::super::hypervisor_unittest::{
        MMU_FLAGS, commit_vmo, create_mapping, create_vmo, hypervisor_supported,
    };
    use crate::vm::arch_vm_aspace::{ArchMmuFlags, CachePolicy};
    use crate::vm::pmm;
    use crate::vm::scanner::AutoVmScannerDisable;
    use crate::vm::vm_object_paged::VmObjectPaged;
    use crate::vm_unittests::test_helper::make_committed_pager_vmo;
    use unittest::{
        assert_nonnull, assert_ok, assert_true, expect_eq, expect_err, expect_false, expect_null,
        expect_ok, expect_true, unwrap_ok,
    };

    fn create_gpas() -> Result<GuestPhysicalAspace, Status> {
        if !hypervisor_supported() {
            return Err(Status::NOT_SUPPORTED);
        }
        let gpa = GuestPhysicalAspace::create()?;
        #[cfg(target_arch = "aarch64")]
        // SAFETY:
        // - By `GuestPhysicalAspace::create`'s safety-usable invariant, `gpa` exclusively owns a
        //   freshly initialized, undestroyed guest (`ARCH_ASPACE_FLAG_GUEST`) `ArchVmAspace` with
        //   no mappings installed and no concurrent operations.
        // - By `hypervisor_supported`'s safety-usable invariant, the kernel is executing at EL2
        //   with `FEAT_VHE` enabled.
        // - `1` is non-zero and fits within the 8-bit hardware VMID width.
        // - By type encapsulation, no safe API can attach or enter a `Vcpu` on a standalone
        //   `GuestPhysicalAspace` (`Vcpu::create` requires `&Guest`, which allocates its own
        //   private `GuestPhysicalAspace` and VMID), so `gpa` is never entered with
        //   `HCR_EL2.VM == 1`.
        unsafe {
            gpa.arch_aspace().arch_set_asid(1);
        }
        Ok(gpa)
    }

    fn create_sub_vmar(
        vmar: &VmAddressRegion,
        offset: usize,
        size: usize,
    ) -> Result<RefPtr<VmAddressRegion>, Status> {
        vmar.create_sub_vmar(
            offset,
            size,
            0,
            vmar.flags() | vmar_flag::SPECIFIC,
            &const { NameArray::from_bytes(b"vmar") },
        )
    }

    /// Verifies that `unmap_range` unmaps a mapped page in the guest physical address space.
    #[test]
    fn guest_physical_aspace_unmap_range() {
        if !hypervisor_supported() {
            return true;
        }

        // Setup.
        let gpa = unwrap_ok!(create_gpas(), "Failed to create GuestPhysicalAspace");
        let vmo = unwrap_ok!(create_vmo(page::SIZE), "Failed to create VMO");
        expect_ok!(create_mapping(&gpa.root_vmar(), vmo, 0, MMU_FLAGS), "Failed to create mapping");

        // Unmap page.
        expect_ok!(gpa.unmap_range(0, page::SIZE), "Failed to unmap page from GuestPhysicalAspace");

        // Verify `is_mapped` for unmapped address fails.
        expect_false!(gpa.is_mapped(0), "Expected address to be unmapped");
    }

    /// Verifies that `unmap_range` succeeds when the range is outside any existing mapping.
    #[test]
    fn guest_physical_aspace_unmap_range_outside_of_mapping() {
        if !hypervisor_supported() {
            return true;
        }

        // Setup.
        let gpa = unwrap_ok!(create_gpas(), "Failed to create GuestPhysicalAspace");
        let vmo = unwrap_ok!(create_vmo(page::SIZE), "Failed to create VMO");
        expect_ok!(create_mapping(&gpa.root_vmar(), vmo, 0, MMU_FLAGS), "Failed to create mapping");

        // Unmap page.
        expect_ok!(
            gpa.unmap_range(page::SIZE * 8, page::SIZE),
            "Failed to unmap page from GuestPhysicalAspace"
        );
    }

    /// Verifies that `unmap_range` unmaps ranges spanning multiple mappings.
    #[test]
    fn guest_physical_aspace_unmap_range_multiple_mappings() {
        if !hypervisor_supported() {
            return true;
        }

        // Setup.
        let gpa = unwrap_ok!(create_gpas(), "Failed to create GuestPhysicalAspace");

        let vmo1 = unwrap_ok!(create_vmo(page::SIZE * 2), "Failed to create VMO");
        expect_ok!(
            create_mapping(&gpa.root_vmar(), vmo1, 0, MMU_FLAGS),
            "Failed to create mapping"
        );

        let vmo2 = unwrap_ok!(create_vmo(page::SIZE * 2), "Failed to create VMO");
        expect_ok!(
            create_mapping(&gpa.root_vmar(), vmo2, page::SIZE * 3, MMU_FLAGS),
            "Failed to create mapping"
        );

        // Unmap pages.
        expect_ok!(
            gpa.unmap_range(page::SIZE, page::SIZE * 3),
            "Failed to unmap multiple pages from GuestPhysicalAspace"
        );

        // Verify `is_mapped` for unmapped addresses fails.
        for addr in (page::SIZE..page::SIZE * 4).step_by(page::SIZE) {
            expect_false!(gpa.is_mapped(addr), "Expected address to be unmapped");
        }

        // Verify `is_mapped` for mapped addresses succeeds.
        expect_true!(gpa.is_mapped(0), "Expected address to be mapped");
        expect_true!(gpa.is_mapped(page::SIZE * 4), "Expected address to be mapped");
    }

    /// Verifies that `unmap_range` rejects ranges intersecting sub-VMARs.
    #[test]
    fn guest_physical_aspace_unmap_range_sub_region() {
        if !hypervisor_supported() {
            return true;
        }

        // Setup.
        let gpa = unwrap_ok!(create_gpas(), "Failed to create GuestPhysicalAspace");
        let root_vmar = gpa.root_vmar();
        // To test partial unmapping within sub-VMAR:
        // Sub-VMAR from [0, page::SIZE * 2).
        // Map within sub-VMAR from [page::SIZE, page::SIZE * 2).
        let sub_vmar1 =
            unwrap_ok!(create_sub_vmar(&root_vmar, 0, page::SIZE * 2), "Failed to create sub-VMAR");
        expect_true!(sub_vmar1.has_parent(), "Sub-VMAR does not have a parent");
        let vmo1 = unwrap_ok!(create_vmo(page::SIZE), "Failed to create VMO");
        expect_ok!(
            create_mapping(&sub_vmar1, vmo1, page::SIZE, MMU_FLAGS),
            "Failed to create mapping"
        );
        // To test destroying of sub-VMAR:
        // Sub-VMAR from [page::SIZE * 2, page::SIZE * 3).
        // Map within sub-VMAR from [0, page::SIZE).
        let sub_vmar2 = unwrap_ok!(
            create_sub_vmar(&root_vmar, page::SIZE * 2, page::SIZE),
            "Failed to create sub-VMAR"
        );
        expect_true!(sub_vmar2.has_parent(), "Sub-VMAR does not have a parent");
        let vmo2 = unwrap_ok!(create_vmo(page::SIZE), "Failed to create VMO");
        expect_ok!(create_mapping(&sub_vmar2, vmo2, 0, MMU_FLAGS), "Failed to create mapping");
        // To test partial unmapping within root-VMAR:
        // Map within root-VMAR from [page::SIZE * 3, page::SIZE * 5).
        let vmo3 = unwrap_ok!(create_vmo(page::SIZE * 2), "Failed to create VMO");
        expect_ok!(
            create_mapping(&root_vmar, vmo3, page::SIZE * 3, MMU_FLAGS),
            "Failed to create mapping"
        );

        // Cannot unmap spanning across two different sub-vmars.
        expect_err!(gpa.unmap_range(page::SIZE, page::SIZE * 3), Status::INVALID_ARGS);

        // Verify `is_mapped` for mapped addresses succeeds.
        expect_true!(gpa.is_mapped(page::SIZE * 4), "Expected address to be mapped");

        // Verify that sub-VMARs still have a parent.
        expect_true!(sub_vmar1.has_parent(), "Sub-VMAR does not have a parent");
        expect_true!(sub_vmar2.has_parent(), "Sub-VMAR does not have a parent");
    }

    /// Verifies that multiple mappings of a single VMO at different offsets work properly.
    #[test]
    fn guest_physical_address_space_single_vmo_multiple_mappings() {
        if !hypervisor_supported() {
            return true;
        }

        let _scanner_disable = AutoVmScannerDisable::new();

        // Setup.
        let gpa = unwrap_ok!(create_gpas(), "Failed to create GuestPhysicalAspace");
        let vmo = unwrap_ok!(create_vmo(page::SIZE * 4), "Failed to create VMO");

        // Map a single page of this four page VMO at offset 0x1000 and offset 0x3000.
        expect_ok!(
            gpa.root_vmar()
                .create_vm_mapping_no_overwrite(
                    page::SIZE,
                    page::SIZE,
                    0,
                    vmar_flag::SPECIFIC,
                    VmObjectPaged::into_vm_object(vmo.clone()),
                    page::SIZE as u64,
                    MMU_FLAGS,
                )
                .map(|_| ()),
            "Failed to create first mapping"
        );
        expect_ok!(
            gpa.root_vmar()
                .create_vm_mapping_no_overwrite(
                    page::SIZE * 3,
                    page::SIZE,
                    0,
                    vmar_flag::SPECIFIC,
                    VmObjectPaged::into_vm_object(vmo.clone()),
                    (page::SIZE * 3) as u64,
                    MMU_FLAGS,
                )
                .map(|_| ()),
            "Failed to create second mapping"
        );

        expect_ok!(commit_vmo(&vmo), "Failed to commit VMO");

        // No mapping at 0x0 or 0x2000.
        expect_false!(gpa.is_mapped(0), "Expected address to be unmapped");
        expect_false!(gpa.is_mapped(page::SIZE * 2), "Expected address to be unmapped");

        // There is a mapping at 0x1000 and 0x3000.
        expect_true!(gpa.is_mapped(page::SIZE), "Expected address to be mapped");
        expect_true!(gpa.is_mapped(page::SIZE * 3), "Expected address to be mapped");
    }

    /// Verifies that `page_fault` faults in pages across mappings with different permission flags.
    #[test]
    fn guest_physical_aspace_page_fault() {
        if !hypervisor_supported() {
            return true;
        }

        // Setup.
        let gpa = unwrap_ok!(create_gpas(), "Failed to create GuestPhysicalAspace");
        let vmo = unwrap_ok!(create_vmo(page::SIZE), "Failed to create VMO");
        expect_ok!(
            create_mapping(&gpa.root_vmar(), vmo.clone(), 0, MMU_FLAGS),
            "Failed to create mapping"
        );
        expect_ok!(
            create_mapping(
                &gpa.root_vmar(),
                vmo.clone(),
                page::SIZE,
                ArchMmuFlags { read: true, ..Default::default() }
            ),
            "Failed to create mapping"
        );
        expect_ok!(
            create_mapping(
                &gpa.root_vmar(),
                vmo.clone(),
                page::SIZE * 2,
                ArchMmuFlags { read: true, write: true, ..Default::default() },
            ),
            "Failed to create mapping"
        );
        expect_ok!(
            create_mapping(
                &gpa.root_vmar(),
                vmo,
                page::SIZE * 3,
                ArchMmuFlags { read: true, execute: true, ..Default::default() },
            ),
            "Failed to create mapping"
        );

        // Fault in each page.
        for addr in (0..page::SIZE * 4).step_by(page::SIZE) {
            expect_ok!(gpa.page_fault(addr), "Failed to fault page");
        }
    }

    /// Verifies that `map_interrupt_controller` maps a physical page into the guest address space.
    #[test]
    fn guest_physical_aspace_map_interrupt_controller() {
        if !hypervisor_supported() {
            return true;
        }

        // Setup.
        let gpa = unwrap_ok!(create_gpas(), "Failed to create GuestPhysicalAspace");
        let vmo = unwrap_ok!(create_vmo(page::SIZE), "Failed to create VMO");
        expect_ok!(create_mapping(&gpa.root_vmar(), vmo, 0, MMU_FLAGS), "Failed to create mapping");

        // Allocate a page to use as the interrupt controller.
        let (vm_page, paddr) = unwrap_ok!(pmm::alloc_page(0), "Unable to allocate a page");

        // Map interrupt controller page in an arbitrary location.
        const GICV_ADDRESS: zx_gpaddr_t = 0x800001000;
        // SAFETY: The physmap maps `vm_page` cached, but nothing reads or writes the page while
        // `gpa` maps it. No VCPU runs on `gpa` (`Vcpu::create` takes a `Guest`, which has its
        // own), so no access uses this mapping.
        expect_ok!(
            unsafe { gpa.map_interrupt_controller(GICV_ADDRESS, paddr, page::SIZE) },
            "Failed to map interrupt controller page"
        );

        // Cleanup: must destroy `gpa` (which unmaps the physical page) before freeing `vm_page`.
        drop(gpa);
        // SAFETY: `vm_page` was allocated above and is no longer mapped.
        unsafe {
            pmm::free_page(vm_page);
        }
    }

    /// Verifies mapping a VMO with `ZX_CACHE_POLICY_UNCACHED` into a `GuestPhysicalAspace`.
    #[test]
    fn guest_physical_aspace_uncached() {
        if !hypervisor_supported() {
            return true;
        }

        // Setup.
        let vmo = unwrap_ok!(create_vmo(page::SIZE), "Failed to create VMO");
        // SAFETY: `vmo` was just created and has no mappings or children.
        expect_ok!(
            unsafe { vmo.set_mapping_cache_policy(CachePolicy::Uncached) },
            "Failed to set cache policy"
        );

        let gpa = unwrap_ok!(create_gpas(), "Failed to create GuestPhysicalAspace");
        expect_ok!(create_mapping(&gpa.root_vmar(), vmo, 0, MMU_FLAGS), "Failed to create mapping");
    }

    /// Verifies mapping a VMO with `ZX_CACHE_POLICY_UNCACHED_DEVICE` into a `GuestPhysicalAspace`.
    #[test]
    fn guest_physical_aspace_uncached_device() {
        if !hypervisor_supported() {
            return true;
        }

        // Setup.
        let vmo = unwrap_ok!(create_vmo(page::SIZE), "Failed to create VMO");
        // SAFETY: `vmo` was just created and has no mappings or children.
        expect_ok!(
            unsafe { vmo.set_mapping_cache_policy(CachePolicy::UncachedDevice) },
            "Failed to set cache policy"
        );

        let gpa = unwrap_ok!(create_gpas(), "Failed to create GuestPhysicalAspace");
        expect_ok!(create_mapping(&gpa.root_vmar(), vmo, 0, MMU_FLAGS), "Failed to create mapping");
    }

    /// Verifies mapping a VMO with `ZX_CACHE_POLICY_WRITE_COMBINING` into a `GuestPhysicalAspace`.
    #[test]
    fn guest_physical_aspace_write_combining() {
        if !hypervisor_supported() {
            return true;
        }

        // Setup.
        let vmo = unwrap_ok!(create_vmo(page::SIZE), "Failed to create VMO");
        // SAFETY: `vmo` was just created and has no mappings or children.
        expect_ok!(
            unsafe { vmo.set_mapping_cache_policy(CachePolicy::WriteCombining) },
            "Failed to set cache policy"
        );

        let gpa = unwrap_ok!(create_gpas(), "Failed to create GuestPhysicalAspace");
        expect_ok!(create_mapping(&gpa.root_vmar(), vmo, 0, MMU_FLAGS), "Failed to create mapping");
    }

    /// Verifies `VmAddressRegion::protect` on a mapping in a `GuestPhysicalAspace`.
    #[test]
    fn guest_physical_aspace_protect() {
        if !hypervisor_supported() {
            return true;
        }

        // Setup.
        let vmo = unwrap_ok!(create_vmo(page::SIZE), "Failed to create VMO");

        let gpa = unwrap_ok!(create_gpas(), "Failed to create GuestPhysicalAspace");
        expect_ok!(create_mapping(&gpa.root_vmar(), vmo, 0, MMU_FLAGS), "Failed to create mapping");

        // SAFETY: Changes permissions on a guest physical address range rather than active host
        // kernel memory.
        expect_ok!(
            unsafe {
                gpa.root_vmar().protect(
                    VAddr(0),
                    page::SIZE,
                    ArchMmuFlags { write: true, ..Default::default() },
                    VmAddressRegionOpChildren::Yes,
                )
            },
            "Failed to enable write access"
        );
    }

    /// Verifies `ArchVmAspace::query` across mappings with various permission flags.
    #[test]
    fn guest_physical_aspace_query() {
        if !hypervisor_supported() {
            return true;
        }

        // Disable the VM scanner to ensure pages stay committed into the VMO, and hence stay
        // mapped into the aspace before we query.
        let _scanner_disable = AutoVmScannerDisable::new();

        // This test is arch independent so be conservative with the permission and assume that
        // read is needed for any other permission.
        let mmu_flag_tests: [ArchMmuFlags; 4] = [
            ArchMmuFlags { read: true, ..Default::default() },
            ArchMmuFlags { read: true, write: true, ..Default::default() },
            ArchMmuFlags { read: true, execute: true, ..Default::default() },
            ArchMmuFlags { read: true, write: true, execute: true, ..Default::default() },
        ];

        let vmo = unwrap_ok!(create_vmo(page::SIZE));
        let gpa = unwrap_ok!(create_gpas());

        for flags in mmu_flag_tests {
            let mapping_result = unwrap_ok!(gpa.root_vmar().create_vm_mapping_no_overwrite(
                0,
                page::SIZE,
                0,
                vmar_flag::SPECIFIC,
                VmObjectPaged::into_vm_object(vmo.clone()),
                0,
                flags,
            ));
            expect_ok!(mapping_result.mapping.map_range(0, page::SIZE, true, false));

            let (_, query_flags) = unwrap_ok!(gpa.arch_aspace().query(0));
            expect_true!(flags == query_flags);

            // Cleanup the mapping for next iteration.
            expect_ok!(mapping_result.mapping.destroy());
        }
    }

    /// Verifies that `create_guest_ptr` maps and pins a guest region accessible from the host.
    #[test]
    fn guest_physical_aspace_create_guest_ptr() {
        if !hypervisor_supported() {
            return true;
        }

        let gpa = unwrap_ok!(create_gpas(), "Failed to create GuestPhysicalAspace");
        let vmo = unwrap_ok!(create_vmo(page::SIZE * 2), "Failed to create VMO");
        expect_ok!(create_mapping(&gpa.root_vmar(), vmo, page::SIZE, MMU_FLAGS));

        let mut guest_ptr = unwrap_ok!(
            gpa.create_guest_ptr(page::SIZE + 64, size_of::<u64>()),
            "Failed to create GuestPtr"
        );
        let ptr = guest_ptr.as_ptr::<u64>();
        assert_nonnull!(ptr);
        // SAFETY: `ptr` was verified non-null and points to `size_of::<u64>()` writable, pinned
        // bytes at intra-page offset `64` from a page-aligned host mapping (`page::SIZE + 64` is
        // 8-byte aligned for `u64`), and `vmo` is local to this test with no concurrent aliases
        // during this write and read.
        unsafe {
            *ptr = 0xdeadbeef_cafebabe;
            expect_eq!(0xdeadbeef_cafebabe, *ptr);
        }
        // Requesting a type larger than the mapped page must return null.
        expect_null!(guest_ptr.as_ptr::<[u8; page::SIZE]>());
        guest_ptr.reset();
    }

    /// Verifies `GuestPhysicalAspace::read` across single, cross-mapping, and error cases.
    #[test]
    fn guest_physical_aspace_read() {
        if !hypervisor_supported() {
            return true;
        }

        let gpa = unwrap_ok!(create_gpas(), "Failed to create GuestPhysicalAspace");
        let vmo1 = unwrap_ok!(create_vmo(page::SIZE * 2), "Failed to create VMO 1");
        let vmo2 = unwrap_ok!(create_vmo(page::SIZE), "Failed to create VMO 2");

        expect_ok!(vmo1.write(page::SIZE as u64 + 16, &[0x11, 0x22, 0x33, 0x44]));
        expect_ok!(vmo1.write((page::SIZE * 2 - 4) as u64, &[0xa0, 0xa1, 0xa2, 0xa3]));
        expect_ok!(vmo2.write(0, &[0xb0, 0xb1, 0xb2, 0xb3]));

        // Map page 1 of `vmo1` at GPA `page::SIZE` (non-zero `vmo_offset`) and `vmo2` immediately
        // after it at GPA `page::SIZE * 2`.
        let _ = unwrap_ok!(gpa.root_vmar().create_vm_mapping_no_overwrite(
            page::SIZE,
            page::SIZE,
            /* align_pow2 */ 0,
            vmar_flag::SPECIFIC,
            VmObjectPaged::into_vm_object(vmo1),
            /* vmo_offset */ page::SIZE as u64,
            MMU_FLAGS,
        ));
        expect_ok!(create_mapping(&gpa.root_vmar(), vmo2, page::SIZE * 2, MMU_FLAGS));

        // Empty reads within `0..=gpa.size()` succeed; past `gpa.size()` return `OUT_OF_RANGE`.
        let gpa_size = gpa.size();
        expect_true!(unwrap_ok!(gpa.read(0, &mut [])).is_empty());
        expect_true!(unwrap_ok!(gpa.read(gpa_size, &mut [])).is_empty());
        expect_err!(gpa.read(gpa_size + 1, &mut []), Status::OUT_OF_RANGE);
        expect_err!(gpa.read(usize::MAX, &mut []), Status::OUT_OF_RANGE);

        // Single-mapping read honoring non-zero `vmo_offset`.
        let mut four = [MaybeUninit::<u8>::uninit(); 4];
        expect_true!(unwrap_ok!(gpa.read(page::SIZE + 16, &mut four)) == [0x11, 0x22, 0x33, 0x44]);

        // Cross-mapping read spanning the boundary between `vmo1` and `vmo2`.
        let mut eight = [MaybeUninit::<u8>::uninit(); 8];
        expect_true!(
            unwrap_ok!(gpa.read(page::SIZE * 2 - 4, &mut eight))
                == [0xa0, 0xa1, 0xa2, 0xa3, 0xb0, 0xb1, 0xb2, 0xb3]
        );

        // Fully unmapped page and read spanning from mapped page into unmapped hole.
        expect_err!(gpa.read(0, &mut four), Status::NOT_FOUND);
        expect_err!(gpa.read(page::SIZE * 3 - 2, &mut four), Status::NOT_FOUND);

        // Out-of-range and wrapping overflow.
        expect_err!(gpa.read(gpa_size, &mut four), Status::OUT_OF_RANGE);
        expect_err!(gpa.read(usize::MAX - 2, &mut eight), Status::OUT_OF_RANGE);

        // Backing VMO shorter than its mapping returns `OUT_OF_RANGE`.
        let short_vmo = unwrap_ok!(create_vmo(page::SIZE), "Failed to create short VMO");
        let _ = unwrap_ok!(gpa.root_vmar().create_vm_mapping_no_overwrite(
            page::SIZE * 4,
            page::SIZE * 2,
            /* align_pow2 */ 0,
            vmar_flag::SPECIFIC,
            VmObjectPaged::into_vm_object(short_vmo),
            /* vmo_offset */ 0,
            MMU_FLAGS,
        ));
        expect_err!(gpa.read(page::SIZE * 5, &mut four), Status::OUT_OF_RANGE);

        // Non-cached paged VMO returns `BAD_STATE`.
        let uncached_vmo = unwrap_ok!(create_vmo(page::SIZE), "Failed to create uncached VMO");
        // SAFETY: `uncached_vmo` is a freshly created anonymous paged RAM VMO (not device memory)
        // with no existing mappings, children, or parent, so `ZX_CACHE_POLICY_UNCACHED` introduces
        // no conflicting memory attributes. Its subsequent uncached guest mapping in `gpa` is
        // never accessed through conflicting cached aliases and is only rejected by `gpa.read`
        // with `Status::BAD_STATE`.
        expect_ok!(
            unsafe { uncached_vmo.set_mapping_cache_policy(CachePolicy::Uncached) },
            "Failed to set uncached policy"
        );
        expect_ok!(create_mapping(&gpa.root_vmar(), uncached_vmo, page::SIZE * 6, MMU_FLAGS));
        expect_err!(gpa.read(page::SIZE * 6, &mut four), Status::BAD_STATE);

        // Non-paged physical VMO returns `NOT_SUPPORTED`.
        let (phys_page, paddr) = unwrap_ok!(pmm::alloc_page(0), "Unable to allocate physical page");
        // SAFETY: The physmap maps `phys_page` cached, but nothing reads or writes the page while
        // `gpa` maps it. No VCPU runs on `gpa` (`Vcpu::create` takes a `Guest`, which has its
        // own), so no access uses this mapping.
        expect_ok!(
            unsafe { gpa.map_interrupt_controller(page::SIZE * 7, paddr, page::SIZE) },
            "Failed to map physical page"
        );
        expect_err!(gpa.read(page::SIZE * 7, &mut four), Status::NOT_SUPPORTED);
        // Destroy `gpa` (unmapping `phys_page`) before freeing the physical page.
        drop(gpa);
        // SAFETY: `phys_page` was allocated above via `pmm::alloc_page(0)` (`flags == 0`), so it
        // is a valid, exclusively owned, allocated, non-loaned PMM page not in any page queue and
        // not previously freed. `drop(gpa)` destroyed the guest address space (unmapping and
        // dropping the `VmObjectPhysical` referencing `paddr`), and this call transfers ownership
        // back to the PMM with no subsequent use of `phys_page` or `paddr`.
        unsafe {
            pmm::free_page(phys_page);
        }
    }

    /// Verifies `create_guest_ptr` installs a writable kernel PTE for pager-backed guest VMOs.
    #[test]
    fn guest_physical_aspace_create_guest_ptr_pager_vmo() {
        if !hypervisor_supported() {
            return true;
        }

        // Disable the VM scanner so clean supplied pages are not evicted before pinning.
        let _scanner_disable = AutoVmScannerDisable::new();

        for trap_dirty in [false, true] {
            let gpa = unwrap_ok!(create_gpas(), "Failed to create GuestPhysicalAspace");
            let (vmo, _pages) = unwrap_ok!(
                make_committed_pager_vmo::<2>(trap_dirty, false),
                "Failed to create pager VMO"
            );
            if trap_dirty {
                // Pre-dirty pages so `StubPageProvider` does not need to service async dirty
                // requests while pinning for write.
                assert_ok!(vmo.dirty_pages(0, (page::SIZE * 2) as u64));
            }
            assert_ok!(create_mapping(&gpa.root_vmar(), vmo.clone(), page::SIZE, MMU_FLAGS));

            let mut guest_ptr = unwrap_ok!(
                gpa.create_guest_ptr(page::SIZE + 64, size_of::<u64>()),
                "Failed to create GuestPtr for pager-backed VMO"
            );
            let ptr = guest_ptr.as_ptr::<u64>();
            assert_nonnull!(ptr);

            // Verify the hardware kernel PTE has write permission before writing through `ptr`.
            let (_, query_flags) =
                unwrap_ok!(VmAspace::kernel_aspace().arch_aspace().query(ptr.addr()));
            assert_true!(query_flags.write);

            // SAFETY: `ptr` was verified non-null from `guest_ptr.as_ptr::<u64>()` (guaranteeing
            // `size_of::<u64>()` bytes are in bounds within the live `guest_ptr` mapping) with a
            // writable, pinned kernel PTE; the host mapping base is page-aligned so intra-page
            // offset `64` is 8-byte aligned for `u64`; `u64` has no drop glue; the load reads the
            // initialized `u64` just stored; and `vmo` is test-local with no concurrent aliases.
            let val = unsafe {
                *ptr = 0xdeadbeef_cafebabe;
                *ptr
            };
            expect_eq!(0xdeadbeef_cafebabe, val);

            // Starting writeback while the pages remain pinned must preserve the writable kernel
            // PTE.
            assert_ok!(vmo.writeback_begin(0, (page::SIZE * 2) as u64, false));
            let (_, query_flags) =
                unwrap_ok!(VmAspace::kernel_aspace().arch_aspace().query(ptr.addr()));
            assert_true!(query_flags.write);

            // SAFETY: `guest_ptr` has not been reset or dropped across `writeback_begin`, so its
            // pin and writable host mapping remain active (`query_flags` re-verified write
            // permission above); bounds, alignment, initialization, no-drop-glue, and non-aliasing
            // hold as above.
            let val = unsafe {
                *ptr = 0x11223344_55667788;
                *ptr
            };
            expect_eq!(0x11223344_55667788, val);

            guest_ptr.reset();
        }
    }

    /// Verifies `create_guest_ptr` rejects guest ranges lacking write permission.
    #[test]
    fn guest_physical_aspace_create_guest_ptr_read_only_mapping() {
        if !hypervisor_supported() {
            return true;
        }

        let gpa = unwrap_ok!(create_gpas(), "Failed to create GuestPhysicalAspace");

        // Entire mapping is read-only.
        let ro_vmo = unwrap_ok!(create_vmo(page::SIZE * 2), "Failed to create VMO");
        assert_ok!(create_mapping(
            &gpa.root_vmar(),
            ro_vmo,
            page::SIZE,
            ArchMmuFlags { read: true, ..Default::default() }
        ));
        expect_err!(gpa.create_guest_ptr(page::SIZE + 64, size_of::<u64>()), Status::ACCESS_DENIED);
        // Zero-length and overflowing requests are rejected up front.
        expect_err!(gpa.create_guest_ptr(page::SIZE, 0), Status::INVALID_ARGS);
        expect_err!(gpa.create_guest_ptr(page::SIZE, usize::MAX), Status::INVALID_ARGS);
        expect_err!(gpa.create_guest_ptr(usize::MAX - page::MASK, 1), Status::INVALID_ARGS);

        // Two-page mapping where page 0 is RW and page 1 is protected RO.
        let split_vmo = unwrap_ok!(create_vmo(page::SIZE * 2), "Failed to create VMO");
        assert_ok!(create_mapping(
            &gpa.root_vmar(),
            split_vmo,
            page::SIZE * 4,
            ArchMmuFlags { read: true, write: true, ..Default::default() },
        ));
        // SAFETY: `gpa` is a test-local guest-physical aspace with no attached or running VCPU,
        // no host kernel mapping or Rust reference into `[page::SIZE * 5, page::SIZE * 6)` is
        // live, and nothing relies on this range staying mapped.
        let status = unsafe {
            gpa.root_vmar().protect(
                VAddr(page::SIZE * 5),
                page::SIZE,
                ArchMmuFlags { read: true, ..Default::default() },
                VmAddressRegionOpChildren::Yes,
            )
        };
        assert_ok!(status);

        // Fully inside the writable first page succeeds.
        let mut guest_ptr = unwrap_ok!(gpa.create_guest_ptr(page::SIZE * 4 + 64, size_of::<u64>()));
        guest_ptr.reset();

        // Crossing from the writable page into the read-only second page must fail.
        expect_err!(
            gpa.create_guest_ptr(page::SIZE * 5 - 4, size_of::<u64>()),
            Status::ACCESS_DENIED
        );

        // Fully inside the read-only second page must fail.
        expect_err!(
            gpa.create_guest_ptr(page::SIZE * 5 + 64, size_of::<u64>()),
            Status::ACCESS_DENIED
        );
    }

    /// Verifies that `page_fault` maps the full aligned read-ahead window around `guest_paddr`.
    #[test]
    fn guest_physical_aspace_page_fault_read_ahead() {
        if !hypervisor_supported() {
            return true;
        }

        let _scanner_disable = AutoVmScannerDisable::new();

        let gpa = unwrap_ok!(create_gpas(), "Failed to create GuestPhysicalAspace");
        let vmo = unwrap_ok!(create_vmo(GUEST_FAULT_WINDOW_SIZE * 2), "Failed to create VMO");
        // Pre-commit so randomized PMM `SHOULD_WAIT` injection (`alloc-random-should-wait`) does
        // not abort the 512-page read-ahead window mid-fault.
        expect_ok!(commit_vmo(&vmo), "Failed to commit VMO");
        expect_ok!(create_mapping(&gpa.root_vmar(), vmo, 0, MMU_FLAGS), "Failed to create mapping");

        // Fault in the middle of the first aligned window; the entire window should be mapped.
        expect_ok!(gpa.page_fault(GUEST_FAULT_WINDOW_SIZE / 2), "Failed to fault page");

        unwrap_ok!(gpa.arch_aspace().query(0), "Expected start of read-ahead window to be mapped");
        unwrap_ok!(
            gpa.arch_aspace().query(GUEST_FAULT_WINDOW_SIZE / 2),
            "Expected faulting page to be mapped"
        );
        unwrap_ok!(
            gpa.arch_aspace().query(GUEST_FAULT_WINDOW_SIZE - page::SIZE),
            "Expected end of read-ahead window to be mapped"
        );
        expect_err!(
            gpa.arch_aspace().query(GUEST_FAULT_WINDOW_SIZE),
            Status::NOT_FOUND,
            "Expected next read-ahead window to remain unmapped"
        );
    }

    /// Verifies that `page_fault` read-ahead stops at sub-mapping protection boundaries.
    #[test]
    fn guest_physical_aspace_page_fault_protection_boundaries() {
        if !hypervisor_supported() {
            return true;
        }

        let _scanner_disable = AutoVmScannerDisable::new();

        let gpa = unwrap_ok!(create_gpas(), "Failed to create GuestPhysicalAspace");
        let vmo = unwrap_ok!(create_vmo(page::SIZE * 4), "Failed to create VMO");
        expect_ok!(commit_vmo(&vmo), "Failed to commit VMO");
        let rw_flags = ArchMmuFlags { read: true, write: true, ..Default::default() };
        expect_ok!(create_mapping(&gpa.root_vmar(), vmo, 0, rw_flags), "Failed to create mapping");

        // Protect page 0 and page 3 as read-only, leaving pages 1..3 read-write.
        // SAFETY: Changes permissions on a guest physical address range rather than host memory.
        expect_ok!(
            unsafe {
                gpa.root_vmar().protect(
                    VAddr(0),
                    page::SIZE,
                    ArchMmuFlags { read: true, ..Default::default() },
                    VmAddressRegionOpChildren::Yes,
                )
            },
            "Failed to protect leading page"
        );
        // SAFETY: Changes permissions on a guest physical address range rather than host memory.
        expect_ok!(
            unsafe {
                gpa.root_vmar().protect(
                    VAddr(page::SIZE * 3),
                    page::SIZE,
                    ArchMmuFlags { read: true, ..Default::default() },
                    VmAddressRegionOpChildren::Yes,
                )
            },
            "Failed to protect trailing page"
        );

        // Fault page 1 inside the read-write middle region. Backwards alignment to page 0 must be
        // skipped because page 0 has different permissions, while forward read-ahead maps page 2
        // and stops before read-only page 3.
        expect_ok!(gpa.page_fault(page::SIZE), "Failed to fault middle page");

        expect_err!(gpa.arch_aspace().query(0), Status::NOT_FOUND);
        let (_, page1_flags) = unwrap_ok!(gpa.arch_aspace().query(page::SIZE));
        let (_, page2_flags) = unwrap_ok!(gpa.arch_aspace().query(page::SIZE * 2));
        expect_true!(rw_flags == page1_flags);
        expect_true!(rw_flags == page2_flags);
        expect_err!(gpa.arch_aspace().query(page::SIZE * 3), Status::NOT_FOUND);
    }

    /// Verifies that `page_fault` returns `OUT_OF_RANGE` beyond the VMO even inside a valid window.
    #[test]
    fn guest_physical_aspace_page_fault_beyond_vmo_size() {
        if !hypervisor_supported() {
            return true;
        }

        let _scanner_disable = AutoVmScannerDisable::new();

        let gpa = unwrap_ok!(create_gpas(), "Failed to create GuestPhysicalAspace");
        let vmo = unwrap_ok!(create_vmo(page::SIZE * 2), "Failed to create VMO");
        expect_ok!(
            gpa.root_vmar()
                .create_vm_mapping_no_overwrite(
                    0,
                    page::SIZE * 4,
                    0,
                    vmar_flag::SPECIFIC,
                    VmObjectPaged::into_vm_object(vmo),
                    0,
                    MMU_FLAGS,
                )
                .map(|_| ()),
            "Failed to create mapping"
        );

        // Page 3 is beyond the 2-page VMO even though pages 0..2 in the same window are valid.
        expect_err!(gpa.page_fault(page::SIZE * 3), Status::OUT_OF_RANGE);
    }

    /// Verifies that `page_fault` returns `ACCESS_DENIED` on execute-only mappings.
    #[test]
    fn guest_physical_aspace_page_fault_execute_only() {
        if !hypervisor_supported() {
            return true;
        }

        let gpa = unwrap_ok!(create_gpas(), "Failed to create GuestPhysicalAspace");
        let vmo = unwrap_ok!(create_vmo(page::SIZE), "Failed to create VMO");
        expect_ok!(
            create_mapping(
                &gpa.root_vmar(),
                vmo,
                0,
                ArchMmuFlags { execute: true, ..Default::default() }
            ),
            "Failed to create mapping"
        );

        expect_err!(gpa.page_fault(0), Status::ACCESS_DENIED);
    }
}
