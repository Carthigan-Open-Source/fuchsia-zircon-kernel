// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

// This file was split out of the parent module without changing the code in it. The glob
// import keeps the single namespace that the code had in one file, so that the move did not
// depend on writing a new import list for each file. It can be narrowed to explicit imports.
use super::*;

#[cfg(ktest)]
#[unittest::suite]
/// Tests for `VmCowRange`, `LockedPtr`, `LookupCursor`, and clone creation.
mod vm_cow_pages_rs {
    use super::clone::BATCH_PQ_UPDATE_BACKLINK_MAX_PAGES;
    use super::{
        DeferredOps, LifeCycle, LockedPtr, PAGE_CACHE, ScopedPageFreedList, SupplyOptions,
        VmCowPages, VmCowPagesOptions, VmCowRange,
    };
    use crate::arch_rs::curr_cpu_num;
    use crate::kernel::thread::{AutoPreemptDisabler, ThreadPtr};
    use crate::kernel::types::{PAddr, cpu_num_to_mask};
    use crate::page_cache::PageList;
    use crate::vm::page_source::MultiPageRequest;
    use crate::vm::pmm;
    use crate::vm::pmm_node::PmmOptDelayReuse;
    use crate::vm::scanner::AutoVmScannerDisable;
    use crate::vm::vm_object::{
        Resizability, SnapshotType, VmObject, VmObjectInterface, VmObjectInterfaceExt,
    };
    use crate::vm::vm_object_paged::VmObjectPaged;
    use crate::vm::vm_page_list::VmPageSpliceList;
    use core::mem::MaybeUninit;
    use core::ptr;
    use pin_init::{stack_pin_init, stack_try_pin_init};
    use unittest::{
        assert_ok, expect_eq, expect_err, expect_false, expect_true, unwrap_ok, unwrap_some,
    };
    use zx_status::Status;

    /// Tests dropping a `VmCowPages` that never left `Init`.
    #[test]
    fn create_test() {
        let page_size = ::page::SIZE as u64;

        // A discardable node that never leaves `Init`, as when the creation of its
        // `VmObjectPaged` fails, can be dropped: its tracker was never locked, so it is in no
        // discardable list.
        let cow = unwrap_ok!(VmCowPages::create(
            VmCowPagesOptions::NONE,
            pmm::ALLOC_FLAG_ANY,
            page_size,
            true
        ));
        expect_true!(cow.is_discardable());
        {
            ksync::lock!(let guard = cow.lock());
            expect_true!(cow.life_cycle_locked(guard.token()) == LifeCycle::Init);
        }
        drop(cow);
    }

    /// Tests various methods of VmCowRange.
    #[test]
    fn vm_cow_range_test() {
        // construction/end/is_empty
        let r1 = VmCowRange::new(0, 0);
        expect_true!(r1.is_empty());
        expect_eq!(r1.end(), 0);

        let r2 = VmCowRange::new(4096, 8192);
        expect_false!(r2.is_empty());
        expect_eq!(r2.end(), 12288);
        expect_eq!(r2.offset + r2.len, r2.end());

        let r3 = VmCowRange::new(u64::MAX, 0);
        expect_true!(r3.is_empty());
        expect_eq!(r3.end(), u64::MAX);

        let r4 = VmCowRange::new(0, u64::MAX);
        expect_false!(r4.is_empty());
        expect_eq!(r4.end(), u64::MAX);

        // page alignment
        let page_size = ::page::SIZE as u64;

        let r_aligned = VmCowRange::new(page_size, page_size * 2);
        expect_true!(r_aligned.is_page_aligned());

        let r_unaligned_len = VmCowRange::new(page_size, page_size * 2 - 1);
        expect_false!(r_unaligned_len.is_page_aligned());
        let r_unaligned_len_expanded = r_unaligned_len.expand_till_page_aligned();
        expect_true!(r_unaligned_len_expanded.is_page_aligned());
        expect_eq!(r_unaligned_len_expanded.offset, page_size);
        expect_eq!(r_unaligned_len_expanded.len, page_size * 2);

        let r_unaligned_offset = VmCowRange::new(page_size + 1, page_size);
        expect_false!(r_unaligned_offset.is_page_aligned());
        let r_unaligned_offset_expanded = r_unaligned_offset.expand_till_page_aligned();
        expect_true!(r_unaligned_offset_expanded.is_page_aligned());
        expect_eq!(r_unaligned_offset_expanded.offset, page_size);
        expect_eq!(r_unaligned_offset_expanded.len, page_size * 2);

        // offset_by/trimmed_from_start/with_length
        let r_arith = VmCowRange::new(4096, 8192);

        let r_offset = r_arith.offset_by(4096);
        expect_eq!(r_offset.offset, 8192);
        expect_eq!(r_offset.len, 8192);

        let r_trimmed = r_arith.trimmed_from_start(4096);
        expect_eq!(r_trimmed.offset, 8192);
        expect_eq!(r_trimmed.len, 4096);

        let r_length = r_arith.with_length(4096);
        expect_eq!(r_length.offset, 4096);
        expect_eq!(r_length.len, 4096);

        // cover
        let cover_base = VmCowRange::new(4096, 8192);
        let cover_next = VmCowRange::new(8192, 8192);
        let cover1 = cover_base.cover(cover_next);
        expect_eq!(cover1.offset, 4096);
        expect_eq!(cover1.len, 12288);

        let disjoint1 = VmCowRange::new(4096, 4096);
        let disjoint2 = VmCowRange::new(16384, 4096);
        let cover2 = disjoint1.cover(disjoint2);
        expect_eq!(cover2.offset, 4096);
        expect_eq!(cover2.len, 16384);

        let empty_range = VmCowRange::new(0, 0);
        let cover_empty1 = cover_base.cover(empty_range);
        expect_eq!(cover_empty1.offset, cover_base.offset);
        expect_eq!(cover_empty1.len, cover_base.len);

        let cover_empty2 = empty_range.cover(cover_base);
        expect_eq!(cover_empty2.offset, cover_base.offset);
        expect_eq!(cover_empty2.len, cover_base.len);

        // is_bounded_by incl. the overflow case
        let r_bounded = VmCowRange::new(4096, 8192);
        expect_true!(r_bounded.is_bounded_by(16384));
        expect_true!(r_bounded.is_bounded_by(12288));
        expect_false!(r_bounded.is_bounded_by(12287));
        expect_false!(r_bounded.is_bounded_by(4096));

        let overflow_r = VmCowRange::new(u64::MAX - 4095, 8192);
        expect_false!(overflow_r.is_bounded_by(u64::MAX));
    }

