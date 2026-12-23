// Copyright 2020 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use crate::arch_rs::{KERNEL_ASPACE_BASE, KERNEL_ASPACE_SIZE};
use crate::kernel::event::Event;
use crate::ksync_kernel::CriticalMutexOrderedPolicy;
use crate::user_copy::UserInOutPtr;
use crate::vm::arch_vm_aspace::{
    ARCH_MMU_FLAG_PERM_READ, ARCH_MMU_FLAG_PERM_USER, ARCH_MMU_FLAG_PERM_WRITE, ArchMmuFlags,
};
use crate::vm::attribution::{AttributionCounts, FractionalBytes};
use crate::vm::page::VmPagePtr;
use crate::vm::page_source::{PageProvider, PageSource, PageSourceProperties, ProviderRequest};
use crate::vm::pmm;
use crate::vm::scanner::AutoVmScannerDisable;
use crate::vm::vm_address_region::{self as vmar, VmAddressRegion};
use crate::vm::vm_aspace::VmAspace;
use crate::vm::vm_object::{ChildType, SupplyOptions, VmObject, VmObjectInterface};
use crate::vm::vm_object_paged::VmObjectPaged;
use crate::vm::vm_page_list::VmPageSpliceList;
use core::ffi::c_void;
use core::mem::MaybeUninit;
use core::num::NonZeroI64;
use core::ptr;
use fbl::{NameArray, Recyclable, RefPtr, ref_counted};
use kprint::kprintln;
use pin_init::stack_pin_init;
use rand::rngs::SmallRng;
use rand::{RngExt as _, SeedableRng as _};
use zx_status::Status;
use zx_types::ZX_MAX_NAME_LEN;

/// Read-write MMU permission flags for kernel mappings.
pub const ARCH_RW_FLAGS: ArchMmuFlags = ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_PERM_WRITE;

/// Read-write MMU permission flags for user mappings.
pub const ARCH_RW_USER_FLAGS: ArchMmuFlags = ARCH_RW_FLAGS | ARCH_MMU_FLAG_PERM_USER;

/// Stubbed page provider that is intended to be allowed to create a vmo that believes it is backed
/// by a user pager, but is incapable of actually providing pages.
#[ref_counted]
#[derive(Recyclable)]
#[repr(C)]
pub struct StubPageProvider {
    trap_dirty: bool,
    ignore_requests: bool,
}

impl StubPageProvider {
    /// Creates a `StubPageProvider`.
    pub fn new(trap_dirty: bool, ignore_requests: bool) -> Result<RefPtr<Self>, Status> {
        fbl::make_ref_counted!(StubPageProvider {
            trap_dirty: trap_dirty,
            ignore_requests: ignore_requests,
        })
        .map_err(|_: kalloc::AllocError| Status::NO_MEMORY)
    }
}

impl PageProvider for StubPageProvider {
    fn properties(&self) -> PageSourceProperties {
        PageSourceProperties {
            is_user_pager: true,
            supports_request_type: [true, self.trap_dirty, false],
        }
    }

    /// # Safety
    ///
    /// See [`PageProvider::send_async_request`].
    unsafe fn send_async_request(&self, _request: &ProviderRequest) {
        assert!(self.ignore_requests);
    }

    /// # Safety
    ///
    /// See [`PageProvider::clear_async_request`].
    unsafe fn clear_async_request(&self, _request: &ProviderRequest) {
        assert!(self.ignore_requests);
    }

    /// # Safety
    ///
    /// See [`PageProvider::swap_async_request`].
    unsafe fn swap_async_request(&self, _old: &ProviderRequest, _new_req: &ProviderRequest) {
        assert!(self.ignore_requests);
    }

    /// # Safety
    ///
    /// See [`PageProvider::debug_is_page_ok`].
    unsafe fn debug_is_page_ok(&self, _page: VmPagePtr, _offset: u64) -> bool {
        true
    }

    /// # Safety
    ///
    /// See [`PageProvider::on_detach`].
    unsafe fn on_detach(&self) {}

    /// # Safety
    ///
    /// See [`PageProvider::on_close`].
    unsafe fn on_close(&self) {}

    fn wait_on_event(&self, _event: &Event, _suspendable: bool) -> Result<(), Status> {
        panic!("Not implemented");
    }

