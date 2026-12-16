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
use core::convert::Infallible;
use core::ffi::c_void;
use core::mem::MaybeUninit;
use core::num::NonZeroI64;
use core::ptr;
use fbl::{NameArray, Recyclable, RefPtr, ref_counted};
use kprint::kprintln;
use pin_init::stack_pin_init;
use rand::TryRng;
use rand::rand_core::utils;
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
        // SAFETY: `pf_flags` is `0` (no `fault::flag::FAULT_MASK` bits are set), so
        // `VmObjectInterface::get_page` permits `page_request` to be `None`.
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
pub unsafe fn verify_mapped_page_range(
    base: usize,
    mapping_size: usize,
    expected_mapped_page_count: usize,
) -> bool {
    let run = unittest::subtest!(|| {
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
            unittest::assert_err!(
                active_aspace.arch_aspace().query(base + offset),
                Status::NOT_FOUND
            );
            offset += page::SIZE;
        }
    });
    run()
}

/// Verifies that `vmo` has `expected_bytes` tracked by the continuous attribution system.
///
/// This test helper must only be called on paged, non-slice VMOs.
pub fn verify_continuous_attribution_bytes(vmo: &VmObject, expected_bytes: u64) -> bool {
    let run = unittest::subtest!(|| {
        let paged = unittest::unwrap_some!(
            vmo.as_paged(),
            "only paged VMOs have a continuously tracked populated bytes count"
        );
        unittest::expect_ne!(
            ChildType::kSlice,
            paged.child_type(),
            "slice VMOs do not have a continuously tracked populated bytes count"
        );

        if cfg!(feature = "experimental_continuous_per_vmo_attribution_enabled") {
            let cow_pages = unittest::unwrap_some!(paged.debug_get_cow_pages());
            let tracked_slots = cow_pages.debug_get_populated_slots_count() as u64;
            let tracked_bytes = (page::SIZE as u64) * tracked_slots;
            unittest::expect_eq!(expected_bytes, tracked_bytes);
        }
    });
    run()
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

/// Simple linear congruential generator used by VM unit tests.
const fn test_rand(seed: u32) -> u32 {
    seed.wrapping_mul(1664525).wrapping_add(1013904223)
}

/// Fills a region of memory with a pattern based on the address of the region.
pub fn fill_region(seed: usize, buf: &mut [MaybeUninit<u8>]) -> &mut [u8] {
    let mut val = seed as u32;
    val ^= (seed >> 32) as u32;
    let (chunks, remainder) = buf.as_chunks_mut::<4>();
    for chunk in chunks {
        chunk.write_copy_of_slice(&val.to_ne_bytes());
        val = test_rand(val);
    }
    remainder.write_copy_of_slice(&val.to_ne_bytes()[..remainder.len()]);

    // SAFETY: `buf.as_chunks_mut::<4>()` partitions the entire `buf` slice into `chunks` (each of
    // length 4) and `remainder` (with `remainder.len() < 4`). Every chunk is initialized via
    // `write_copy_of_slice(&val.to_ne_bytes())` and `remainder` is initialized via
    // `write_copy_of_slice(&val.to_ne_bytes()[..remainder.len()])`, so every `MaybeUninit<u8>`
    // element of `buf` is initialized.
    unsafe { buf.assume_init_mut() }
}

/// Tests a region of memory against a known pattern.
pub fn test_region(seed: usize, buf: &[u8]) -> bool {
    let mut val = seed as u32;
    val ^= (seed >> 32) as u32;
    let (chunks, remainder) = buf.as_chunks::<4>();
    for (i, chunk) in chunks.iter().enumerate() {
        let actual = u32::from_ne_bytes(*chunk);
        if actual != val {
            kprintln!(
                "value at {:p} ({}) is incorrect: {:#x} vs {:#x}",
                chunk.as_ptr(),
                i,
                actual,
                val
            );
            return false;
        }

        val = test_rand(val);
    }
    for (j, (actual, expected)) in remainder.iter().zip(val.to_ne_bytes()).enumerate() {
        if *actual != expected {
            kprintln!(
                "byte at {:p} (byte {}) is incorrect: {:#x} vs {:#x}",
                ptr::from_ref(actual),
                chunks.len() * 4 + j,
                *actual,
                expected
            );
            return false;
        }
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
///
/// Unlike [`fill_region`], `ptr` must be 4-byte aligned (asserted) and any trailing `len % 4`
/// bytes are not filled.
pub fn fill_region_user(seed: usize, ptr: UserInOutPtr<c_void>, len: usize) {
    let ptr = ptr.reinterpret::<u32>();
    assert!(ptr.as_ptr().addr().is_multiple_of(4));
    let mut val = seed as u32;
    val ^= (seed >> 32) as u32;
    for i in 0..(len / 4) {
        let status = ptr.element_offset(i).copy_to_user(&val);
        assert!(status.is_ok());
        val = test_rand(val);
    }
}

/// Just like [`test_region`], but for user memory.
///
/// Unlike [`test_region`], `ptr` must be 4-byte aligned (asserted) and any trailing `len % 4`
/// bytes are not checked.
pub fn test_region_user(seed: usize, ptr: UserInOutPtr<c_void>, len: usize) -> bool {
    let ptr = ptr.reinterpret::<u32>();
    assert!(ptr.as_ptr().addr().is_multiple_of(4));
    let mut val = seed as u32;
    val ^= (seed >> 32) as u32;
    for i in 0..(len / 4) {
        let p = ptr.element_offset(i);
        let actual = p.read().expect("read must succeed");
        if actual != val {
            kprintln!(
                "value at {:p} ({}) is incorrect: {:#x} vs {:#x}",
                p.as_ptr(),
                i,
                actual,
                val
            );
            return false;
        }
        val = test_rand(val);
    }
    true
}

/// Just like [`fill_and_test`], but for user memory.
///
/// Unlike [`fill_and_test`], `ptr` must be 4-byte aligned (asserted) and any trailing `len % 4`
/// bytes are neither filled nor checked.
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

/// Deterministic pseudo-random number generator implementing [`TryRng`] for VM unit tests.
#[derive(Debug)]
pub struct TestRand {
    state: u32,
}

impl TestRand {
    /// Creates a new [`TestRand`] initialized with `init`.
    pub const fn new(init: u32) -> Self {
        Self { state: init }
    }
}

impl TryRng for TestRand {
    type Error = Infallible;

    fn try_next_u32(&mut self) -> Result<u32, Infallible> {
        self.state = test_rand(self.state);
        Ok(self.state)
    }

    fn try_next_u64(&mut self) -> Result<u64, Infallible> {
        utils::next_u64_via_u32(self)
    }

    fn try_fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), Infallible> {
        utils::fill_bytes_via_next_word(dest, || self.try_next_u64())
    }
}