    /// Tests `LookupCursor`.
    #[test]
    fn lookup_cursor_test() {
        let _scanner_disable = AutoVmScannerDisable::new();
        let page_size = ::page::SIZE as u64;
        let vmo_size = 3 * page_size;
        let vmo = unwrap_ok!(VmObjectPaged::create(pmm::ALLOC_FLAG_ANY, 0, vmo_size));
        assert_ok!(vmo.commit_range(0, page_size));

        {
            stack_pin_init!(let deferred = vmo.make_deferred_ops());
            stack_pin_init!(let page_req = MultiPageRequest::new());
            ksync::lock!(let mut guard = vmo.lock());

            {
                stack_try_pin_init!(
                    // SAFETY: `guard` holds `vmo`'s lock, `vmo_size` and `page_size` are
                    // page-aligned, and `page_size` is non-zero. The cow pages of `vmo` are alive
                    // and not hidden, and have no ancestor for a cursor to lock: `vmo` was created
                    // above by `VmObjectPaged::create` and has not been cloned.
                    let bad = unsafe {
                        vmo.get_lookup_cursor_locked(
                            guard.as_mut().token_mut(),
                            vmo_size,
                            page_size,
                        )
                    }
                );
                expect_err!(bad, Status::OUT_OF_RANGE);
            }

            {
                stack_try_pin_init!(
                    // SAFETY: `guard` holds `vmo`'s lock, `0` and `vmo_size` are page-aligned, and
                    // `vmo_size` is non-zero. The cow pages of `vmo` are alive, not hidden and have
                    // no ancestor, as above.
                    let cursor = unsafe {
                        vmo.get_lookup_cursor_locked(guard.as_mut().token_mut(), 0, vmo_size)
                    }
                );
                let mut cursor = unwrap_ok!(cursor);
                expect_true!(cursor.lock_is_held());
                cursor.as_mut().disable_mark_accessed();

                // `paddrs` is empty, so 0 pages are requested within the 3-page window.
                expect_eq!(cursor.as_mut().if_exist_pages(true, &mut []).len(), 0);

                let mut paddrs = [MaybeUninit::<PAddr>::uninit(); 3];
                // `paddrs.len() == 3` fits in the 3 remaining pages of `cursor`.
                let found = cursor.as_mut().if_exist_pages(true, &mut paddrs);
                expect_eq!(found.len(), 1);

                // 2 pages remain in `cursor`'s 3-page window after `found.len() == 1`.
                let skipped = cursor.as_mut().skip_missing_pages();
                expect_eq!(skipped, 2);
            }

            {
                stack_try_pin_init!(
                    // SAFETY: `guard` holds `vmo`'s lock, `0` and `page_size` are page-aligned,
                    // and `page_size` is non-zero. The cow pages of `vmo` are alive, not hidden and
                    // have no ancestor, as above.
                    let cursor = unsafe {
                        vmo.get_lookup_cursor_locked(guard.as_mut().token_mut(), 0, page_size)
                    }
                );
                let mut cursor = unwrap_ok!(cursor);
                cursor.as_mut().disable_mark_accessed();
                // 1 page remains in `cursor`, and page 0 was committed above.
                expect_true!(cursor.as_mut().maybe_page(false).is_some());
            }

            {
                stack_try_pin_init!(
                    // SAFETY: `guard` holds `vmo`'s lock, `page_size` and `2 * page_size` are
                    // page-aligned, and `2 * page_size` is non-zero. The cow pages of `vmo` are
                    // alive, not hidden and have no ancestor, as above.
                    let cursor = unsafe {
                        vmo.get_lookup_cursor_locked(
                            guard.as_mut().token_mut(),
                            page_size,
                            2 * page_size,
                        )
                    }
                );
                let mut cursor = unwrap_ok!(cursor);
                // 2 pages remain in `cursor`.
                expect_true!(cursor.as_mut().maybe_page(false).is_none());

                // SAFETY: `deferred` belongs to `vmo`, `1` is non-zero and fits in the 1 remaining
                // page of `cursor`, and `page_req` has no active request. This test took the lock
                // of `vmo` itself above, runs no raw traversal of its page list and holds no
                // reference into it.
                let owned = unwrap_ok!(unsafe {
                    cursor.as_mut().require_owned_page(
                        true,
                        1,
                        deferred.as_mut(),
                        page_req.as_ref(),
                        None,
                    )
                });
                expect_true!(owned.writable);
            }
            {
                stack_try_pin_init!(
                    // SAFETY: `guard` holds `vmo`'s lock, `page_size` is page-aligned, and
                    // `page_size` is non-zero. The cow pages of `vmo` are alive, not hidden and
                    // have no ancestor, as above.
                    let cursor = unsafe {
                        vmo.get_lookup_cursor_locked(
                            guard.as_mut().token_mut(),
                            page_size,
                            page_size,
                        )
                    }
                );
                let mut cursor = unwrap_ok!(cursor);
                // SAFETY: `deferred` belongs to `vmo`, `1` is non-zero and fits in the 1 remaining
                // page of `cursor`, and `page_req` has no active request. This test took the lock
                // of `vmo` itself above, runs no raw traversal of its page list and holds no
                // reference into it.
                let readable = unwrap_ok!(unsafe {
                    cursor.as_mut().require_page(
                        false,
                        1,
                        deferred.as_mut(),
                        page_req.as_ref(),
                        None,
                    )
                });
                expect_false!(readable.writable);
            }
        }
    }