    fn dump(&self, _depth: u32, _max_items: u32) {}
}

/// Creates a pager-backed VMO with size equal to `num_pages` pages, and commits `C` of its pages.
///
/// `trap_dirty` controls whether modifications to pages must be trapped in order to generate DIRTY
/// page requests. `resizable` controls whether the created VMO is resizable. Returns the VMO along
/// with pointers to the committed pages so that tests can examine their state. Allows tests to
/// work with pager-backed VMOs without blocking on page faults. The `ignore_requests` flag can be
/// set if attempts at sending page faults should be ignored, or result in a panic.
///
/// # Safety-usable invariant
///
/// On `Ok((vmo, pages))`, each `pages[i]` is a valid `VmPagePtr` that was supplied to and owned by
/// `vmo` (and assigned to the PMM's `PageQueues`) at page offset `i` prior to returning. The
/// returned pages are not pinned and any internal [`AutoVmScannerDisable`] guard is dropped before
/// this function returns, so callers relying on continued attachment or ownership (for example,
/// when calling `unsafe` `PageQueues` methods) must independently prevent eviction, decommit,
/// replacement, or destruction of `vmo` (e.g., by holding their own [`AutoVmScannerDisable`]).
pub fn make_partially_committed_pager_vmo<const C: usize>(
    num_pages: usize,
    trap_dirty: bool,
    resizable: bool,
    ignore_requests: bool,
) -> Result<(RefPtr<VmObjectPaged>, [VmPagePtr; C]), Status> {
    // Create a pager backed VMO and jump through some hoops to pre-fill pages for it so we do not
    // actually take any page faults.
    let pager = StubPageProvider::new(trap_dirty, ignore_requests)?;

    let src = PageSource::create(pager)?;

    let size = num_pages.checked_mul(page::SIZE).ok_or(Status::OUT_OF_RANGE)? as u64;
    let options = if resizable { VmObjectPaged::RESIZABLE } else { 0 };
    let vmo = VmObjectPaged::create_external(src, options, size)?;

    let pages = if C > 0 {
        supply_pager_vmo_pages(&vmo, 0)?
    } else {
        core::array::from_fn(|_| unreachable!())
    };

    Ok((vmo, pages))
}

/// Convenience wrapper for [`make_partially_committed_pager_vmo`] that commits all pages.
///
/// # Safety-usable invariant
///
/// Inherits the `# Safety-usable invariant` of [`make_partially_committed_pager_vmo`] for all `N`
/// returned pages.
pub fn make_committed_pager_vmo<const N: usize>(
    trap_dirty: bool,
    resizable: bool,
) -> Result<(RefPtr<VmObjectPaged>, [VmPagePtr; N]), Status> {
    make_partially_committed_pager_vmo(N, trap_dirty, resizable, false)
}

/// Same as [`make_committed_pager_vmo`] but does not commit any pages in the VMO.
pub fn make_uncommitted_pager_vmo(
    num_pages: usize,
    trap_dirty: bool,
    resizable: bool,
) -> Result<RefPtr<VmObjectPaged>, Status> {
    let (vmo, []) = make_partially_committed_pager_vmo(num_pages, trap_dirty, resizable, false)?;
    Ok(vmo)
}