    /// Tests `LockedPtr` acquire, `locked_or`, `move_from`, `step_to_parent`, and release/drop.
    #[test]
    fn locked_ptr_test() {
        let _scanner_disable = AutoVmScannerDisable::new();
        let page_size = ::page::SIZE as u64;
        let vmo1 = unwrap_ok!(VmObjectPaged::create(pmm::ALLOC_FLAG_ANY, 0, page_size));
        let vmo2 = unwrap_ok!(VmObjectPaged::create(pmm::ALLOC_FLAG_ANY, 0, 2 * page_size));
        let cow1 = vmo1.cow_pages();
        let cow2 = vmo2.cow_pages();
        // Both are anonymous roots and so share a lock order; holding both at once (as `move_from`
        // below does) needs `cow2` acquired with a strictly greater order.
        let cow2_order = cow1.lock_order() + VmCowPages::LOCK_ORDER_DELTA;

        expect_false!(vmo1.lock_is_held());
        ksync::lock!(let lp = LockedPtr::empty());
        expect_true!(lp.is_none());
        expect_false!(lp.is_some());
        expect_true!(lp.get().is_none());
        lp.as_mut().release();
        expect_true!(lp.is_none());

        // `locked_or` falls back to `cow1` when `lp` is empty.
        {
            ksync::lock!(let guard = cow1.lock());
            let (target, tok) = lp.locked_or(cow1, guard.token());
            expect_eq!(target.size_locked(tok), page_size);
        }
        expect_false!(vmo1.lock_is_held());

        // A root has no parent to step to.
        {
            ksync::lock!(let guard = cow1.lock());
            expect_false!(lp.as_mut().step_to_parent(cow1, guard.token()));
            expect_true!(lp.is_none());
        }

        // Move a freshly acquired `cow1` into `lp`, test `locked` and `locked_mut`.
        {
            ksync::lock!(let held = LockedPtr::new(cow1));
            expect_true!(held.is_some());
            lp.as_mut().move_from(held.as_mut());
            expect_true!(held.is_none());
        }
        expect_true!(lp.is_some());
        expect_true!(vmo1.lock_is_held());
        {
            let (target, tok) = lp.locked();
            expect_eq!(target.size_locked(tok), page_size);
        }
        {
            let (target, tok) = lp.as_mut().locked_mut();
            expect_eq!(target.size_locked(tok), page_size);
        }

        // `move_from` releases `cow1` and takes over `cow2`, acquired before `cow1` is released.
        {
            ksync::lock!(let held = LockedPtr::with_order(cow2, cow2_order));
            expect_true!(vmo1.lock_is_held());
            expect_true!(vmo2.lock_is_held());
            lp.as_mut().move_from(held.as_mut());
            expect_true!(held.is_none());
        }
        expect_false!(vmo1.lock_is_held());
        expect_true!(vmo2.lock_is_held());
        {
            let (target, tok) = lp.locked();
            expect_eq!(target.size_locked(tok), 2 * page_size);
        }

        // Moving from an empty `LockedPtr` releases the lock and leaves `lp` empty.
        {
            ksync::lock!(let none = LockedPtr::empty());
            lp.as_mut().move_from(none);
        }
        expect_true!(lp.is_none());
        expect_false!(vmo2.lock_is_held());

        // Explicit release of a held `LockedPtr` drops the lock.
        {
            ksync::lock!(let held = LockedPtr::new(cow2));
            expect_true!(vmo2.lock_is_held());
            held.as_mut().release();
            expect_true!(held.is_none());
            expect_false!(vmo2.lock_is_held());
        }

        // Dropping a held `LockedPtr` releases the lock.
        {
            ksync::lock!(let held = LockedPtr::new(cow2));
            expect_true!(vmo2.lock_is_held());
        }
        expect_false!(vmo2.lock_is_held());

        // `step_to_parent` acquires the parent before releasing the child, and leaves the child's
        // lock (held by the caller's token) alone.
        let child = unwrap_ok!(vmo1.create_clone(
            Resizability::NonResizable,
            SnapshotType::OnWrite,
            0,
            page_size,
            false,
        ));
        let child = VmObject::downcast_paged(child).expect("clone is paged");
        let child_cow = child.cow_pages();
        let parent = child_cow.debug_get_parent().expect("clone has a parent");
        // The lockdep precondition for acquiring the parent while holding the child (without
        // lockdep `lock_order()` is a placeholder).
        if cfg!(with_lock_dep) {
            expect_true!(parent.lock_order() > child_cow.lock_order());
        }
        {
            // Acquire the child with its lock order, as a hierarchy walk does, so that lockdep
            // checks the ordered child-to-parent acquisition.
            ksync::lock!(let guard = LockedPtr::new(child_cow));
            ksync::lock!(let walker = LockedPtr::empty());
            expect_true!(walker.as_mut().step_to_parent(child_cow, guard.locked_token()));
            expect_true!(walker.get().is_some_and(|p| ptr::eq(p, &*parent)));
            expect_true!(parent.lock_is_held());
            expect_true!(child.lock_is_held());
            // The hidden root has no parent to step to. `walker` holds the parent, so the
            // fallback node and token passed here are not used.
            expect_false!(walker.as_mut().step_to_parent(child_cow, guard.locked_token()));
            expect_true!(walker.get().is_some_and(|p| ptr::eq(p, &*parent)));
            walker.as_mut().release();
            expect_false!(parent.lock_is_held());
            expect_true!(child.lock_is_held());
        }
        expect_false!(child.lock_is_held());
    }

    /// Tests that freeing once-pinned pages via `ScopedPageFreedList` requests delayed reuse.
    #[test]
    fn ever_pinned_hidden_page_free_test() {
        let _scanner_disable = AutoVmScannerDisable::new();
        let page_size = ::page::SIZE as u64;

        // Pin to a single CPU so per-CPU `PAGE_CACHE` occupancy checks are deterministic.
        // SAFETY: Kernel unit tests run after threading is initialized.
        let current_thread = unsafe { ThreadPtr::current() };
        // SAFETY: `current_thread` is valid for the duration of this test.
        let original_affinity = unsafe { current_thread.get_cpu_affinity() };
        let _restore_affinity = ::zr::defer(|| {
            // SAFETY: `current_thread` is valid for the duration of this test.
            unsafe { current_thread.set_cpu_affinity(original_affinity) };
        });
        {
            let _preempt_disable = AutoPreemptDisabler::new();
            // SAFETY: `current_thread` is valid for the duration of this test.
            unsafe { current_thread.set_cpu_affinity(cpu_num_to_mask(curr_cpu_num())) };
        }

        // Creates a VMO and a full snapshot, optionally pinning and unpinning the page first, and
        // forks the page in the snapshot so the hidden parent's page is only visible to `vmo`.
        // `clone_new_hidden_parent_locked` moves `ever_pinned` to the hidden parent and clears it
        // on `vmo`.
        macro_rules! make_vmos {
            ($pin:expr) => {{
                let vmo = unwrap_ok!(VmObjectPaged::create(pmm::ALLOC_FLAG_ANY, 0, page_size));
                let val: u32 = 0x42;
                assert_ok!(vmo.write(0, &val.to_le_bytes()));
                if $pin {
                    assert_ok!(vmo.commit_range_pinned(0, page_size, true));
                    vmo.unpin(0, page_size);
                }

                let clone = unwrap_ok!(vmo.create_clone(
                    Resizability::NonResizable,
                    SnapshotType::Full,
                    0,
                    page_size,
                    true,
                ));
                let val2: u32 = 0x43;
                assert_ok!(clone.write(0, &val2.to_le_bytes()));

                let cow = vmo.cow_pages();
                let hidden_parent = cow.debug_get_parent().expect("vmo has hidden parent");
                expect_eq!(PmmOptDelayReuse::Default, cow.should_delay_reuse_on_free());
                let expected_parent_delay =
                    if $pin { PmmOptDelayReuse::Yes } else { PmmOptDelayReuse::Default };
                expect_eq!(expected_parent_delay, hidden_parent.should_delay_reuse_on_free());
                (vmo, clone)
            }};
        }

        // Ensures the current CPU's `PAGE_CACHE` is populated and has at least one free slot below
        // `reserve_pages` so an unpinned 1-page free increments `available_pages` by 1 while a
        // delayed-reuse free bypasses `PAGE_CACHE`.
        macro_rules! prepare_page_cache_slot {
            ($held:ident) => {{
                // SAFETY: Kernel unit test runs with per-CPU/thread state initialized in
                // non-interrupt, blockable `Running` context (no spinlocks, locks, or current
                // `Thread`/`SchedulerState` refs held); `CpuCacheGuard` is private to `page_cache`.
                let page = unwrap_ok!(unsafe { PAGE_CACHE.alloc_page() });
                // SAFETY: By `PageCache::alloc_page`'s postcondition, `page` is a valid,
                // exclusively owned, unlinked page; ownership transfers into `$held`.
                unsafe { $held.as_mut().list_mut().push_back_raw(page.as_non_null()) };
                // SAFETY: Same initialized, non-interrupt, blockable `Running` context as above;
                // `CpuCacheGuard` is private to `page_cache`.
                if unsafe { PAGE_CACHE.available_pages() } == PAGE_CACHE.reserve_pages() {
                    // SAFETY: Same initialized, non-interrupt, blockable `Running` context as
                    // above; `CpuCacheGuard` is private to `page_cache`.
                    let page = unwrap_ok!(unsafe { PAGE_CACHE.alloc_page() });
                    // SAFETY: By `PageCache::alloc_page`'s postcondition, `page` is a valid,
                    // exclusively owned, unlinked page; ownership transfers into `$held`.
                    unsafe { $held.as_mut().list_mut().push_back_raw(page.as_non_null()) };
                }
            }};
        }

        for pin in [false, true] {
            // `release_owned_pages_locked` (used by `dead_transition_locked` and `resize`).
            {
                let (vmo, _clone) = make_vmos!(pin);
                let cow = vmo.cow_pages();
                stack_pin_init!(let held = PageList::new());
                prepare_page_cache_slot!(held);
                stack_pin_init!(let freed_list = ScopedPageFreedList::new());
                {
                    ksync::lock!(let guard = LockedPtr::new(cow));
                    let (cow_ref, token) = guard.as_mut().locked_mut();
                    // SAFETY: `token` is for `cow`'s lock acquired with its lock order and no
                    // other `VmCowPages` lock is held (satisfying no-ancestor-lock and lockdep
                    // ordering), the test runs in a blockable thread context with no spinlocks or
                    // active `ChainLockTransaction`, `0` is page-aligned and within `cow`'s size,
                    // `cow` is not hidden, no page list reference/cursor is live, and `freed_list`
                    // is freed against `cow` below.
                    unsafe {
                        cow_ref.release_owned_pages_locked(token, 0, None, freed_list.as_mut());
                    }
                    expect_eq!(freed_list.delay_reuse, pin);
                    expect_false!(freed_list.list.is_empty());
                }
                let (before, after) = {
                    let _preempt_disable = AutoPreemptDisabler::new();
                    // SAFETY: Kernel unit test runs with per-CPU/thread state initialized in
                    // non-interrupt thread context with preemption already disabled by
                    // `AutoPreemptDisabler` (so the internal guard does not flush); `CpuCacheGuard`
                    // is private to `page_cache`.
                    let before = unsafe { PAGE_CACHE.available_pages() };
                    // SAFETY: `freed_list` started empty (`ScopedPageFreedList::new()`) and was
                    // populated solely by `release_owned_pages_locked` from `cow`'s anonymous
                    // hierarchy above. Test runs with per-CPU/thread state initialized in
                    // non-interrupt blockable context with no spinlocks held and preemption
                    // disabled by `AutoPreemptDisabler`.
                    unsafe { freed_list.as_mut().free_pages(cow) };
                    // SAFETY: Kernel unit test runs with per-CPU/thread state initialized in
                    // non-interrupt thread context with preemption already disabled by
                    // `AutoPreemptDisabler` (so the internal guard does not flush); `CpuCacheGuard`
                    // is private to `page_cache`.
                    let after = unsafe { PAGE_CACHE.available_pages() };
                    (before, after)
                };
                expect_eq!(after, if pin { before } else { before + 1 });
                expect_false!(freed_list.delay_reuse);
                expect_true!(freed_list.list.is_empty());
                expect_eq!(PmmOptDelayReuse::Default, cow.should_delay_reuse_on_free());
            }

            // `zero_pages_locked` (Rust `decrement_cow_content_share_count`).
            {
                let (vmo, _clone) = make_vmos!(pin);
                let cow = vmo.cow_pages();
                stack_pin_init!(let held = PageList::new());
                prepare_page_cache_slot!(held);
                let mut preempt_disable = AutoPreemptDisabler::new_deferred();
                let before;
                {
                    stack_pin_init!(let deferred = DeferredOps::new(cow));
                    stack_pin_init!(let page_req = MultiPageRequest::new());
                    {
                        ksync::lock!(let guard = LockedPtr::new(cow));
                        let (cow_ref, token) = guard.as_mut().locked_mut();
                        // SAFETY: `token` is for `cow`'s lock acquired with its lock order and no
                        // other `VmCowPages` lock is held (satisfying no-ancestor-lock and lockdep
                        // ordering), the test runs in a blockable thread context with no spinlocks
                        // or active `ChainLockTransaction`, the range is page-aligned and within
                        // `cow`'s size, `deferred` was constructed for `cow`, `page_req` has no
                        // active request, and `cow` is alive and not hidden. This test took the
                        // lock of `cow` itself just above, runs no raw traversal of its page list
                        // and holds no reference into it.
                        let (res, zeroed) = unsafe {
                            cow_ref.zero_pages_locked(
                                token,
                                VmCowRange::new(0, page_size),
                                false,
                                deferred.as_mut(),
                                page_req.as_ref(),
                            )
                        };
                        assert_ok!(res);
                        expect_eq!(zeroed, page_size);
                        expect_eq!(deferred.freed_list.delay_reuse, pin);
                        expect_false!(deferred.freed_list.list.is_empty());
                    }
                    preempt_disable.disable();
                    // SAFETY: Kernel unit test runs with per-CPU/thread state initialized in
                    // non-interrupt thread context with preemption already disabled by
                    // `AutoPreemptDisabler` (so the internal guard does not flush); `CpuCacheGuard`
                    // is private to `page_cache`.
                    before = unsafe { PAGE_CACHE.available_pages() };
                }
                // SAFETY: Kernel unit test runs with per-CPU/thread state initialized in
                // non-interrupt thread context with preemption already disabled by
                // `AutoPreemptDisabler` (so the internal guard does not flush); `CpuCacheGuard` is
                // private to `page_cache`.
                let after = unsafe { PAGE_CACHE.available_pages() };
                drop(preempt_disable);
                expect_eq!(after, if pin { before } else { before + 1 });
                expect_eq!(PmmOptDelayReuse::Default, cow.should_delay_reuse_on_free());
            }

            // `supply_pages_locked`.
            {
                let (vmo, _clone) = make_vmos!(pin);
                let cow = vmo.cow_pages();
                let src = unwrap_ok!(VmObjectPaged::create(pmm::ALLOC_FLAG_ANY, 0, page_size));
                let val: u32 = 0x44;
                assert_ok!(src.write(0, &val.to_le_bytes()));
                stack_pin_init!(let pages = VmPageSpliceList::new());
                assert_ok!(src.take_pages(0, page_size, pages.as_mut()));

                stack_pin_init!(let held = PageList::new());
                prepare_page_cache_slot!(held);
                let mut preempt_disable = AutoPreemptDisabler::new_deferred();
                let before;
                {
                    stack_pin_init!(let deferred = DeferredOps::new(cow));
                    {
                        ksync::lock!(let guard = LockedPtr::new(cow));
                        let (cow_ref, token) = guard.as_mut().locked_mut();
                        // SAFETY: `token` witnesses ownership of `cow`'s own lock, acquired with
                        // its lock order. `cow` has a hidden parent (see `make_vmos`), whose lock
                        // is not held here, and
                        // no other `VmCowPages` lock is held (satisfying no-ancestor-lock and
                        // lockdep ordering); the test runs in a blockable thread context with no
                        // spinlocks or active `ChainLockTransaction`. `cow` is the visible node of
                        // an anonymous VMO, so it is not hidden, has no page source and is not
                        // contiguous. The range is page-aligned and `deferred` was constructed for
                        // `cow`. `pages` was filled and finalized by `src.take_pages(0, page_size)`
                        // above, so it is at position 0 with length `page_size`, and `take_pages`
                        // removed its content from `src`'s page list and the page queues: an
                        // `OBJECT`-state page owned by its one slot and in no queue or list, which
                        // meets the contract of `free_page`, or a non-temporary reference. This
                        // test took the lock of `cow` itself just above, runs no raw traversal of
                        // its page list and holds no reference into it.
                        assert_ok!(unsafe {
                            cow_ref.supply_pages_locked(
                                token,
                                VmCowRange::new(0, page_size),
                                pages.as_mut(),
                                SupplyOptions::TransferData,
                                deferred.as_mut(),
                            )
                        });
                        expect_eq!(deferred.freed_list.delay_reuse, pin);
                        expect_false!(deferred.freed_list.list.is_empty());
                    }
                    preempt_disable.disable();
                    // SAFETY: Kernel unit test runs with per-CPU/thread state initialized in
                    // non-interrupt thread context with preemption already disabled by
                    // `AutoPreemptDisabler` (so the internal guard does not flush); `CpuCacheGuard`
                    // is private to `page_cache`.
                    before = unsafe { PAGE_CACHE.available_pages() };
                }
                // SAFETY: Kernel unit test runs with per-CPU/thread state initialized in
                // non-interrupt thread context with preemption already disabled by
                // `AutoPreemptDisabler` (so the internal guard does not flush); `CpuCacheGuard` is
                // private to `page_cache`.
                let after = unsafe { PAGE_CACHE.available_pages() };
                drop(preempt_disable);
                expect_eq!(after, if pin { before } else { before + 1 });
                expect_eq!(PmmOptDelayReuse::Default, cow.should_delay_reuse_on_free());
            }

            // `unmap_and_free_pages_locked` into `DeferredOps` followed by a snapshot clearing
            // `ever_pinned` on `cow` after unlock and before `DeferredOps` drops.
            {
                let vmo = unwrap_ok!(VmObjectPaged::create(pmm::ALLOC_FLAG_ANY, 0, page_size));
                let val: u32 = 0x42;
                assert_ok!(vmo.write(0, &val.to_le_bytes()));
                if pin {
                    assert_ok!(vmo.commit_range_pinned(0, page_size, true));
                    vmo.unpin(0, page_size);
                }
                let cow = vmo.cow_pages();

                stack_pin_init!(let held = PageList::new());
                prepare_page_cache_slot!(held);
                let mut preempt_disable = AutoPreemptDisabler::new_deferred();
                let before;
                let _clone;
                {
                    stack_pin_init!(let deferred = DeferredOps::new(cow));
                    {
                        ksync::lock!(let guard = LockedPtr::new(cow));
                        let (cow_ref, token) = guard.as_mut().locked_mut();
                        // SAFETY: `guard` holds `cow_ref`'s own lock, witnessed by `token`, and
                        // `deferred` was constructed for `cow`.
                        let freed = unwrap_ok!(unsafe {
                            cow_ref.unmap_and_free_pages_locked(
                                token,
                                0,
                                page_size,
                                deferred.as_mut(),
                            )
                        });
                        expect_eq!(freed, 1);
                        expect_eq!(deferred.freed_list.delay_reuse, pin);
                        expect_false!(deferred.freed_list.list.is_empty());
                    }
                    // Simulate a concurrent snapshot racing between releasing `cow`'s lock and
                    // running `DeferredOps::drop`, which clears `ever_pinned` on `cow`.
                    _clone = unwrap_ok!(vmo.create_clone(
                        Resizability::NonResizable,
                        SnapshotType::Full,
                        0,
                        page_size,
                        true,
                    ));
                    expect_eq!(PmmOptDelayReuse::Default, cow.should_delay_reuse_on_free());

                    preempt_disable.disable();
                    // SAFETY: Kernel unit test runs with per-CPU/thread state initialized in
                    // non-interrupt thread context with preemption already disabled by
                    // `AutoPreemptDisabler` (so the internal guard does not flush); `CpuCacheGuard`
                    // is private to `page_cache`.
                    before = unsafe { PAGE_CACHE.available_pages() };
                }
                // SAFETY: Kernel unit test runs with per-CPU/thread state initialized in
                // non-interrupt thread context with preemption already disabled by
                // `AutoPreemptDisabler` (so the internal guard does not flush); `CpuCacheGuard` is
                // private to `page_cache`.
                let after = unsafe { PAGE_CACHE.available_pages() };
                drop(preempt_disable);
                expect_eq!(after, if pin { before } else { before + 1 });
            }
        }
    }