/// Supplies pages to empty slots in `vmo` across `[page_offset, page_offset + N)` and returns
/// pointers to the pages attached at each offset.
///
/// Because this uses [`SupplyOptions::PagerSupply`], already-populated slots are preserved and
/// their existing attached page is returned.
///
/// # Safety-usable invariant
///
/// On `Ok(pages)`, each `pages[i]` is a valid `VmPagePtr` that was attached to and owned by `vmo`
/// (either newly supplied or already present in that slot) and assigned to the PMM's `PageQueues`
/// at page offset `page_offset + i` when queried. The returned pages are not pinned and the
/// internal [`AutoVmScannerDisable`] guard is dropped before returning, so callers relying on
/// continued attachment or ownership (for example, when calling `unsafe` `PageQueues` methods)
/// must independently prevent eviction, decommit, replacement, or destruction of `vmo` (e.g., by
/// holding their own [`AutoVmScannerDisable`]).
pub fn supply_pager_vmo_pages<const N: usize>(
    vmo: &VmObjectPaged,
    page_offset: u64,
) -> Result<[VmPagePtr; N], Status> {
    // Disable the scanner so we can safely submit our aux vmo and query pages without eviction
    // happening.
    let _scanner_disable = AutoVmScannerDisable::new();

    let len = (N as u64).checked_mul(page::SIZE as u64).ok_or(Status::OUT_OF_RANGE)?;
    let offset = page_offset.checked_mul(page::SIZE as u64).ok_or(Status::OUT_OF_RANGE)?;
    offset.checked_add(len).ok_or(Status::OUT_OF_RANGE)?;

    let aux_vmo = VmObjectPaged::create(0, 0, len)?;

    aux_vmo.commit_range(0, len)?;

    stack_pin_init!(let splice_list = VmPageSpliceList::new());
    aux_vmo.take_pages(0, len, splice_list.as_mut())?;

    vmo.supply_pages(offset, len, splice_list.as_mut(), SupplyOptions::PagerSupply)?;

    let mut pages = [const { MaybeUninit::<VmPagePtr>::uninit() }; N];
    for (i, slot) in pages.iter_mut().enumerate() {
        let cur_offset = page_offset
            .checked_add(i as u64)
            .and_then(|p| p.checked_mul(page::SIZE as u64))
            .ok_or(Status::OUT_OF_RANGE)?;
        // SAFETY: `cur_offset` is a multiple of the page size. `pf_flags` is `0` (no
        // `fault::flag::FAULT_MASK` bits are set), so `VmObjectInterface::get_page` permits
        // `page_request` to be `None`.
        let (page, _paddr) = unsafe { vmo.get_page(cur_offset, 0, None) }?;
        slot.write(page);
    }

    // SAFETY: Every element of `pages` in `0..N` was initialized via `MaybeUninit::write` in the
    // loop above (any early `?` return exited before reaching this point), and `VmPagePtr` has no
    // drop glue.
    Ok(pages.map(|slot| unsafe { slot.assume_init() }))
}

/// Helper function used by `vm_mapping_page_fault_optimisation_test`.
/// Given a mapping, check that a run of consecutive pages are mapped (indicated by
/// `expected_mapped_page_count`) and that remaining pages are unmapped.
///
/// # Safety
///
/// The caller must ensure that the calling CPU has a valid, initialized current `Thread` whose
/// active `VmAspace` remains valid for the duration of this call.
#[unittest::test_helper]
pub unsafe fn verify_mapped_page_range(
    base: usize,
    mapping_size: usize,
    expected_mapped_page_count: usize,
) -> bool {
    // SAFETY: By this function's `# Safety` contract, the calling CPU has a valid current
    // `Thread` whose active `VmAspace` remains valid across the queries in this call.
    let active_aspace =
        unittest::unwrap_some!(unsafe { crate::kernel::thread::current_active_aspace() });

    // All pages up to expected_mapped_page_count should have been faulted.
    let mut offset = 0usize;
    while offset < expected_mapped_page_count * page::SIZE {
        let (_paddr_writable, mmu_flags) =
            unittest::unwrap_ok!(active_aspace.arch_aspace().query(base + offset));
        unittest::expect_true!((mmu_flags & ARCH_MMU_FLAG_PERM_READ) != 0);
        offset += page::SIZE;
    }

    // Remaining pages should not have been faulted in.
    while offset < mapping_size {
        unittest::assert_err!(active_aspace.arch_aspace().query(base + offset), Status::NOT_FOUND);
        offset += page::SIZE;
    }
}

/// Verifies that `vmo` has `expected_bytes` tracked by the continuous attribution system.
///
/// This test helper must only be called on paged, non-slice VMOs.
#[unittest::test_helper]
pub fn verify_continuous_attribution_bytes(vmo: &VmObject, expected_bytes: u64) -> bool {
    let paged = unittest::unwrap_some!(
        vmo.as_paged(),
        "only paged VMOs have a continuously tracked populated bytes count"
    );
    unittest::expect_ne!(
        ChildType::Slice,
        paged.child_type(),
        "slice VMOs do not have a continuously tracked populated bytes count"
    );

    if cfg!(feature = "experimental_continuous_per_vmo_attribution_enabled") {
        let cow_pages = unittest::unwrap_some!(paged.debug_get_cow_pages());
        let tracked_slots = cow_pages.debug_get_populated_slots_count() as u64;
        let tracked_bytes = (page::SIZE as u64) * tracked_slots;
        unittest::expect_eq!(expected_bytes, tracked_bytes);
    }
}