    /// Returns the root of the hierarchy that `vmo` is in.
    fn hierarchy_root(vmo: &VmObjectPaged) -> RefPtr<VmCowPages> {
        ksync::lock!(let guard = LockedPtr::new(vmo.cow_pages()));
        let (start, tok) = guard.locked();
        ksync::lock!(let current = LockedPtr::empty());
        while current.as_mut().step_to_parent(start, tok) {}
        let (root, _root_tok) = current.locked_or(start, tok);
        RefPtr::from_ref(root)
    }

    /// Tests `range_change_update_cow_children` with unaligned ranges on a node with children.
    #[test]
    fn range_change_update_cow_children_unaligned_test() {
        let _scanner_disable = AutoVmScannerDisable::new();
        let page_size = ::page::SIZE as u64;

        // Cloning `vmo` moves its pages to a hidden root that has `vmo` and `clone` as its
        // children. Neither child has content of its own, so each of them sees the root in any
        // range, and the walk applies the operation to every range that it projects onto them.
        let vmo = unwrap_ok!(VmObjectPaged::create(pmm::ALLOC_FLAG_ANY, 0, 2 * page_size));
        assert_ok!(vmo.commit_range(0, 2 * page_size));
        let clone = unwrap_ok!(vmo.create_clone(
            Resizability::NonResizable,
            SnapshotType::Full,
            0,
            2 * page_size,
            true,
        ));
        let root_ref = hierarchy_root(&vmo);
        {
            ksync::lock!(let guard = root_ref.lock());
            expect_eq!(root_ref.children_list_len_locked(guard.token()), 2);
        }

        // The walk expands each range to page alignment before it projects it onto a child. The
        // mapping update that it then does for the child debug-asserts that its range is
        // page-aligned, so without the expansion each of these ranges fails that assertion.
        let ranges = [
            // Within the first page.
            VmCowRange::new(1, 1),
            // Across the boundary between the two pages.
            VmCowRange::new(page_size - 1, 2),
            // Within the second page, up to one byte short of its end.
            VmCowRange::new(page_size + 1, page_size - 2),
        ];
        for range in ranges {
            // SAFETY: The lock of `root_ref` is not held. Each range, expanded to page alignment,
            // is within the two pages of the hierarchy, so it has no overflow. No node of the
            // hierarchy is mapped anywhere, in particular not in the kernel address space, so
            // every subrange satisfies the preconditions of
            // `VmObjectPaged::range_change_update_locked`.
            unsafe { root_ref.range_change_update_cow_children(range, RangeChangeOp::Unmap) };
        }

        drop(clone);
        drop(vmo);
    }

    /// Tests `TreeWalkCursor` traversal/skip/reset and `debug_dump_tree`.
    #[test]
    fn tree_walk_cursor_and_descendants_test() {
        let _scanner_disable = AutoVmScannerDisable::new();
        let page_size = ::page::SIZE as u64;

        // Build a 3-level hierarchy:
        //         hidden_root
        //          /       \
        //     clone_a   hidden_mid
        //                /      \
        //              vmo     clone_b
        let vmo = unwrap_ok!(VmObjectPaged::create(pmm::ALLOC_FLAG_ANY, 0, 2 * page_size));
        let clone_a = unwrap_ok!(vmo.create_clone(
            Resizability::NonResizable,
            SnapshotType::Full,
            0,
            2 * page_size,
            true,
        ));
        // Commit a page in `vmo` so `clone_b` cannot attach directly to `hidden_root` and must
        // insert an intermediate hidden parent between `hidden_root` and `{vmo, clone_b}`.
        assert_ok!(vmo.commit_range(page_size, page_size));
        let clone_b = unwrap_ok!(vmo.create_clone(
            Resizability::NonResizable,
            SnapshotType::Full,
            page_size,
            page_size,
            true,
        ));

        // Walk up to the hidden root of the hierarchy.
        let root_ref = hierarchy_root(&vmo);

        // `TreeWalkCursor::with` full pre-order walk visits all 5 nodes (root + 4 descendants)
        // with max depth 2 and 3 leaves, tracking cumulative parent offsets and depths accurately
        // across sibling subtrees.
        let clone_b_paged = unwrap_some!(VmObject::downcast_paged(clone_b.clone()));
        let mut visited_count = 0usize;
        let mut max_depth = 0i32;
        let mut leaf_count = 0usize;
        let mut clone_b_offset = None;
        let mut clone_b_depth = None;
        let mut vmo_depth = None;
        let mut other_bad = false;
        TreeWalkCursor::with(&root_ref, |mut cursor| {
            loop {
                visited_count += 1;
                let depth = cursor.debug_depth();
                if depth > max_depth {
                    max_depth = depth;
                }
                let (node, tok) = cursor.cur();
                let offset = cursor.current_offset();
                if ptr::eq(node, &*root_ref) {
                    other_bad |= offset != 0 || depth != 0;
                } else if ptr::eq(node, clone_b_paged.cow_pages()) {
                    clone_b_offset = Some(offset);
                    clone_b_depth = Some(depth);
                } else if ptr::eq(node, vmo.cow_pages()) {
                    other_bad |= offset != 0;
                    vmo_depth = Some(depth);
                } else {
                    other_bad |= offset != 0 || depth != 1;
                }
                if node.children_list_len_locked(tok) == 0 {
                    leaf_count += 1;
                }
                if !cursor.as_mut().next_child() {
                    break;
                }
            }
        });
        expect_eq!(visited_count, 5);
        expect_eq!(max_depth, 2);
        expect_eq!(leaf_count, 3);
        expect_true!(clone_b_offset == Some(page_size));
        expect_true!(clone_b_depth == Some(2));
        expect_true!(vmo_depth == Some(2));
        expect_false!(other_bad);
        // `TreeWalkCursor::next_sibling` skips a node's subtree: descending once from the root and
        // then calling `next_sibling` visits only the 2 direct children of `root_ref`.
        let mut direct_children = 0usize;
        let mut direct_depth_bad = false;
        TreeWalkCursor::with(&root_ref, |mut cursor| {
            let mut has = cursor.as_mut().next_child();
            while has {
                direct_children += 1;
                direct_depth_bad |= cursor.debug_depth() != 1;
                has = cursor.as_mut().next_sibling();
            }
        });
        expect_eq!(direct_children, 2);
        expect_false!(direct_depth_bad);

        // Early exit via `PinnedDrop` (`reset`) while still at the root covers `erase_same_locked`.
        let (at_root_depth, at_root_offset) = TreeWalkCursor::with(&root_ref, |cursor| {
            (cursor.debug_depth(), cursor.current_offset())
        });
        expect_eq!(at_root_depth, 0);
        expect_eq!(at_root_offset, 0);

        // Early exit via `PinnedDrop` (`reset`) after visiting a single node covers
        // `erase_distinct_locked` and leaves the cursor lists empty (asserted on teardown).
        let saw_first_child =
            TreeWalkCursor::with(&root_ref, |mut cursor| cursor.as_mut().next_child());
        expect_true!(saw_first_child);

        drop(clone_b);
        drop(clone_a);
        drop(vmo);
        drop(root_ref);

        // `debug_dump_tree` on a non-`Alive` (`Dead`) node takes the cold path without panicking
        // in `TreeWalkCursor::with_locked`.
        let dead_vmo = unwrap_ok!(VmObjectPaged::create(pmm::ALLOC_FLAG_ANY, 0, page_size));
        let dead_cow = RefPtr::from_ref(dead_vmo.cow_pages());
        drop(dead_vmo);
        {
            ksync::lock!(let guard = dead_cow.lock());
            expect_eq!(dead_cow.life_cycle_locked(guard.token()), LifeCycle::Dead);
        }
        dead_cow.debug_dump_tree();
    }