/// Helper function that produces a filled out [`AttributionCounts`] for testing simple VMOs that
/// just have private and no shared content.
pub fn make_private_attribution_counts(uncompressed: u64, compressed: u64) -> AttributionCounts {
    AttributionCounts {
        uncompressed_bytes: uncompressed as usize,
        compressed_bytes: compressed as usize,
        private_uncompressed_bytes: uncompressed as usize,
        private_compressed_bytes: compressed as usize,
        scaled_uncompressed_bytes: FractionalBytes::from_whole(uncompressed),
        scaled_compressed_bytes: FractionalBytes::from_whole(compressed),
    }
}

/// Changes `vmo`'s high priority count by `delta`, taking care of the prepare and locking steps
/// required by [`PriorityChanger`](crate::vm::vm_cow_pages::PriorityChanger).
///
/// The count may never go negative, so callers must only subtract what they have already added,
/// and must remove any additions before `vmo` is destroyed.
pub fn change_vmo_high_priority_count(vmo: &VmObjectPaged, delta: NonZeroI64) {
    stack_pin_init!(let pc = vmo.make_priority_changer(delta.get()));
    if delta.get() > 0 {
        pc.as_mut().prepare_may_not_already_be_high_priority();
    }
    ksync::lock!(let mut guard = ksync::aliased_lock_policy_with::<
        _,
        _,
        _,
        _,
        CriticalMutexOrderedPolicy,
    >(vmo.lock_ref(), pc.lock(), vmo.lock_order() as usize));
    let cow_token = guard.as_mut().token_mut();
    // SAFETY: `guard` holds `pc.lock()`, the lock of the `VmCowPages` that `pc` was made for, and
    // `cow_token` is the token of that acquisition. `guard` acquired the lock just above in this
    // function, so this thread did not hold it before (the lock is not recursive) and no caller
    // frame holds a reference or cursor into the page list. This function passes the token to
    // nothing before this call and holds no such reference or cursor itself.
    unsafe { pc.as_mut().change_high_priority_count_locked(cow_token) };
}

/// Number of bytes the user-memory helpers copy at a time.
const USER_CHUNK: usize = 256;

/// Writes the next `buf.len()` bytes of the pattern from `rng` into `buf`.
fn fill_from<'a>(rng: &mut SmallRng, buf: &'a mut [MaybeUninit<u8>]) -> &'a mut [u8] {
    for slot in buf.iter_mut() {
        slot.write(rng.random());
    }
    // SAFETY: Every element of `buf` was initialized by the loop above.
    unsafe { buf.assume_init_mut() }
}

/// Compares `buf` with the next `buf.len()` bytes of the pattern from `rng`, returning the index of
/// the first mismatch with the actual and expected values.
fn find_mismatch(rng: &mut SmallRng, buf: &[u8]) -> Option<(usize, u8, u8)> {
    // `zip` stops at the end of `buf` without taking another byte from `rng`.
    let pattern = core::iter::repeat_with(|| rng.random::<u8>());
    buf.iter().zip(pattern).enumerate().find(|&(_, (&a, e))| a != e).map(|(i, (&a, e))| (i, a, e))
}

/// Fills a region of memory with a pattern based on the address of the region.
pub fn fill_region(seed: usize, buf: &mut [MaybeUninit<u8>]) -> &mut [u8] {
    fill_from(&mut SmallRng::seed_from_u64(seed as u64), buf)
}

/// Tests a region of memory against a known pattern.
pub fn test_region(seed: usize, buf: &[u8]) -> bool {
    let mismatch = find_mismatch(&mut SmallRng::seed_from_u64(seed as u64), buf);
    if let Some((i, actual, expected)) = mismatch {
        kprintln!(
            "byte at {:p} (byte {}) is incorrect: {:#x} vs {:#x}",
            ptr::from_ref(&buf[i]),
            i,
            actual,
            expected
        );
        return false;
    }
    true
}