    /// Tests bidirectional clone page backlink updates across a `BatchPQUpdateBacklink` flush.
    #[test]
    fn clone_new_hidden_parent_backlink_test() {
        let _scanner_disable = AutoVmScannerDisable::new();
        let page_size = ::page::SIZE as u64;
        // More pages than fit in one batch, and not a whole number of batches, so that both the
        // flush of a full batch and the final flush of a partial one are exercised.
        let page_count = BATCH_PQ_UPDATE_BACKLINK_MAX_PAGES as u64 + 3;
        let vmo_size = page_count * page_size;
        let vmo = unwrap_ok!(VmObjectPaged::create(pmm::ALLOC_FLAG_ANY, 0, vmo_size));
        assert_ok!(vmo.commit_range(0, vmo_size));
        let cow = vmo.cow_pages();

        let clone = unwrap_ok!(vmo.create_clone(
            Resizability::NonResizable,
            SnapshotType::Full,
            0,
            vmo_size,
            false,
        ));
        let clone = unwrap_some!(VmObject::downcast_paged(clone));
        let clone_cow = clone.cow_pages();
        let hidden_parent = unwrap_some!(cow.debug_get_parent());
        expect_true!(clone_cow.debug_get_parent().is_some_and(|p| ptr::eq(&*p, &*hidden_parent)));

        for i in 0..page_count {
            let offset = i * page_size;
            // Both leaf nodes are left with a parent content marker for the page.
            expect_true!(cow.debug_is_parent_content(offset));
            expect_true!(clone_cow.debug_is_parent_content(offset));

            // No other `VmCowPages` lock is acquired while held, so unordered locking is valid.
            ksync::lock!(let guard = hidden_parent.lock());
            let page = hidden_parent.debug_get_page_locked(guard.token(), offset);
            expect_true!(page.is_some());
            if let Some(page) = page {
                // SAFETY: `page` is in the page list of `hidden_parent`, so it is in the `OBJECT`
                // state, and `guard` holds the lock of `hidden_parent`, which every writer of the
                // backlink and of the share count of the page holds.
                let object = unsafe { page.get_object() };
                // SAFETY: As above.
                let page_offset = unsafe { page.get_page_offset() };
                // SAFETY: As above.
                let share_count = unsafe { page.get_share_count() };
                expect_eq!(object, hidden_parent.as_raw().cast::<core::ffi::c_void>());
                expect_eq!(page_offset, offset);
                // The page is shared between the two leaf nodes.
                expect_eq!(share_count, 1);
            }
        }
    }
}