/// Fills `buf` with a pattern seeded by its address and verifies it reads back.
pub fn fill_and_test(buf: &mut [MaybeUninit<u8>]) -> (&mut [u8], bool) {
    let seed = buf.as_ptr().addr();
    let buf = fill_region(seed, buf);
    let result = test_region(seed, buf);
    (buf, result)
}

/// Just like [`fill_region`], but for user memory.
pub fn fill_region_user(seed: usize, ptr: UserInOutPtr<c_void>, len: usize) {
    let mut rng = SmallRng::seed_from_u64(seed as u64);
    let mut chunk = [MaybeUninit::<u8>::uninit(); USER_CHUNK];
    for offset in (0..len).step_by(USER_CHUNK) {
        let bytes = fill_from(&mut rng, &mut chunk[..USER_CHUNK.min(len - offset)]);
        let dst = ptr.byte_offset(offset as isize).reinterpret::<u8>();
        assert!(dst.copy_slice_to_user(bytes).is_ok());
    }
}

/// Just like [`test_region`], but for user memory.
pub fn test_region_user(seed: usize, ptr: UserInOutPtr<c_void>, len: usize) -> bool {
    let mut rng = SmallRng::seed_from_u64(seed as u64);
    let mut chunk = [MaybeUninit::<u8>::uninit(); USER_CHUNK];
    for offset in (0..len).step_by(USER_CHUNK) {
        let src = ptr.byte_offset(offset as isize).reinterpret::<u8>();
        let actual = src
            .copy_slice_from_user(&mut chunk[..USER_CHUNK.min(len - offset)])
            .expect("copy must succeed");
        if let Some((i, actual, expected)) = find_mismatch(&mut rng, actual) {
            kprintln!(
                "user byte at {:p} (byte {}) is incorrect: {:#x} vs {:#x}",
                src.as_ptr().wrapping_add(i),
                offset + i,
                actual,
                expected
            );
            return false;
        }
    }
    true
}

/// Just like [`fill_and_test`], but for user memory.
pub fn fill_and_test_user(ptr: UserInOutPtr<c_void>, len: usize) -> bool {
    let seed = ptr.as_ptr().addr();

    // fill it with a pattern
    fill_region_user(seed, ptr, len);

    // test that the pattern is read back properly
    test_region_user(seed, ptr, len)
}

/// Helper function to allocate memory in a user address space.
pub fn alloc_user(
    aspace: &VmAspace,
    name: &NameArray<ZX_MAX_NAME_LEN>,
    size: usize,
) -> Result<UserInOutPtr<c_void>, Status> {
    assert!(aspace.is_user());

    let size = page::round_up(size);
    if size == 0 {
        return Err(Status::INVALID_ARGS);
    }

    let vmo = VmObjectPaged::create(pmm::ALLOC_FLAG_ANY, 0, size as u64)?;
    let _ = vmo.vmo().set_name(name);
    let mapping = aspace.root_vmar().unwrap().create_vm_mapping_no_overwrite(
        0,
        size,
        0,
        0,
        VmObjectPaged::into_vm_object(vmo),
        0,
        ARCH_RW_USER_FLAGS,
    )?;

    Ok(UserInOutPtr::new(ptr::with_exposed_provenance_mut(mapping.base)))
}

/// Reserves the last `size` bytes of the kernel aspace, which end at 2^64, in a private sub-VMAR
/// of the kernel root VMAR, so that no other allocation can take them, and returns it with its
/// base, or returns `None` if the kernel aspace has no root or the range is taken. The caller
/// destroys it, which also destroys the mappings in it.
pub fn reserve_kernel_aspace_top(size: usize) -> Option<(RefPtr<VmAddressRegion>, usize)> {
    let root_vmar = VmAspace::kernel_aspace().root_vmar()?;
    let base = KERNEL_ASPACE_BASE + (KERNEL_ASPACE_SIZE - size);
    let sub_vmar = root_vmar
        .create_sub_vmar(
            KERNEL_ASPACE_SIZE - size,
            size,
            0,
            vmar::flag::SPECIFIC | vmar::flag::CAN_MAP_SPECIFIC | vmar::flag::CAN_RWX_FLAGS,
            &const { NameArray::from_bytes(b"top of aspace test") },
        )
        .ok()?;
    Some((sub_vmar, base))
}
