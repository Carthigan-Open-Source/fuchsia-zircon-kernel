// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

// This file was split out of the parent module without changing the code in it. The glob
// import keeps the single namespace that the code had in one file, so that the move did not
// depend on writing a new import list for each file. It can be narrowed to explicit imports.
use super::*;

define_kcounter!(VM_VMO_DONT_NEED, "vm.vmo.dont_need", Sum);
define_kcounter!(VM_VMO_ALWAYS_NEED, "vm.vmo.always_need", Sum);

define_kcounter!(VM_RECLAIM_FAIL_DISCARDABLE, "vm.reclaim.fail.discardable", Sum);
define_kcounter!(
    VM_RECLAIM_FAIL_NO_RECLAMATION_STRATEGY,
    "vm.reclaim.fail.no_reclamation_strategy",
    Sum
);
define_kcounter!(VM_RECLAIM_FAIL_PAGE_INCORRECT, "vm.reclaim.fail.incorrect_page", Sum);
define_kcounter!(VM_RECLAIM_FAIL_PAGE_PINNED, "vm.reclaim.fail.page_pinned", Sum);

define_kcounter!(VM_RECLAIM_EVICT_RANGE, "vm.reclaim.evict.range", Sum);
define_kcounter!(VM_RECLAIM_EVICT_RANGE_PAGES, "vm.reclaim.evict.range.pages", Sum);
define_kcounter!(VM_RECLAIM_EVICT_FAIL_RANGE, "vm.reclaim.evict.fail_range", Sum);
define_kcounter!(
    VM_RECLAIM_EVICT_FAIL_PAGE_ALWAYS_NEED,
    "vm.reclaim.evict.fail.page_always_need",
    Sum
);
define_kcounter!(VM_RECLAIM_EVICT_FAIL_PAGE_DIRTY, "vm.reclaim.evict.fail.page_dirty", Sum);
define_kcounter!(
    VM_RECLAIM_EVICT_FAIL_PAGE_WRONG_QUEUE,
    "vm.reclaim.evict.fail.page_wrong_queue",
    Sum
);
define_kcounter!(
    VM_RECLAIM_EVICT_FAIL_PAGE_VMO_HIGH_PRIORITY,
    "vm.reclaim.evict.fail.page_vmo_high_priority",
    Sum
);
define_kcounter!(VM_RECLAIM_EVICT_FAIL_PAGE_ACCESSED, "vm.reclaim.evict.fail.page_accessed", Sum);

define_kcounter!(VM_RECLAIM_COMPRESS_SUCCESS, "vm.reclaim.compress.success", Sum);
define_kcounter!(VM_RECLAIM_COMPRESS_FAIL, "vm.reclaim.compress.fail", Sum);
define_kcounter!(VM_RECLAIM_COMPRESS_FAIL_ALLOC, "vm.reclaim.compress.fail.alloc", Sum);
define_kcounter!(VM_RECLAIM_COMPRESS_ZERO, "vm.reclaim.compress.zero", Sum);
define_kcounter!(VM_VMO_COMPRESS_MARKER, "vm.vmo.compress.marker", Sum);
define_kcounter!(VM_VMO_COMPRESS_ZERO_SLOT, "vm.vmo.compress.zero_slot", Sum);
define_kcounter!(VM_RECLAIM_COMPRESS_RACE, "vm.reclaim.compress.race", Sum);
define_kcounter!(
    VM_RECLAIM_COMPRESS_FAIL_PAGE_ACCESSED,
    "vm.reclaim.compress.fail.page_accessed",
    Sum
);
define_kcounter!(VM_RECLAIM_COMPRESS_FAIL_UNCACHED, "vm.reclaim.compress.fail.uncached", Sum);
define_kcounter!(
    VM_RECLAIM_COMPRESS_FAIL_VMO_HIGH_PRIORITY,
    "vm.reclaim.compress.fail.vmo_high_priority",
    Sum
);

define_kcounter!(VM_RECLAIM_UNLOAN_PAGE, "vm.reclaim_unloan_page", Sum);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VmCowReclaimFailure {
    EvictAccessed,
    CompressAccessed,
    CompressFailed,
    CompressAllocFailed,
    IncorrectPage,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VmCowReclaimType {
    Evict,
    Discard,
    Compress,
}

/// Result of attempting to reclaim a single page. See [`VmCowPages::reclaim_page`] for more
/// details.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VmCowReclaimSuccess {
    pub type_: VmCowReclaimType,
    pub num_pages: u64,
    pub num_loaned_pages: u64,
}

/// See [`DiscardableVmoTracker::debug_discardable_page_counts`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct DiscardablePageCounts {
    pub locked: u64,
    pub unlocked: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EvictionAction {
    FollowHint,
    IgnoreHint,
}

impl VmCowPages {
    /// # Safety
    ///
    /// The caller must ensure that `page` points to a valid `VmPage` in the `OBJECT` state (owned
    /// by a VMO and assigned to `PageQueues`).
    #[inline]
    unsafe fn is_page_reclaimable(page: VmPagePtr) -> bool {
        // SAFETY: The caller guarantees `page` is a valid `VmPage` in the `OBJECT` state owned by
        // a VMO and assigned to `PageQueues`.
        unsafe { PageQueues::is_page_reclaimable(page) }
    }

    /// Marks `page` as accessed in the page queues and increments `counter`.
    ///
    /// Kept out of line on cold reclamation-failure paths so hot eviction and compression loops do
    /// not inline `PageQueues::mark_accessed` or compute counter addresses in their prologues.
    ///
    /// # Safety
    ///
    /// `page` must be a valid `OBJECT`-state page owned by a VMO in the page queues, with the
    /// owning `VmCowPages` lock held.
    #[cold]
    #[inline(never)]
    unsafe fn mark_accessed_and_count(page: VmPagePtr, counter: Counter) {
        // SAFETY: Per `# Safety`, `page` is a valid `OBJECT`-state page in the page queues under
        // its owning VMO's lock.
        unsafe { pmm_page_queues().mark_accessed(page) };
        counter.add(1);
    }

    /// Returns whether any ancestor node above `self` holds content at `offset`.
    ///
    /// Kept out of line so that the ancestor walk, which only a page that compressed to zero
    /// needs, is not inlined into [`Self::reclaim_page_for_compression`].
    ///
    /// # Safety
    ///
    /// * `token` must witness ownership of `self`'s own `VmCowPages` lock.
    /// * This may acquire the lock of each ancestor of `self` in turn, so the acquisition
    ///   preconditions of [`LockedPtr::acquire_raw`] must hold for every ancestor of `self`
    ///   (blockable thread context, no spinlocks held, no active `ChainLockTransaction`, caller
    ///   does not hold any ancestor lock, and under lockdep every held `VmCowPages` lock has lock
    ///   order below each ancestor).
    #[cold]
    #[inline(never)]
    unsafe fn parent_has_content_locked(
        &self,
        token: &LockToken<'_, VmCowPagesLockClass>,
        offset: u64,
    ) -> bool {
        // SAFETY: `content.current()` is read once and dropped immediately without mutating any
        // ancestor's page list, and per `# Safety` the ancestor lock-acquisition preconditions
        // hold.
        let content_init = unsafe { self.find_initial_page_content_locked(token, offset) };
        ksync::lock!(let content = content_init);
        content.current().is_some()
    }

    /// Helper for reclamation functions to perform common checks for whether or not reclamation
    /// should proceed. It looks up the slot at `offset` and compares it against the requested
    /// `page` to check if the page is still up to date and owned by this VMO. If reclamation may
    /// proceed it returns the page as read from the slot and the raw slot pointer, which callers
    /// use from then on instead of the `page` they passed in (`page` is only compared by address
    /// and is never dereferenced).
    ///
    /// # Safety
    ///
    /// * `token` must witness ownership of `self`'s own `VmCowPages` lock (not another
    ///   `VmCowPages`'s).
    ///
    /// # Safety-usable invariant
    ///
    /// On `Ok((p, slot_ptr))`:
    /// * `p` was read from the page slot at `offset` in `self.page_list` and has the same address
    ///   as `page`. Read under `self`'s lock, `p` is a valid `OBJECT`-state `VmPage` owned by
    ///   `self` at `offset`, present in the page queues, with a pin count of zero.
    /// * `slot_ptr` is the `NonNull<VmPageOrMarker>` returned by `VmPageList::lookup_ptr(offset)`
    ///   (see its `# Safety-usable invariant`): it points to the live page slot at `offset` in
    ///   `self.page_list`, remains valid while `self`'s lock stays held and the slot's node is not
    ///   erased, and no reference into `self.page_list` is live across the return.
    ///
    /// Whether it returns `Ok` or `Err`, this does not modify the page list of `self` and does not
    /// release the lock of `self`. On `Ok` it has modified nothing. On `Err` its only effects are
    /// on counters and, for a pinned page, `PageQueues::mark_accessed` on that page.
    #[inline]
    unsafe fn cannot_reclaim_page_locked(
        &self,
        token: &mut LockToken<'_, VmCowPagesLockClass>,
        page: VmPagePtr,
        offset: u64,
    ) -> Result<(VmPagePtr, NonNull<VmPageOrMarker>), VmCowReclaimFailure> {
        let slot_ptr = self.page_list_locked_mut(token).lookup_ptr(offset);
        // Check this page is still a part of this VMO. After this any failures should mark the
        // page as accessed to prevent the page from remaining a reclamation candidate.
        let slot_page = slot_ptr
            // SAFETY: Per the safety-usable invariant of `lookup_ptr`, if `Some`, `slot` points to
            // the live slot at `offset` in `self.page_list`. `self`'s lock is held and no `&mut`
            // reference to the slot or to its node is live.
            .map(|slot| unsafe { slot.as_ref() })
            .filter(|p| p.is_page())
            .map(|p| p.page());
        // `VmPagePtr` is compared by address only, so from here on `page` is the pointer that was
        // read from the slot and not the one the caller passed in.
        let Some((page, slot_ptr)) = slot_page.filter(|&p| p == page).zip(slot_ptr) else {
            core::hint::cold_path();
            VM_RECLAIM_FAIL_PAGE_INCORRECT.add(1);
            return Err(VmCowReclaimFailure::IncorrectPage);
        };
        // Pinned pages could be in use by DMA so we cannot safely reclaim them.
        // SAFETY: `page` was read from a page slot of `self`, so it is a valid `OBJECT`-state
        // `VmPage` owned by `self` in the page queues, and `self`'s lock is held.
        if unsafe { page.get_pin_count() } != 0 {
            core::hint::cold_path();
            // Loaned pages should never end up pinned.
            // SAFETY: `page` is owned by `self` under `self`'s lock.
            debug_assert!(!unsafe { page.is_loaned() });
            // SAFETY: `page` is a valid `OBJECT`-state page owned by `self` in the page queues.
            unsafe { Self::mark_accessed_and_count(page, VM_RECLAIM_FAIL_PAGE_PINNED) };
            return Err(VmCowReclaimFailure::Other);
        }
        Ok((page, slot_ptr))
    }

    /// In the given range, evict any pages that are in `page_queue`. This function should be used
    /// when we want to evict for the purpose of freeing memory, and details on the specific page
    /// don't matter.
    ///
    /// # Safety
    ///
    /// * `self.can_evict()` must hold: `self` is then the root that a user pager backs directly,
    ///   so it is not a hidden node and its pages have no other owners.
    /// * `offset` and `length` must be page aligned and `length` must not be zero: the range is
    ///   unmapped and traversed for removal, which requires page aligned bounds and a range that
    ///   is not empty.
    /// * No `VmCowPages` lock, root `PageSource::paged_vmo_lock()`, spinlock, current-thread lock,
    ///   or active `ChainLockTransaction` may be held (blockable thread context; `DeferredOps`
    ///   acquires `paged_vmo_lock` and the locks of `self` and its children, and `self`'s lock is
    ///   acquired here).
    #[inline(never)]
    unsafe fn reclaim_range_for_eviction(
        &self,
        offset: u64,
        length: u64,
        eviction_action: EvictionAction,
    ) -> Result<VmCowReclaimSuccess, VmCowReclaimFailure> {
        self.assert_canary();

        debug_assert!(self.can_evict());

        // `reclaim_page` does not rule out an offset at the very top of the address range (which
        // no page list can hold), for which the end overflows.
        let Some(end) = offset.checked_add(length) else {
            core::hint::cold_path();
            return Err(VmCowReclaimFailure::Other);
        };

        stack_pin_init!(let deferred = DeferredOps::new(self));
        #[rustfmt::skip]
        ksync::lock!(let mut guard = self
            .lock_ref()
            .lock_policy_with::<CriticalMutexOrderedPolicy>(self.lock_order() as usize));
        let token = guard.as_mut().token_mut();

        // Remove any mappings to the range and harvest accessed bits to get up-to-date page queue
        // info.
        // SAFETY: `token` is from `guard`, which holds `self`'s own lock. Per `# Safety`, `offset`
        // and `length` are page aligned and `length` is not zero, and `offset + length` does not
        // overflow (`checked_add` above). By the pinning invariants on `VmCowPages`, any page
        // mapped in the kernel address space without
        // `vm_address_region::flag::DEBUG_DYNAMIC_KERNEL_MAPPING` is pinned (`pin_count != 0`)
        // through the node it is mapped from and remains in that node's page list while pinned, so
        // no unpinned subrange of `self` or any descendant contains such
        // a page; thus every unpinned subrange satisfies
        // `VmObjectPaged::range_change_update_locked`'s safety preconditions. `deferred` was
        // constructed for `self`.
        unsafe {
            self.range_change_update_locked(
                token,
                VmCowRange::new(offset, length),
                RangeChangeOp::UnmapAndHarvest,
                Some(deferred.as_mut()),
            );
        }

        let is_high_priority = self.high_priority_count_locked(token) != 0;

        #[derive(Default)]
        struct EvictCounts {
            failed_queue: u32,
            evicted_pages: u32,
            evicted_loaned: u32,
            failed_pages: u32,
        }
        let mut counts = EvictCounts::default();

        let mut page_remover = BatchPQRemove::new(deferred.as_mut().freed_list(self));

        let counts_ref = &mut counts;
        let page_remover_ref = &mut page_remover;
        let _ = self.page_list_locked_mut(token).remove_pages(
            offset,
            end,
            #[inline(always)]
            move |p, _offset| {
                if !p.is_page() {
                    return Status::NEXT;
                }
                let page = p.page();
                // SAFETY: `page` is in `self.page_list` under `self`'s lock, so it is a valid
                // `OBJECT`-state page owned by `self` in the page queues.
                debug_assert!(unsafe { Self::is_page_dirty_tracked(page) });

                // High priority VMOs cannot have loaned pages.
                // SAFETY: `page` is owned by `self` under `self`'s lock.
                debug_assert!(!unsafe { page.is_loaned() } || !is_high_priority);

                let can_reclaim = 'check: {
                    // Not allowed to reclaim range if high priority.
                    if is_high_priority {
                        core::hint::cold_path();
                        // SAFETY: `page` is in `self.page_list` under `self`'s lock.
                        unsafe {
                            Self::mark_accessed_and_count(
                                page,
                                VM_RECLAIM_EVICT_FAIL_PAGE_VMO_HIGH_PRIORITY,
                            );
                        }
                        break 'check false;
                    }

                    // We cannot evict the page unless it is clean. If the page is dirty, it will
                    // already have been moved to the dirty page queue.
                    // SAFETY: `page` is in `self.page_list` under `self`'s lock.
                    if !unsafe { Self::is_page_clean(page) } {
                        core::hint::cold_path();
                        // SAFETY: `page` is in `self.page_list` under `self`'s lock.
                        debug_assert!(unsafe {
                            pmm_page_queues().debug_page_is_pager_backed_dirty(page)
                        });
                        // SAFETY: `page` is owned by `self` under `self`'s lock.
                        debug_assert!(!unsafe { page.is_loaned() });
                        VM_RECLAIM_EVICT_FAIL_PAGE_DIRTY.add(1);
                        break 'check false;
                    }

                    // Do not evict if the `always_need` hint is set, unless we are told to ignore
                    // the eviction hint.
                    // SAFETY: `page` is in `self.page_list` under `self`'s lock.
                    if unsafe { page.is_always_need() }
                        && eviction_action == EvictionAction::FollowHint
                    {
                        core::hint::cold_path();
                        // SAFETY: `page` is owned by `self` under `self`'s lock.
                        debug_assert!(!unsafe { page.is_loaned() });
                        // We still need to move the page from the tail of the LRU page queue(s) so
                        // that the eviction loop can make progress. Since this page is always
                        // needed, move it out of the way and into the MRU queue. Do this here
                        // while we hold the lock, instead of at the callsite.
                        // SAFETY: `page` is in `self.page_list` under `self`'s lock.
                        unsafe {
                            Self::mark_accessed_and_count(
                                page,
                                VM_RECLAIM_EVICT_FAIL_PAGE_ALWAYS_NEED,
                            );
                        }
                        break 'check false;
                    }

                    // Pages must be reclaimable.
                    // SAFETY: `page` is in `self.page_list` under `self`'s lock.
                    if !unsafe { Self::is_page_reclaimable(page) } {
                        core::hint::cold_path();
                        counts_ref.failed_queue += 1;
                        VM_RECLAIM_EVICT_FAIL_PAGE_WRONG_QUEUE.add(1);
                        break 'check false;
                    }

                    // Pinned pages could be in use by DMA so we cannot safely reclaim them.
                    // SAFETY: `page` is in `self.page_list` under `self`'s lock.
                    if unsafe { page.get_pin_count() } != 0 {
                        core::hint::cold_path();
                        // Loaned pages should never end up pinned.
                        // SAFETY: `page` is owned by `self` under `self`'s lock.
                        debug_assert!(!unsafe { page.is_loaned() });
                        // SAFETY: `page` is in `self.page_list` under `self`'s lock.
                        unsafe {
                            Self::mark_accessed_and_count(page, VM_RECLAIM_FAIL_PAGE_PINNED);
                        }
                        break 'check false;
                    }

                    true
                };

                if !can_reclaim {
                    core::hint::cold_path();
                    counts_ref.failed_pages += 1;
                    return Status::NEXT;
                }

                // SAFETY: `page` is owned by `self` under `self`'s lock.
                if unsafe { page.is_loaned() } {
                    counts_ref.evicted_loaned += 1;
                } else {
                    counts_ref.evicted_pages += 1;
                }
                // SAFETY: `p` is a slot in `self.page_list` holding an unpinned `OBJECT`-state
                // page in the page queues with no remaining shared owners (`self.can_evict()` per
                // `# Safety`) and `self.lock()` held until `page_remover.flush()`. `page_remover`
                // uses the freed list of `deferred`, which is freed against `self`.
                unsafe { page_remover_ref.push_content(p) };
                Status::NEXT
            },
        );

        page_remover.flush();

        let total_evicted = counts.evicted_pages + counts.evicted_loaned;
        if total_evicted == 0 {
            core::hint::cold_path();
            VM_RECLAIM_EVICT_FAIL_RANGE.add(1);

            // If all of the failures were from "wrong queue", consider the range accessed.
            if counts.failed_pages == counts.failed_queue {
                VM_RECLAIM_EVICT_FAIL_PAGE_ACCESSED.add(i64::from(counts.failed_pages));
                return Err(VmCowReclaimFailure::EvictAccessed);
            }

            return Err(VmCowReclaimFailure::Other);
        }

        vm_ktrace_instant!(
            1,
            "evict_range",
            // SAFETY: `token` is from `guard` holding `self.lock()`, and we only read `user_id()`
            // without calling `RefPtr::from_ref` or `RefPtr::add_ref`.
            "vmo_id" => unsafe {
                self.get_paged_backlink_locked(token)
            }
            .map_or(0, |p| p.vmo().user_id()),
            "offset" => offset,
            "length" => length,
            "num_pages" => counts.evicted_pages,
            "num_loaned_pages" => counts.evicted_loaned,
            // SAFETY: `token` is from `guard` holding `self.lock()`.
            "vmo_name" => unsafe { vmo_name_locked(self, token) },
        );

        self.continuous_attribution_tracker_locked_mut(token).decrement(total_evicted);
        VM_RECLAIM_EVICT_RANGE.add(1);
        VM_RECLAIM_EVICT_RANGE_PAGES.add(i64::from(total_evicted));
        let count = self.reclamation_event_count_locked(token);
        self.set_reclamation_event_count_locked(token, count.wrapping_add(1));
        self.continuous_attribution_validation_assert(token);
        Ok(VmCowReclaimSuccess {
            type_: VmCowReclaimType::Evict,
            num_pages: u64::from(counts.evicted_pages),
            num_loaned_pages: u64::from(counts.evicted_loaned),
        })
    }

    /// Evict a specific loaned page for the use case of reclaiming loaned pages by the physical
    /// page provider. Unlike [`Self::reclaim_page`] this function can assume it just needs to
    /// evict, and has no requirements on updating any reclamation lists.
    ///
    /// `page` is only compared with the page found at `offset` and is never dereferenced, and
    /// `offset` may be any value.
    ///
    /// # Safety
    ///
    /// * `self.can_evict()` must hold: `self` is then the root that a user pager backs directly,
    ///   so it is not a hidden node and its pages have no other owners.
    /// * No `VmCowPages` lock, root `PageSource::paged_vmo_lock()`, spinlock, current-thread lock,
    ///   or active `ChainLockTransaction` may be held (blockable thread context; `DeferredOps`
    ///   acquires `paged_vmo_lock` and the locks of `self` and its children, and `self`'s lock is
    ///   acquired here).
    pub unsafe fn evict_loaned_page(&self, page: VmPagePtr, offset: u64) -> Result<(), Status> {
        self.assert_canary();
        // Without a page source to bring the page back in we cannot even think about eviction.
        debug_assert!(self.can_evict());
        // The page is unmapped using a range that starts at `offset`, which has to be page
        // aligned, and callers are not required to pass an aligned offset.
        if !offset.is_multiple_of(::page::SIZE as u64) {
            core::hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }

        // `deferred` is declared before `guard`, so on every exit below `guard` releases `self`'s
        // lock before `deferred` is dropped.
        stack_pin_init!(let deferred = DeferredOps::new(self));
        #[rustfmt::skip]
        ksync::lock!(let mut guard = self
            .lock_ref()
            .lock_policy_with::<CriticalMutexOrderedPolicy>(self.lock_order() as usize));
        let token = guard.as_mut().token_mut();

        // SAFETY: `token` is from `guard`, which holds `self`'s own lock.
        let Ok((page, _)) = (unsafe { self.cannot_reclaim_page_locked(token, page, offset) })
        else {
            return Err(Status::NOT_SUPPORTED);
        };
        // `page` is now the pointer read from the slot. Per the safety-usable invariant of
        // `cannot_reclaim_page_locked` it is a valid `OBJECT`-state page owned by `self` in the
        // page queues with a pin count of zero, and it stays so until the slot is changed below,
        // as `self`'s lock is held throughout.

        // SAFETY: `page` is owned by `self` under `self`'s lock (see above).
        if !unsafe { page.is_loaned() } {
            core::hint::cold_path();
            return Err(Status::NOT_SUPPORTED);
        }

        // Loaned pages should never be dirty.
        // SAFETY: `page` is owned by `self` in the `OBJECT` state under `token`.
        debug_assert!(!unsafe { Self::is_page_dirty(page) });

        // High priority VMOs cannot have loaned pages.
        debug_assert_eq!(self.high_priority_count_locked(token), 0);

        // SAFETY: `page` is owned by `self` in the `OBJECT` state under `token`.
        debug_assert!(unsafe { Self::is_page_dirty_tracked(page) });

        // Remove any mappings to this page before we remove it.
        // SAFETY: `token` is from `guard`, which holds `self`'s own lock, and `offset` is page
        // aligned (checked above). `page`, the only page in the range, has `pin_count == 0` (see
        // above), so it is not pinned for a non-dynamic kernel mapping. `deferred` was
        // constructed for `self`.
        unsafe {
            self.range_change_update_locked(
                token,
                VmCowRange::new(offset, ::page::SIZE as u64),
                RangeChangeOp::Unmap,
                Some(deferred.as_mut()),
            );
        }

        vm_ktrace_instant!(
            1,
            "evict_loaned_page",
            // SAFETY: `token` is from `guard`, which holds `self`'s own lock, and we only read
            // `user_id()` without calling `RefPtr::from_ref` or `RefPtr::add_ref`.
            "vmo_id" => unsafe {
                self.get_paged_backlink_locked(token)
            }
            .map_or(0, |p| p.vmo().user_id()),
            "offset" => offset,
            // SAFETY: `token` is from `guard`, which holds `self`'s own lock.
            "vmo_name" => unsafe { vmo_name_locked(self, token) },
        );

        // Use `remove_content` over just writing to the slot so that the page list has the
        // opportunity to release any now empty intermediate nodes.
        let p = self.page_list_locked_mut(token).remove_content(offset).release_page();
        self.continuous_attribution_tracker_locked_mut(token).decrement(1);
        debug_assert_eq!(p, page);
        // SAFETY: `token` is from `guard`, which holds `self`'s own lock. `page` is a valid
        // `OBJECT`-state page just removed from `self.page_list` and still in the page queues, it
        // is loaned (checked above, and that does not change while `self` owns it under its
        // lock), and `deferred` was constructed for `self`.
        unsafe { self.remove_loaned_page_locked(token, page, deferred.as_mut()) };

        self.continuous_attribution_validation_assert(token);
        VM_RECLAIM_UNLOAN_PAGE.add(1);
        Ok(())
    }

    /// Test-only entry point for `reclaim_page_for_compression` using a locally owned
    /// [`VmCompressor`].
    ///
    /// # Safety
    ///
    /// * `offset` must be page aligned: the page is unmapped using a range starting at `offset`.
    /// * `self.page_source().is_none()` and `self.discardable_tracker().is_none()` must hold (so
    ///   `self` is an anonymous, non-discardable VMO and `self.can_decommit_zero_pages()` holds).
    /// * The caller must exclusively own `compressor` in the `Ready` state (armed via
    ///   [`VmCompressor::arm`]), and `compressor` must belong to the global
    ///   `pmm::node().get_page_compression()` instance (or, in `#[cfg(ktest)]` callers, to a local
    ///   [`VmCompression`] only when no other thread can access, inspect, mutate, or destroy
    ///   `self` while `self`'s lock is dropped during the call and `compressor` never produces
    ///   [`CompressResult::CompressedRef`]).
    /// * No `VmCowPages` lock, root `PageSource::paged_vmo_lock()`, spinlock, current-thread lock,
    ///   or active `ChainLockTransaction` may be held (non-interrupt, blockable thread context;
    ///   `compressor.compress()` may block, and `DeferredOps` and ancestor locks may be acquired).
    ///
    /// # Safety-usable invariant
    ///
    /// On `Err(e)` with `e != VmCowReclaimFailure::IncorrectPage`, `page` was not freed and
    /// remains a live `OBJECT`-state page owned by `self` in `pmm_page_queues()` when `self`'s
    /// lock is released. On every return path, `compressor` is left idle (`Ready` or `Finalized`).
    #[cfg(ktest)]
    pub unsafe fn debug_reclaim_page_for_compression(
        &self,
        page: VmPagePtr,
        offset: u64,
        compressor: &VmCompressor,
    ) -> Result<VmCowReclaimSuccess, VmCowReclaimFailure> {
        self.assert_canary();
        // SAFETY: Caller upholds all preconditions of `reclaim_page_for_compression` (mirrored
        // verbatim above).
        unsafe { self.reclaim_page_for_compression(page, offset, compressor) }
    }

    /// Internal helper for performing reclamation via compression on an anonymous VMO.
    ///
    /// # Safety
    ///
    /// * `offset` must be page aligned: the page is unmapped using a range starting at `offset`.
    /// * `self.page_source().is_none()` and `self.discardable_tracker().is_none()` must hold (so
    ///   `self` is an anonymous, non-discardable VMO and `self.can_decommit_zero_pages()` holds).
    /// * The caller must exclusively own `compressor` in the `Ready` state (armed via
    ///   [`VmCompressor::arm`]), and `compressor` must belong to the global
    ///   `pmm::node().get_page_compression()` instance (unless, in `#[cfg(ktest)]` callers, no
    ///   other thread can access, inspect, mutate, or destroy `self` while `self`'s lock is
    ///   dropped during the call and `compressor` never produces
    ///   [`CompressResult::CompressedRef`]).
    /// * No `VmCowPages` lock, root `PageSource::paged_vmo_lock()`, spinlock, current-thread lock,
    ///   or active `ChainLockTransaction` may be held (non-interrupt, blockable thread context;
    ///   `compressor.compress()` may block, and `DeferredOps` and ancestor locks may be acquired).
    ///
    /// # Safety-usable invariant
    ///
    /// On `Err(e)` with `e != VmCowReclaimFailure::IncorrectPage`, `page` was not freed and
    /// remains a live `OBJECT`-state page owned by `self` in `pmm_page_queues()` when `self`'s
    /// lock is released. On every return path, `compressor` is left idle (`Ready` or `Finalized`).
    #[inline(never)]
    unsafe fn reclaim_page_for_compression(
        &self,
        page: VmPagePtr,
        offset: u64,
        compressor: &VmCompressor,
    ) -> Result<VmCowReclaimSuccess, VmCowReclaimFailure> {
        debug_assert!(self.page_source().is_none());
        debug_assert!(self.discardable_tracker().is_none());
        debug_assert!(self.can_decommit_zero_pages());

        let delay_reuse;
        // From here on `page` is the pointer read from the slot under the lock; the one passed in
        // is only compared with it.
        let page = {
            // Declare `deferred` before `guard` inside this block so `guard` drops `self.lock()`
            // first, and `deferred` then flushes any remaining child unmaps before
            // `compressor.compress()` runs.
            stack_pin_init!(let deferred = DeferredOps::new(self));
            #[rustfmt::skip]
            ksync::lock!(let mut guard = self
                .lock_ref()
                .lock_policy_with::<CriticalMutexOrderedPolicy>(self.lock_order() as usize));
            let token = guard.as_mut().token_mut();

            // Use a sub-scope as the slot pointer becomes invalid when we drop the lock below.
            let page = {
                // `cannot_reclaim_page_locked` uses `lookup_ptr` so `slot_ptr` stays valid across
                // `range_change_update_locked` (which may scan `self.page_list` if any other page
                // in `self` is pinned).
                // SAFETY: `token` is from `guard`, which holds `self`'s own lock.
                let (page, mut slot_ptr) =
                    unsafe { self.cannot_reclaim_page_locked(token, page, offset) }?;
                // Since `cannot_reclaim_page_locked()` succeeded, we know that this page is owned
                // by us at the provided offset. So it is safe to call `mark_accessed()` on the
                // page if reclamation fails, provided we don't drop the lock.

                // Not allowed to reclaim if uncached.
                // SAFETY: `token` is from `guard` holding `self.lock()`, and we only read the
                // mapping cache policy without calling `RefPtr::from_ref` or `RefPtr::add_ref`.
                if let Some(paged) = unsafe { self.get_paged_backlink_locked(token) }
                    // SAFETY: `paged` is `self`'s paged backlink so it shares `self`'s object
                    // lock, which `token` witnesses.
                    && unsafe { paged.vmo().get_mapping_cache_policy_locked(token) }
                        != CachePolicy::Cached
                {
                    core::hint::cold_path();
                    // To avoid this page remaining in the reclamation list we simulate an access.
                    // SAFETY: `page` is owned by `self` in the page queues under `token`.
                    unsafe {
                        Self::mark_accessed_and_count(page, VM_RECLAIM_COMPRESS_FAIL_UNCACHED);
                    }
                    return Err(VmCowReclaimFailure::Other);
                }

                // Not allowed to reclaim if high priority.
                if self.high_priority_count_locked(token) != 0 {
                    core::hint::cold_path();
                    // SAFETY: `page` is owned by `self` in the page queues under `token`.
                    unsafe {
                        Self::mark_accessed_and_count(
                            page,
                            VM_RECLAIM_COMPRESS_FAIL_VMO_HIGH_PRIORITY,
                        );
                    }
                    return Err(VmCowReclaimFailure::Other);
                }
                // SAFETY: `page` is owned by `self` under `token`.
                debug_assert!(!unsafe { page.is_loaned() });

                // Perform the unmap of the page on our mappings while we hold the lock. This
                // removes all possible writable mappings, although our children could still have
                // read-only mappings. These read-only mappings will be dealt with later, for now
                // the page will at least be immutable.
                // SAFETY: `page` is a valid `OBJECT`-state page owned by `self` under `token`.
                let page_ref = unsafe { page.as_ref() };
                // SAFETY: `page_ref` is in the `OBJECT` state under `token`.
                let old_queue = unsafe { page_ref.get_page_queue_ref() }.load(Ordering::Relaxed);
                // SAFETY: `token` is from `guard`, which holds `self`'s own lock, and `offset` is
                // page aligned per `# Safety`. Per the safety-usable invariant of
                // `cannot_reclaim_page_locked`, `page`, the only page in the range, has
                // `pin_count == 0`, so it is not pinned for a non-dynamic kernel mapping.
                // `deferred` was constructed for `self`.
                unsafe {
                    self.range_change_update_locked(
                        token,
                        VmCowRange::new(offset, ::page::SIZE as u64),
                        RangeChangeOp::UnmapAndHarvest,
                        Some(deferred.as_mut()),
                    );
                }
                // SAFETY: `page` is a valid `OBJECT`-state page owned by `self` under `token`.
                let page_ref = unsafe { page.as_ref() };
                // SAFETY: `page_ref` is in the `OBJECT` state under `token`.
                let new_queue = unsafe { page_ref.get_page_queue_ref() }.load(Ordering::Relaxed);
                // If queue has changed, the accessed bit will have been set by the unmap.
                // Page has been accessed, don't compress.
                // TODO(https://fxbug.dev/412464435): don't unmap & return accessed status to avoid
                // checking page queues.
                if old_queue != new_queue {
                    core::hint::cold_path();
                    VM_RECLAIM_COMPRESS_FAIL_PAGE_ACCESSED.add(1);
                    return Err(VmCowReclaimFailure::CompressAccessed);
                }

                // Start compression of the page by swapping the page list to contain the temporary
                // reference. Ensure the compression system is aware of the page's current
                // `share_count` so it can track any changes we make to that value while
                // compression is running.
                // SAFETY: `page` is owned by `self` in the `OBJECT` state under `token`.
                let share_count = unsafe { page.get_share_count() };
                // SAFETY: Per `# Safety`, the caller owns `compressor` in the `Ready` state;
                // `self.lock()` is held; and `page` is unpinned with all writable mappings removed
                // and is immediately replaced by `temp_ref`, so its contents remain unmodified
                // until `finalize`.
                let temp_ref = unsafe {
                    compressor.start(PageAndMetadata { page: Some(page), metadata: share_count })
                };
                // SAFETY: `slot_ptr` points to the live page slot at `offset` in `self.page_list`
                // under `token` with no other reference live.
                let compress_page = unsafe { slot_ptr.as_mut() }.swap_page_for_reference(temp_ref);
                debug_assert_eq!(compress_page, page);
                page
            };
            // SAFETY: `page` was just removed from `self.page_list` and is still in the page
            // queues under `token`.
            unsafe { pmm_page_queues().remove(page) };
            delay_reuse = self.ever_pinned_locked(token);

            // We now stack own the page (and guarantee to the compressor that it will not be
            // modified) and the VMO owns the temporary reference. We can safely drop the VMO lock
            // and perform the remaining range updates and the compression step.
            page
        };
        // SAFETY: `compressor.start` succeeded above, `page` remains live and unmodified while
        // stack-owned here, and per `# Safety` no chain-lock transaction or thread lock is held.
        unsafe { compressor.compress() };

        let (outcome, free_ref): (Result<u64, VmCowReclaimFailure>, Option<_>) = {
            #[rustfmt::skip]
            ksync::lock!(let mut guard = self
                .lock_ref()
                .lock_policy_with::<CriticalMutexOrderedPolicy>(self.lock_order() as usize));
            let token = guard.as_mut().token_mut();

            // Retrieve the result of compression now that we hold the VMO lock again.
            // SAFETY: `compressor.compress()` completed above and `self.lock()` is held.
            let compression_result = unsafe { compressor.take_compression_result() };

            // We hold the VMO lock again and need to reclaim the temporary reference. Either the
            // temporary reference is still installed, and since we hold the VMO lock we now own
            // both the temp reference and the page, or the temporary reference got replaced, in
            // which case it no longer exists and is not referring to `page` and so we own `page`.
            //
            // Determining what state we are in just requires re-looking up the slot and seeing if
            // the temporary reference we installed is still there.
            if let Some(mut slot) = self.page_list_locked_mut(token).lookup_mut(offset)
                && slot.is_reference()
                && compressor.is_temp_reference(slot.reference())
            {
                // Slot still holds the original reference; need to replace it with the result of
                // compression.
                let (old_ref, outcome) = match compression_result {
                    CompressResult::CompressedRef(r) => {
                        // Compression succeeded, put the new reference in.
                        // When compression succeeded, `compressor` internally copied the page's
                        // metadata from the temp reference to the new reference so we don't need
                        // to manually copy it here.
                        let old_ref = slot.swap_reference_for_reference(r);
                        let count = self.reclamation_event_count_locked(token);
                        self.set_reclamation_event_count_locked(token, count.wrapping_add(1));
                        VM_RECLAIM_COMPRESS_SUCCESS.add(1);
                        (old_ref, Ok(1))
                    }
                    CompressResult::Fail(fail) => {
                        core::hint::cold_path();
                        // Compression failed, put the page back in the slot.
                        // `compressor` doesn't know how to update `page` with any changes we made
                        // to its metadata while compression was running, so we need to manually
                        // copy the metadata over to the page's `share_count` here.
                        debug_assert_eq!(Some(page), fail.src_page.page);
                        // SAFETY: `page` is an `OBJECT`-state page stack-owned by this function
                        // under `token`.
                        unsafe { page.set_share_count(fail.src_page.metadata) };
                        let old_ref = slot.swap_reference_for_page(page);
                        // TODO(https://fxbug.dev/42138396): Placing in a queue and then moving it
                        // is inefficient, but avoids needing to reason about whether reclamation
                        // could be manually attempted on pages that might otherwise not end up in
                        // the reclaimable queues.
                        // SAFETY: `token` witnesses ownership of `self`'s own lock, and `page` is
                        // an `OBJECT`-state page just installed back into `self.page_list` and not
                        // currently in any page queue.
                        unsafe { self.set_not_pinned_locked(token, page, offset) };
                        let failure = match fail.reason {
                            CompressFailReason::Incompressible => {
                                // TODO(https://fxbug.dev/525876000): Marking this page as failing
                                // reclamation will prevent it from ever being tried again. As
                                // compression might succeed if the contents change, we should
                                // consider moving the page out of this queue if it is modified.
                                // SAFETY: `page` was just inserted into the page queues under
                                // `token`.
                                unsafe { pmm_page_queues().compress_failed(page) };
                                VM_RECLAIM_COMPRESS_FAIL.add(1);
                                VmCowReclaimFailure::CompressFailed
                            }
                            CompressFailReason::AllocationFailed => {
                                // Leave the page in the queue `set_not_pinned_locked` chose (MRU
                                // when anonymous pages are reclaimable and the VMO remains
                                // eligible, or `HIGH_PRIORITY`/`ANONYMOUS` otherwise) so a
                                // transient allocation or storage failure does not permanently
                                // quarantine a potentially compressible page, while keeping it out
                                // of the isolate queue (removed before compression above).
                                VM_RECLAIM_COMPRESS_FAIL_ALLOC.add(1);
                                VmCowReclaimFailure::CompressAllocFailed
                            }
                        };
                        // Defensively clean and invalidate if the VMO transitioned to a non-cached
                        // policy while the lock was dropped
                        // (`finish_cache_policy_transition_locked` should have already resolved the
                        // temporary reference under the VMO lock).
                        // SAFETY: `token` is from `guard` holding `self.lock()`, and we only read
                        // the mapping cache policy without calling `RefPtr::from_ref` or
                        // `RefPtr::add_ref`.
                        if let Some(paged) = unsafe { self.get_paged_backlink_locked(token) }
                            // SAFETY: `paged` is `self`'s paged backlink so it shares `self`'s
                            // object lock, which `token` witnesses.
                            && unsafe { paged.vmo().get_mapping_cache_policy_locked(token) }
                                != CachePolicy::Cached
                        {
                            core::hint::cold_path();
                            debug_assert!(
                                false,
                                "temp ref should have been resolved on cache policy transition"
                            );
                            // SAFETY: Two operations. `page.paddr()`: `page` was just put back in
                            // `self`'s page list while `token` proves `self`'s lock is held, so it
                            // is a live `OBJECT`-state page safe to inspect.
                            // `arch_clean_invalidate_cache_range`: `vaddr` is the physmap address
                            // of `page`, so `[vaddr, vaddr + page::SIZE)` is a valid mapped range
                            // that does not wrap.
                            unsafe {
                                let vaddr = paddr_to_physmap(page.paddr());
                                arch_clean_invalidate_cache_range(vaddr.0, ::page::SIZE);
                            }
                        }
                        // Page stays owned by the VMO.
                        (old_ref, Err(failure))
                    }
                    CompressResult::Zero => {
                        // Check if we can clear the slot, or if we need to insert a marker. Unlike
                        // the full zero pages this simply needs to check if there's any visible
                        // content above us, and then if there isn't if the root is immutable or
                        // not (i.e. if it has a page source). `slot` is not used in this arm, so
                        // its borrow of `token` has ended before querying ancestors or modifying
                        // `self.page_list`.
                        let is_empty = self.node_has_parent_content_markers()
                            || (!self.root_has_page_source()
                                && !{
                                    // SAFETY: `token` is from `guard`, which holds `self`'s own
                                    // lock. For the ancestor locks: per `# Safety` this is a
                                    // blockable thread context that was entered with no
                                    // spinlock, `VmCowPages` lock or `ChainLockTransaction`
                                    // held, and the only lock taken since is `self`'s own,
                                    // which is not an ancestor's and whose lock order is below
                                    // that of every ancestor (a parent always has a higher lock
                                    // order than its children).
                                    unsafe { self.parent_has_content_locked(token, offset) }
                                });
                        let old_ref = if is_empty {
                            // An empty slot represents zero.
                            VM_VMO_COMPRESS_ZERO_SLOT.add(1);
                            self.page_list_locked_mut(token)
                                .remove_content(offset)
                                .release_reference()
                        } else {
                            // SAFETY: The temporary reference of `compressor` is still in
                            // `self.page_list` at `offset` (checked above and `self`'s lock was
                            // not dropped), so `self` is the VMO that owns it, and `token` is from
                            // `guard`, which holds `self`'s own lock.
                            let share_count = unsafe { compressor.temp_reference_metadata() };
                            let mut slot = self
                                .page_list_locked_mut(token)
                                .lookup_mut(offset)
                                .expect("slot found above");
                            VM_VMO_COMPRESS_MARKER.add(1);
                            slot.swap_content(VmPageOrMarker::marker_with_share_count(share_count))
                                .release_reference()
                        };
                        self.continuous_attribution_tracker_locked_mut(token).decrement(1);
                        let count = self.reclamation_event_count_locked(token);
                        self.set_reclamation_event_count_locked(token, count.wrapping_add(1));
                        VM_RECLAIM_COMPRESS_ZERO.add(1);
                        (old_ref, Ok(1))
                    }
                };
                // Temporary reference has been replaced, can return it to the compressor.
                // SAFETY: `old_ref` was removed from `self.page_list` above while `self.lock()`
                // is held.
                unsafe { compressor.return_temp_reference(old_ref) };
                (outcome, None)
            } else {
                core::hint::cold_path();
                VM_RECLAIM_COMPRESS_RACE.add(1);
                // The temporary reference is no longer there. We know nothing else about the state
                // of the VMO at this point and will just free any compression result after
                // dropping the lock and exit.
                let free_ref = match compression_result {
                    CompressResult::CompressedRef(r) => Some(r),
                    _ => None,
                };
                // In this case we are still going to free the page, but it doesn't count as a
                // reclamation as there is now something new in the slot we were trying to free.
                (Ok(0), free_ref)
            }
        };
        if let Some(r) = free_ref {
            // SAFETY: `r` is an unused non-temporary compressed reference just produced by
            // `compressor` and will not be used again.
            unsafe { compressor.free(r) };
        }
        // One way or another the temporary reference has been returned, and so we can finalize.
        // SAFETY: `compressor` is in the `Compressed` state and the temporary reference is no
        // longer in `self.page_list` (either returned above or already replaced while unlocked).
        unsafe { compressor.finalize() };

        let num_pages = outcome?;

        stack_pin_init!(let freed_list = ScopedPageFreedList::new());
        if delay_reuse {
            core::hint::cold_path();
            freed_list.as_mut().set_delay_reuse();
        }
        // SAFETY: Contract of `ScopedPageFreedList::list`: `page` is stack-owned by this function,
        // an `OBJECT`-state page that `self` removed from `self.page_list` and the page queues
        // above, and `freed_list` is freed against `self` below. It is not loaned: per `# Safety`
        // `self` has no page source, and loaned pages are restricted by `can_borrow` to direct
        // user-pager root VMOs.
        let list = unsafe { freed_list.as_mut().list() };
        // SAFETY: `page` was removed from the page queues above, so it is not in any list, and
        // `compressor.finalize()` has completed.
        unsafe { list.push_back_raw(page.as_non_null()) };
        // SAFETY: The only page in `freed_list` is `page`, which meets the list invariant as
        // explained above, and per `# Safety` `self` has no page source, so it is not contiguous.
        // Page reclamation runs in initialized, blockable, non-interrupt `ThreadState::Running`
        // context with no spinlocks, thread lock, local scheduler `queue_lock_`, or conflicting
        // current `Thread`/`SchedulerState` reference held.
        unsafe { freed_list.free_pages(self) };

        Ok(VmCowReclaimSuccess {
            type_: VmCowReclaimType::Compress,
            num_pages,
            num_loaned_pages: 0,
        })
    }

    /// Internal helper for discarding a VMO. Will discard if VMO is unlocked returning the count.
    ///
    /// # Safety
    ///
    /// * `token` must witness ownership of `self`'s own `VmCowPages` lock.
    /// * `deferred` must have been constructed for `self`.
    ///
    /// # Safety-usable invariant
    ///
    /// On `Err` no page has been removed: the page list of `self` and the page-queue membership
    /// of its pages are as they were (the checks that fail only read state, and
    /// `unmap_and_free_pages_locked` changes neither when it fails). `self`'s lock is not
    /// released.
    unsafe fn discard_pages_locked(
        &self,
        token: &mut LockToken<'_, VmCowPagesLockClass>,
        deferred: Pin<&mut DeferredOps<'_>>,
    ) -> Result<u64, Status> {
        // Not a discardable VMO.
        let Some(tracker) = self.discardable_tracker() else {
            return Err(Status::BAD_STATE);
        };

        // SAFETY: `tracker` is the discardable tracker of `self`, and per `# Safety` `token`
        // witnesses ownership of `self`'s own lock.
        if !unsafe { tracker.is_eligible_for_reclamation_locked(token) } {
            return Err(Status::BAD_STATE);
        }

        // Remove all pages.
        let size = self.size_locked(token);
        // SAFETY: Per `# Safety`, `token` witnesses ownership of `self`'s own lock and `deferred`
        // was constructed for `self`.
        let result = unsafe { self.unmap_and_free_pages_locked(token, 0, size, deferred) };

        if result.is_ok() {
            let count = self.reclamation_event_count_locked(token);
            self.set_reclamation_event_count_locked(token, count.wrapping_add(1));

            // Set state to discarded.
            // SAFETY: `tracker` is the discardable tracker of `self`, and per `# Safety` `token`
            // witnesses ownership of `self`'s own lock.
            unsafe { tracker.set_discarded_locked(token) };
        }
        result
    }

    /// Internal helper for performing reclamation against a discardable VMO. If any discarding
    /// happens a [`VmCowReclaimType::Discard`] success with the number of pages is returned. The
    /// passed in `page` must be the first page in the discardable VMO to trigger a discard,
    /// otherwise it will fail. Every failure is counted and reported as
    /// [`VmCowReclaimFailure::Other`].
    ///
    /// # Safety
    ///
    /// * `self.discardable_tracker().is_some()` must hold.
    /// * No `VmCowPages` lock, root `PageSource::paged_vmo_lock()`, spinlock, current-thread lock,
    ///   or active `ChainLockTransaction` may be held (blockable thread context; `DeferredOps`
    ///   acquires `paged_vmo_lock` and the locks of `self` and its children, and `self`'s lock is
    ///   acquired here).
    #[inline(never)]
    unsafe fn reclaim_discardable(
        &self,
        page: VmPagePtr,
        offset: u64,
    ) -> Result<VmCowReclaimSuccess, VmCowReclaimFailure> {
        debug_assert!(self.discardable_tracker().is_some());

        stack_pin_init!(let deferred = DeferredOps::new(self));
        #[rustfmt::skip]
        ksync::lock!(let mut guard = self
            .lock_ref()
            .lock_policy_with::<CriticalMutexOrderedPolicy>(self.lock_order() as usize));
        let token = guard.as_mut().token_mut();

        // SAFETY: `token` is from `guard`, which holds `self`'s own lock.
        let Ok((page, _)) = (unsafe { self.cannot_reclaim_page_locked(token, page, offset) })
        else {
            VM_RECLAIM_FAIL_DISCARDABLE.add(1);
            return Err(VmCowReclaimFailure::Other);
        };
        // `page` is now the pointer read from the slot. Since `cannot_reclaim_page_locked()`
        // succeeded, we know that this page is owned by us at the provided offset. So it is safe
        // to call `mark_accessed()` on the page if reclamation fails, provided we don't drop the
        // lock.

        // Check if this is the first page.
        let mut first = false;
        let first_ref = &mut first;
        let _ = self.page_list_locked(token).for_every_page(move |p, off| {
            if !p.is_page() {
                return Status::NEXT;
            }
            *first_ref = p.page() == page && off == offset;
            Status::STOP
        });
        let result = if first {
            // SAFETY: `token` is from `guard`, which holds `self`'s own lock, and `deferred` was
            // constructed for `self`.
            unsafe { self.discard_pages_locked(token, deferred.as_mut()) }
        } else {
            Err(Status::INVALID_ARGS)
        };
        match result {
            Ok(num_pages) => Ok(VmCowReclaimSuccess {
                type_: VmCowReclaimType::Discard,
                num_pages,
                num_loaned_pages: 0,
            }),
            Err(_) => {
                // Mark the page accessed so that it's no longer a reclamation candidate. The other
                // error path above already does this inside `cannot_reclaim_page_locked()`.
                // SAFETY: Per the safety-usable invariant of `cannot_reclaim_page_locked`, `page`
                // is a valid `OBJECT`-state page owned by `self` in the page queues. Nothing has
                // changed that since: `self`'s lock has been held throughout, the walk above only
                // reads the page list, and per its safety-usable invariant a failed
                // `discard_pages_locked` removes no page.
                unsafe { Self::mark_accessed_and_count(page, VM_RECLAIM_FAIL_DISCARDABLE) };
                Err(VmCowReclaimFailure::Other)
            }
        }
    }

    /// Asks the VMO to attempt to reclaim the specified page. There are a few possible outcomes:
    /// 1. Exactly this page is reclaimed.
    /// 2. This page and other pages are reclaimed.
    /// 3. Just other pages are reclaimed.
    /// 4. No pages are reclaimed.
    ///
    /// Pages other than the one requested may get reclaimed due to any internal relationships
    /// between pages that make it meaningless or difficult to reclaim just the single page in
    /// question. In the cases of (3) and (4) there are some guarantees provided:
    /// 1. If the `page` was not from this VMO (or not at the specified offset) then nothing about
    ///    the `page` or this VMO will be modified.
    /// 2. If the `page` is from this VMO and offset (and was not reclaimed) then the page will have
    ///    been removed from any candidate reclamation lists (such as the DontNeed pager backed
    ///    list).
    ///
    /// The effect of (2) is that the caller can assume in the case of reclamation failure it will
    /// not keep finding this page as a reclamation candidate and infinitely retry it.
    /// `eviction_action` indicates whether the `always_need` eviction hint should be respected or
    /// ignored.
    ///
    /// The actual number of pages reclaimed is returned if successful, or a failure reason if not.
    ///
    /// # Safety
    ///
    /// * If `compressor` is `Some(c)`, the caller must exclusively own `c` in the `Ready` state
    ///   (armed via [`VmCompressor::arm`]), and `c` must belong to the global
    ///   `pmm::node().get_page_compression()` instance.
    /// * No `VmCowPages` lock, root `PageSource::paged_vmo_lock()`, spinlock, current-thread lock,
    ///   or active `ChainLockTransaction` may be held (blockable thread context; compression may
    ///   block and `DeferredOps`/ancestor locks may be acquired).
    pub unsafe fn reclaim_page(
        &self,
        page: VmPagePtr,
        offset: u64,
        eviction_action: EvictionAction,
        compressor: Option<&VmCompressor>,
    ) -> Result<VmCowReclaimSuccess, VmCowReclaimFailure> {
        self.assert_canary();

        // The compression path unmaps the page using a range that starts at `offset`, which has
        // to be page aligned, and callers are not required to pass an aligned offset.
        if !offset.is_multiple_of(::page::SIZE as u64) {
            core::hint::cold_path();
            return Err(VmCowReclaimFailure::IncorrectPage);
        }

        // See if we can reclaim by eviction.
        if self.can_evict() {
            // Evict pages in aligned batches of 16, which will correspond to a single
            // `VmPageListNode`.
            const EVICTION_LENGTH: u64 = VmPageListNode::NODE_SPAN_BYTES;
            let aligned_offset = offset & !(EVICTION_LENGTH - 1);
            // SAFETY: `self.can_evict()` was checked above, `aligned_offset` is a multiple of
            // `EVICTION_LENGTH` (a whole number of pages, and not zero), and per `# Safety` no
            // conflicting locks or chain-lock transaction are held in this blockable context.
            return unsafe {
                self.reclaim_range_for_eviction(aligned_offset, EVICTION_LENGTH, eviction_action)
            };
        }
        if let Some(compressor) = compressor
            && self.page_source().is_none()
            && self.discardable_tracker().is_none()
        {
            // SAFETY: `offset` is page aligned (checked above), `self.page_source().is_none()` was
            // checked above, and per `# Safety` `compressor` is exclusively owned in the `Ready`
            // state belonging to the global `VmCompression` with no conflicting locks or
            // chain-lock transaction held.
            return unsafe { self.reclaim_page_for_compression(page, offset, compressor) };
        }
        if self.discardable_tracker().is_some() {
            // On any errors touch the page so we stop trying to reclaim it. In particular for
            // discardable reclamation attempts, if the page we are passing is not the first page
            // in the discardable VMO then the discard will fail, so touching it will stop us from
            // continuously trying to trigger a discard with it.
            // SAFETY: `self.discardable_tracker().is_some()` was checked above, and per `# Safety`
            // no conflicting locks or chain-lock transaction are held in this blockable context.
            return unsafe { self.reclaim_discardable(page, offset) };
        }

        // Keep a count as having no reclamation strategy is probably a sign of misconfiguration.
        VM_RECLAIM_FAIL_NO_RECLAMATION_STRATEGY.add(1);

        // Either no other strategies, or reclamation failed, so to avoid this page remaining in a
        // reclamation list we simulate an access. Do not want to place it in the
        // `PageQueue::FAILED_RECLAIM` queue since our failure was not based on page contents.
        Err(self.mark_accessed_if_owned(page, offset))
    }

    /// Marks `page` as accessed in the page queues if it is still the page at `offset` in this
    /// VMO. Returns the failure for [`Self::reclaim_page`] to report:
    /// [`VmCowReclaimFailure::IncorrectPage`] if `page` is no longer at `offset`, and
    /// [`VmCowReclaimFailure::Other`] if it was marked as accessed.
    #[cold]
    #[inline(never)]
    fn mark_accessed_if_owned(&self, page: VmPagePtr, offset: u64) -> VmCowReclaimFailure {
        // Before touching it double check this page is part of this VMO, as otherwise we cannot
        // safely know its state to call `mark_accessed`.
        ksync::lock!(let guard = self.lock());
        let page_or_marker = self.page_list_locked(guard.token()).lookup(offset);
        // `VmPagePtr` is compared by address only, so use the pointer read from the slot rather
        // than the one passed in.
        let Some(page) =
            page_or_marker.filter(|p| p.is_page()).map(|p| p.page()).filter(|&p| p == page)
        else {
            return VmCowReclaimFailure::IncorrectPage;
        };
        // SAFETY: `page` was read from a page slot of `self` under `self`'s lock, so it is a valid
        // `OBJECT`-state page owned by `self` in the page queues.
        unsafe { pmm_page_queues().mark_accessed(page) };
        VmCowReclaimFailure::Other
    }

    /// Promotes pages in the specified range for reclamation under memory pressure.
    ///
    /// `range.offset` will be rounded down to the page boundary, and `range.len` will be rounded up
    /// to the page boundary.
    /// Currently used only for pager-backed VMOs to unmap the range (so pre-existing hardware
    /// accessed bits do not defeat eviction) and move eligible clean, unpinned root pages to the
    /// end of the pager-backed queue, so that they can be evicted first.
    ///
    /// # Safety
    ///
    /// * `self` must remain `LifeCycle::Alive` for the duration of the call and must not be a
    ///   hidden node.
    /// * No `VmCowPages` lock, root `PageSource::paged_vmo_lock()`, spinlock, current-thread
    ///   lock, or active `ChainLockTransaction` may be held (blockable thread context;
    ///   `DeferredOps` acquires `paged_vmo_lock` and the locks of the root and its children, and
    ///   this acquires `self.lock()` and can acquire the locks of ancestors of `self`).
    pub unsafe fn promote_range_for_reclamation(&self, range: VmCowRange) -> Result<(), Status> {
        self.assert_canary();

        // Hints only apply to pager backed VMOs, and zero lengths have no work to do.
        if !self.can_root_source_evict() || range.is_empty() {
            return Ok(());
        }

        // Find the root `VmCowPages` and its page source so `DeferredOps` is rooted on the root
        // and acquires its `paged_vmo_lock`. `root_owner` is declared before `deferred` so
        // `deferred` drops (running child range updates and releasing `paged_vmo_lock`) strictly
        // before `root_owner` drops with no locks held.
        let (root_owner, source) = if self.can_evict() {
            (None, self.page_source.clone())
        } else {
            #[rustfmt::skip]
            ksync::lock!(let guard = self
                .lock_ref()
                .lock_policy_with::<CriticalMutexOrderedPolicy>(self.lock_order() as usize));
            let guard_tok = guard.token();
            if !range.is_bounded_by(self.size_locked(guard_tok)) {
                core::hint::cold_path();
                return Err(Status::OUT_OF_RANGE);
            }
            debug_assert!(self.life_cycle_locked(guard_tok) == LifeCycle::Alive);
            ksync::lock!(let current = LockedPtr::empty());
            while current.as_mut().step_to_parent(self, guard_tok) {}
            let (cur, _cur_tok) = current.locked_or(self, guard_tok);
            debug_assert!(cur.can_evict());
            let source = cur.page_source.clone();
            // SAFETY: `cur` is `self` or one of its ancestors, whose lock is held by `guard` or
            // `current` until the end of this block, and `self` is alive so the ancestor chain and
            // `cur` are live. `VmCowPages` is reference-counted and freed by `VmCowPages::recycle`.
            let root = unsafe { RefPtr::make_ref_ptr_upgrade_from_raw(cur.as_raw()) }
                .expect("the root of a live hierarchy must be live");
            (Some(root), source)
        };
        debug_assert!(source.is_some());
        let root_ref: &VmCowPages = root_owner.as_deref().unwrap_or(self);
        let root_ptr = ptr::from_ref(root_ref);

        stack_pin_init!(let deferred = DeferredOps::new_with_page_source(root_ref, source));
        #[rustfmt::skip]
        ksync::lock!(let mut guard = self
            .lock_ref()
            .lock_policy_with::<CriticalMutexOrderedPolicy>(self.lock_order() as usize));
        let token = guard.as_mut().token_mut();
        if !range.is_bounded_by(self.size_locked(token)) {
            core::hint::cold_path();
            return Err(Status::OUT_OF_RANGE);
        }

        // High-priority VMOs cannot be evicted, so skip unmapping and isolating their pages.
        // Checking `self` here covers the direct-root case and skips the ancestor walk when a
        // clone is itself high-priority; the clone branch also checks the root below because a
        // high-priority root or sibling can still make the root high-priority.
        if self.high_priority_count_locked(token) != 0 {
            core::hint::cold_path();
            return Ok(());
        }

        let aligned = range.expand_till_page_aligned();

        // Unmap the root range before moving pages to the isolate queue so pre-existing accessed
        // bits do not defeat eviction while subsequent accesses fault back in. Pinned pages are
        // skipped by `range_change_update_mappings_locked`.
        //
        // Note: `range_change_update_locked` defers COW child unmaps until `deferred` drops (after
        // `move_to_reclaim_dont_need` and `guard` drop below), and `paged_vmo_lock` does not
        // serialize `VmAspace::harvest_all_user_accessed_bits`. When COW children exist, a
        // concurrent scanner harvest of a still-mapped child PTE in that narrow window can promote
        // a page back out of the isolate queue before the child is unmapped, which is acceptable
        // since `DontNeed` is a best-effort hint.
        let visible_len = if root_owner.is_some() {
            // Walk up to the root under `paged_vmo_lock` and `self`'s lock to compute the current
            // `parent_limit`-clamped root range and unmap it while holding the root's lock.
            // `current` drops at the end of this block before `get_lookup_cursor_locked` below.
            let (mut root_offset, mut visible_len) = (aligned.offset, aligned.len);
            ksync::lock!(let current = LockedPtr::empty());
            loop {
                let (cur, cur_tok) = current.locked_or(self, token);
                if !cur.has_parent_locked(cur_tok) {
                    debug_assert!(ptr::eq(cur, root_ref));
                    debug_assert!(cur.can_evict());
                    if cur.high_priority_count_locked(cur_tok) != 0 {
                        core::hint::cold_path();
                        return Ok(());
                    }
                    let root_range = VmCowRange::new(root_offset, visible_len);
                    // SAFETY: `cur_tok` witnesses `cur`'s (`root_ref`'s) own lock, `deferred` was
                    // constructed for `root_ref`, and `root_range` is non-empty, page-aligned, and
                    // without overflow (each step clamps `visible_len` by `parent_limit` and
                    // projects `root_offset` via `parent_offset`, staying within the root's size).
                    // By the pinning invariants on `VmCowPages`, any page mapped in the kernel
                    // address space without
                    // `vm_address_region::flag::DEBUG_DYNAMIC_KERNEL_MAPPING` is pinned
                    // (`pin_count != 0`) through the node it is mapped from, so every unpinned
                    // subrange of `root_range` in `root_ref` and its descendants satisfies
                    // `VmObjectPaged::range_change_update_locked`'s safety preconditions.
                    unsafe {
                        cur.range_change_update_locked(
                            cur_tok,
                            root_range,
                            RangeChangeOp::Unmap,
                            Some(deferred.as_mut()),
                        );
                    }
                    break visible_len;
                }
                visible_len =
                    clamped_limit(root_offset, visible_len, cur.parent_limit_locked(cur_tok));
                if visible_len == 0 {
                    return Ok(());
                }
                root_offset = debug_checked_add(root_offset, cur.parent_offset_locked(cur_tok));
                let stepped = current.as_mut().step_to_parent(self, token);
                debug_assert!(stepped);
            }
        } else {
            // SAFETY: `token` witnesses `self`'s (`root_ref`'s) own lock, `deferred` was
            // constructed for `self`, and `aligned` is non-empty, page-aligned, and bounded by
            // `self.size_locked(token)` (no overflow). By the pinning invariants on `VmCowPages`,
            // every unpinned subrange of `aligned` in `self` and its descendants satisfies
            // `VmObjectPaged::range_change_update_locked`'s safety preconditions.
            unsafe {
                self.range_change_update_locked(
                    token,
                    aligned,
                    RangeChangeOp::Unmap,
                    Some(deferred.as_mut()),
                );
            }
            aligned.len
        };

        stack_try_pin_init!(
            // SAFETY: `token` is from `guard` holding `self.lock()`. `aligned.offset` and
            // `visible_len` are page-aligned, `0 < visible_len <= aligned.len`, and
            // `aligned.end() <= self.size_locked(token)`. Per `# Safety`, `self` is alive and not
            // hidden, and ancestor lock-acquisition preconditions hold (`current` dropped above).
            let cursor = unsafe {
                self.get_lookup_cursor_locked(token, VmCowRange::new(aligned.offset, visible_len))
            }
        );
        let mut cursor = match cursor {
            Ok(cursor) => cursor,
            Err(status) => {
                core::hint::cold_path();
                return Err(status);
            }
        };
        // Do not consider pages accessed as the goal is to reclaim them, not consider them used.
        cursor.as_mut().disable_mark_accessed();

        let page_size = ::page::SIZE as u64;
        let mut offset = aligned.offset;
        let end_offset = aligned.offset + visible_len;
        let mut promoted: i64 = 0;
        while offset < end_offset {
            // Lookup the page if it exists, without allocating or requesting write access.
            // On success or failure this advances the cursor to the next offset.
            if let Some(page) = cursor.as_mut().maybe_page(false) {
                // Hints only apply to the root VMO, as that is where the page source is.
                // Don't move a pinned page or a dirty page to the DontNeed queue. Note that this
                // does not unset the `always_need` bit if it has been previously set; the
                // `always_need` hint is sticky.
                // SAFETY: Per the `# Safety-usable invariant` of `LookupCursor::maybe_page`,
                // `page` is an `OBJECT`-state page in the page list of its owner, and the owner's
                // lock stays held until the next `maybe_page` call or until `cursor` is dropped,
                // serializing writers of the back pointer and `flags`.
                let owner_ptr = unsafe { page.get_object() }.cast::<VmCowPages>();
                debug_assert!(!owner_ptr.is_null());
                if ptr::eq(owner_ptr.cast_const(), root_ptr)
                    // SAFETY: Per `maybe_page`'s invariant above, `page` is in the `OBJECT` state
                    // with its owner's lock held.
                    && unsafe { page.get_pin_count() } == 0
                    // SAFETY: Per `maybe_page`'s invariant above, `page` is a valid `OBJECT`-state
                    // `VmPage` with its owner's lock held.
                    && unsafe { Self::is_page_clean(page) }
                {
                    // SAFETY: Per `maybe_page`'s invariant above, `page` is owned by `root_ref`
                    // (`OBJECT` state) and assigned to the page queues while its lock is held.
                    unsafe { pmm_page_queues().move_to_reclaim_dont_need(page) };
                    promoted += 1;
                }
            }
            offset += page_size;
        }
        if promoted > 0 {
            VM_VMO_DONT_NEED.add(promoted);
        }
        Ok(())
    }

    /// Protects pages in the specified range from reclamation under memory pressure.
    ///
    /// `range.offset` will be rounded down to the page boundary, and `range.len` will be rounded up
    /// to the page boundary. Any absent pages in the range will first be committed and then, if
    /// `set_always_need` is true, the `always_need` flag in the pages will be set.
    /// If the `ignore_errors` flag is set then any per page errors will be ignored and future pages
    /// in the range will still be operated on. If this flag is not set then any kind of error
    /// causes an immediate abort.
    ///
    /// # Safety
    ///
    /// * `self` must remain `LifeCycle::Alive` for the duration of the call and must not be a
    ///   hidden node.
    /// * This acquires `DeferredOps::new(self)` (`paged_vmo_lock`) and `self.lock()`, and can
    ///   acquire the locks of ancestors of `self`. After releasing those it can replace a loaned
    ///   page through `replace_page` on the owner of the page, which acquires `paged_vmo_lock` and
    ///   the lock of the owner, and it can wait on page requests, which requires that no locks
    ///   are held. The caller must hold no locks at all, in particular not `paged_vmo_lock`,
    ///   `self.lock()`, any other `VmCowPages` lock or a spinlock, and must be in a blockable
    ///   thread context with no active `ChainLockTransaction`.
    pub unsafe fn protect_range_from_reclamation(
        &self,
        mut range: VmCowRange,
        set_always_need: bool,
        ignore_errors: bool,
    ) -> Result<(), Status> {
        self.assert_canary();

        // Hints only apply to pager backed VMOs.
        if !self.can_root_source_evict() {
            return Ok(());
        }

        // Validate that the range is completely in range at the start of the operation. Although we
        // tolerate the VMO shrinking during the operation, the range must be valid at the point we
        // started.
        {
            #[rustfmt::skip]
            ksync::lock!(let guard = self
                .lock_ref()
                .lock_policy_with::<CriticalMutexOrderedPolicy>(self.lock_order() as usize));
            let token = guard.token();
            if !range.is_bounded_by(self.size_locked(token)) {
                core::hint::cold_path();
                return Err(Status::OUT_OF_RANGE);
            }
            // Zero lengths have no work to do.
            if range.is_empty() {
                return Ok(());
            }
        }

        range = range.expand_till_page_aligned();

        // Neither the zero page nor whether `self` has a page source ever changes, so read both
        // once instead of for every page.
        let zero_page = vm_get_zero_page();
        let self_has_page_source = self.page_source().is_some();

        stack_pin_init!(let page_request = MultiPageRequest::new());
        while !range.is_empty() {
            // Any loaned page replacement needs to happen outside the main lock acquisition, so if
            // a loaned page is found the inner block returns its details to process after dropping
            // the lock.
            let mut status = Ok(());
            let loaned_replacement = {
                stack_pin_init!(let deferred = DeferredOps::new(self));
                #[rustfmt::skip]
                ksync::lock!(let mut guard = self
                    .lock_ref()
                    .lock_policy_with::<CriticalMutexOrderedPolicy>(self.lock_order() as usize));
                let token = guard.as_mut().token_mut();
                // The size might have changed since we dropped the lock. Adjust the range if
                // required.
                let size = self.size_locked(token);
                if range.offset >= size {
                    core::hint::cold_path();
                    // No more pages to hint.
                    return Ok(());
                }
                // Shrink the range if required. Proceed with hinting on the remaining pages in the
                // range; we've already hinted on the preceding pages, so just go on ahead instead
                // of returning an error. The range was valid at the time we started hinting.
                if !range.is_bounded_by(size) {
                    core::hint::cold_path();
                    range = range.with_length(size - range.offset);
                }

                stack_try_pin_init!(
                    // SAFETY: `token` is from `guard` holding `self.lock()`. `range` is
                    // page-aligned, non-empty, and bounded by `self.size_locked(token)`. Per
                    // `# Safety`, `self` is alive and not hidden, and the conditions for acquiring
                    // ancestor locks hold.
                    let cursor = unsafe { self.get_lookup_cursor_locked(token, range) }
                );
                let mut cursor = match cursor {
                    Ok(cursor) => cursor,
                    Err(err) => {
                        core::hint::cold_path();
                        return Err(err);
                    }
                };
                loop {
                    if range.is_empty() {
                        break None;
                    }
                    // Lookup the page, this will fault in the page from the parent if necessary,
                    // but will not allocate pages directly in `self` if it is a child.
                    let result = cursor.as_mut().require_read_page(
                        range.len / (::page::SIZE as u64),
                        deferred.as_mut(),
                        page_request.as_ref(),
                    );
                    let page = match result {
                        Ok(res) => res.page,
                        Err(err) => {
                            core::hint::cold_path();
                            status = Err(err);
                            break None;
                        }
                    };
                    // If we reached here, we successfully found a page at the current offset.

                    // Whether the root has a page source that can evict is fixed when `self` is
                    // created (it depends only on `options`), so the check made on entry still
                    // holds after the lock was dropped while waiting above.
                    debug_assert!(self.can_root_source_evict());

                    // Check to see if the page is owned by the root VMO. Hints only apply to the
                    // root, as that is where the page source is. Ignore the zero page, which has no
                    // owner and is not in the `OBJECT` state.
                    if page != zero_page {
                        // SAFETY: `page` was returned by `cursor.require_read_page` and is not the
                        // zero page, so per the `# Safety-usable invariant` of that method it is an
                        // `OBJECT`-state page in the page list of its owner, and the lock of the
                        // owner stays held until the next operation on `cursor`, which is the
                        // `require_read_page` of the next iteration, or until `cursor` is dropped
                        // at the end of this block. That lock serializes the writers of the back
                        // pointer and offset.
                        let owner_ptr = unsafe { page.get_object() }.cast::<VmCowPages>();
                        debug_assert!(!owner_ptr.is_null());
                        // A page that `self` owns needs no read through the back pointer.
                        let owner_has_page_source =
                            if ptr::eq(owner_ptr.cast_const(), ptr::from_ref(self)) {
                                self_has_page_source
                            } else {
                                // SAFETY: Per the same invariant, `owner_ptr` is the back pointer
                                // of a page in the page list of its owner, so it points to that
                                // owner, a `VmCowPages`: it is not null and is aligned. The
                                // owner's lock is held as above, and a node whose lock is held is
                                // live. No `&mut VmCowPages` is created while a node is live,
                                // so the shared reference conflicts with no other access. The
                                // reference is not used after this expression.
                                unsafe { owner_ptr.as_ref_unchecked() }.page_source().is_some()
                            };
                        if owner_has_page_source {
                            // If the page is loaned, replace it with a non-loaned page. Loaned
                            // pages are reclaimed by eviction, and hinted pages should not be
                            // evicted.
                            // SAFETY: As above, per the invariant of `require_read_page`: `page`
                            // is an `OBJECT`-state page in its owner's page list, and the owner's
                            // lock is held, so its loaned state cannot change during the read.
                            if unsafe { page.is_loaned() } {
                                core::hint::cold_path();
                                debug_assert!({
                                    // SAFETY: Per the invariant of `require_read_page`, `page` is
                                    // in the `OBJECT` state and its owner's lock is held.
                                    unsafe { Self::is_page_clean(page) }
                                });
                                // `cursor` keeps the owner's lock held here, so the owner is live
                                // while upgrading `owner_ptr` to a `RefPtr`. Once this block drops
                                // `cursor` and `guard`, the page may be removed concurrently from
                                // the owner, which `replace_page` below handles.
                                // SAFETY: Per the invariant of `require_read_page`, `owner_ptr`
                                // points to the owner of `page`, a `VmCowPages` whose lock is held
                                // here, so it is live for the duration of the call. A `VmCowPages`
                                // is a reference-counted object that `VmCowPages::recycle` frees.
                                let owner =
                                    unsafe { RefPtr::make_ref_ptr_upgrade_from_raw(owner_ptr) }
                                        .expect("loaned_page_owner must be live");
                                // SAFETY: Per the invariant of `require_read_page`, `page` is in
                                // the `OBJECT` state and its owner's lock is held.
                                let offset = unsafe { page.get_page_offset() };
                                break Some((owner, page, offset));
                            }

                            if set_always_need {
                                // SAFETY: As above, per the invariant of `require_read_page`:
                                // `page` is a valid `OBJECT`-state page whose owner's lock is
                                // held, and `!page.is_loaned()` was checked above, so writing
                                // `flags` is serialized with every other access.
                                unsafe { page.set_always_need(true) };
                                VM_VMO_ALWAYS_NEED.add(1);
                                // Nothing more to do beyond marking the page `always_need` true.
                                // The lookup must have already marked the page accessed, moving it
                                // to the head of the first page queue.
                            }
                        }
                    }

                    range = range.trimmed_from_start(::page::SIZE as u64);
                }
            };
            // Check if we exited to swap a loaned page.
            if let Some((loaned_page_owner, loaned_page, loaned_page_offset)) = loaned_replacement {
                core::hint::cold_path();
                // SAFETY: The reference is only used by the call below, which does not otherwise
                // access `page_request`.
                let anonymous = unsafe { page_request.as_ref().get_anonymous() };
                status = loaned_page_owner
                    .replace_page(
                        loaned_page,
                        loaned_page_offset,
                        ReplaceTarget::NonLoaned(anonymous),
                    )
                    .map(|_| ());
                if status != Err(Status::SHOULD_WAIT) {
                    // Between finding the loaned page and attempting to replace it the lock was
                    // dropped and so `replace_page` could spuriously fail, hence ignore any other
                    // failure and go around the loop and retry.
                    status = Ok(());
                }
            }
            if status.is_err() {
                core::hint::cold_path();
                if status == Err(Status::SHOULD_WAIT) {
                    status = page_request.as_ref().wait(true);

                    // If the wait succeeded, `range.offset` will now have a backing page, so we
                    // need to try the same offset again with a new cursor.
                    if status.is_ok() {
                        continue;
                    }
                }

                // Should only get here if an error was encountered, check if we should ignore or
                // return it.
                debug_assert!(status.is_err());
                if !ignore_errors {
                    return status;
                }

                // Ignore the error, move to the next offset.
                page_request.as_ref().cancel_requests();
                range = range.trimmed_from_start(::page::SIZE as u64);
            }
        }
        Ok(())
    }

    /// Ensures any pages in `range` are not compressed, without otherwise committing pages.
    ///
    /// # Safety
    ///
    /// * `self` must remain `LifeCycle::Alive` for the duration of the call and must not be a
    ///   hidden node.
    /// * This acquires `self.lock()` and can acquire the locks of ancestors of `self`. After
    ///   releasing those it can wait on a page request, which requires that no locks are held.
    ///   The caller must hold no locks at all, in particular not `self.lock()`, any other
    ///   `VmCowPages` lock or a spinlock, and must be in a blockable thread context with no active
    ///   `ChainLockTransaction`.
    pub unsafe fn decompress_in_range(&self, range: VmCowRange) -> Result<(), Status> {
        self.assert_canary();

        // Declared before `guard` so a page allocated during a `SHOULD_WAIT` retry survives into
        // the next loop iteration (avoiding immediate free-and-realloc churn) and any unused page
        // is freed after `guard` releases `self.lock()`.
        let mut page_request = AnonymousPageRequest::new();
        #[rustfmt::skip]
        ksync::lock!(let mut guard = self
            .lock_ref()
            .lock_policy_with::<CriticalMutexOrderedPolicy>(self.lock_order() as usize));
        if !range.is_bounded_by(self.size_locked(guard.token())) {
            core::hint::cold_path();
            return Err(Status::OUT_OF_RANGE);
        }
        if range.is_empty() {
            return Ok(());
        }

        let mut cur_offset = ::page::round_down(range.offset as usize) as u64;
        let end_offset = ::page::round_up(range.end() as usize) as u64;

        loop {
            let status = {
                let token = guard.as_mut().token_mut();
                let start = cur_offset;
                let func = |p: VmPageOrMarkerRef<'_>,
                            owner: &VmCowPages,
                            owner_token: &LockToken<'_, VmCowPagesLockClass>,
                            this_offset: u64,
                            owner_offset: u64| {
                    if !p.is_reference() {
                        return Status::NEXT;
                    }
                    // SAFETY: `p` is a slot of `owner`'s page list at `owner_offset` holding a
                    // live compressed reference (checked above), `owner_token` is for `owner`'s
                    // lock, which is held (safety-usable invariant of the walk), and per
                    // `# Safety` this runs in a blockable thread context with no active
                    // `ChainLockTransaction`.
                    match unsafe {
                        owner.replace_reference_with_page_locked(
                            owner_token,
                            p,
                            owner_offset,
                            Some(&mut page_request),
                        )
                    } {
                        Ok(()) => {
                            cur_offset = this_offset.wrapping_add(::page::SIZE as u64);
                            Status::NEXT
                        }
                        Err(status) => {
                            core::hint::cold_path();
                            status
                        }
                    }
                };
                // SAFETY: `token` is from `guard` holding `self.lock()`. `func` only touches
                // `owner`'s page list via `p`: its only call is
                // `replace_reference_with_page_locked`, which per its safety-usable invariant
                // accesses the page list of `owner` only through `p`. No reference or cursor into
                // `self.page_list` is live, and per `# Safety` the ancestor lock-acquisition
                // preconditions hold.
                unsafe {
                    self.for_every_owned_mutable_hierarchy_page_in_range_locked(
                        token,
                        func,
                        start,
                        end_offset.wrapping_sub(start),
                    )
                }
            };
            let Err(status) = status else {
                return Ok(());
            };
            core::hint::cold_path();
            if status != Status::SHOULD_WAIT {
                return Err(status);
            }
            guard.as_mut().call_unlocked(|| page_request.allocate(true))?;
        }
    }

    /// Returns the number of locked and unlocked pages in this discardable VMO (zero counts if
    /// this VMO is not discardable, or has not opted into locking / unlocking yet).
    ///
    /// See `DiscardableVmoTracker::debug_discardable_page_counts()`.
    pub fn debug_get_discardable_page_counts(&self) -> DiscardablePageCounts {
        self.assert_canary();
        let mut counts = DiscardablePageCounts::default();

        // Not a discardable VMO.
        let Some(tracker) = self.discardable_tracker() else {
            return counts;
        };

        ksync::lock!(let guard = self.lock());
        let token = guard.token();

        // SAFETY: `tracker` belongs to `self` and `self`'s lock is held via `token`.
        let state = unsafe { tracker.discardable_state_locked(token) };
        // This is a discardable VMO but hasn't opted into locking / unlocking yet.
        if state == DiscardableState::Unset {
            return counts;
        }

        let mut pages: u64 = 0;
        let _ = self.page_list_locked(token).for_every_page(|p, _| {
            // TODO(https://fxbug.dev/42138396) Figure out attribution between pages and references.
            if p.is_page_or_ref() {
                pages += 1;
            }
            Status::NEXT
        });

        match state {
            DiscardableState::Reclaimable => {
                counts.unlocked = pages;
            }
            DiscardableState::Unreclaimable => {
                counts.locked = pages;
            }
            DiscardableState::Discarded => {
                debug_assert_eq!(pages, 0);
            }
            DiscardableState::Unset => {}
        }

        counts
    }

    /// Dumps all the reclamation counters to the debuglog.
    pub fn debug_dump_reclaim_counters() {
        const COUNTERS: [(&str, Counter); 14] = [
            // Per reclaim attempt.
            ("discardable", VM_RECLAIM_FAIL_DISCARDABLE),
            ("no strategy", VM_RECLAIM_FAIL_NO_RECLAMATION_STRATEGY),
            ("evict range", VM_RECLAIM_EVICT_FAIL_RANGE),
            // Per page.
            ("incorrect page", VM_RECLAIM_FAIL_PAGE_INCORRECT),
            ("pinned", VM_RECLAIM_FAIL_PAGE_PINNED),
            ("evict always need", VM_RECLAIM_EVICT_FAIL_PAGE_ALWAYS_NEED),
            ("evict dirty", VM_RECLAIM_EVICT_FAIL_PAGE_DIRTY),
            ("evict wrong queue", VM_RECLAIM_EVICT_FAIL_PAGE_WRONG_QUEUE),
            ("evict vmo high priority", VM_RECLAIM_EVICT_FAIL_PAGE_VMO_HIGH_PRIORITY),
            ("evict accessed", VM_RECLAIM_EVICT_FAIL_PAGE_ACCESSED),
            // Compression.
            ("compress alloc", VM_RECLAIM_COMPRESS_FAIL_ALLOC),
            ("compress accessed", VM_RECLAIM_COMPRESS_FAIL_PAGE_ACCESSED),
            ("compress vmo high priority", VM_RECLAIM_COMPRESS_FAIL_VMO_HIGH_PRIORITY),
            ("compress uncached", VM_RECLAIM_COMPRESS_FAIL_UNCACHED),
        ];
        for &(label, counter) in &COUNTERS {
            kprintln!("Failed reclaim: {label:s} {}", counter.sum_across_all_cpus());
        }
    }

    /// Helper to check whether the requested range for `lock_range_locked` /
    /// `try_lock_range_locked` / `unlock_range_locked` is valid.
    #[inline]
    fn is_lock_range_valid_locked(
        &self,
        token: &LockToken<'_, VmCowPagesLockClass>,
        range: VmCowRange,
    ) -> bool {
        range.offset == 0 && range.len == self.size_locked(token)
    }

    /// See `VmObjectInterface::lock_range`.
    ///
    /// # Safety
    ///
    /// The caller must ensure `token` witnesses ownership of `self`'s own `VmCowPages` lock.
    pub unsafe fn lock_range_locked(
        &self,
        token: &mut LockToken<'_, VmCowPagesLockClass>,
        range: VmCowRange,
    ) -> Result<zx_vmo_lock_state_t, Status> {
        self.assert_canary();
        debug_assert!(self.lock_is_held());
        let discardable_tracker =
            self.discardable_tracker().expect("lock_range_locked requires discardable_tracker");

        if !self.is_lock_range_valid_locked(token, range) {
            core::hint::cold_path();
            return Err(Status::OUT_OF_RANGE);
        }

        // SAFETY: `discardable_tracker` belongs to `self` and `self`'s lock is held via `token`.
        let res = unsafe {
            discardable_tracker.lock_discardable_locked(token, /*try_lock=*/ false)
        };
        // Locking must succeed if try_lock was false.
        debug_assert!(res.is_ok());
        let ret = res?;

        // If the VMO just became unreclaimable as a result of this lock, refresh the page queue
        // state of all of its pages, which will move them out of any reclaimable queue.
        if ret.updated_reclaim_candidates {
            let _ = self.page_list_locked(token).for_every_page(|page_or_marker, offset| {
                if page_or_marker.is_page() {
                    let page = page_or_marker.page();
                    // SAFETY: `page` is in `self`'s page list (`OBJECT` state) while `self`'s lock
                    // is held via `token`, excluding all concurrent writers of the packed `flags`
                    // byte.
                    if unsafe { page.get_pin_count() } == 0 {
                        // SAFETY: Per `# Safety`, `token` witnesses ownership of `self`'s own
                        // lock, and `page` is owned by `self` (`OBJECT` state) and already in a
                        // page queue.
                        unsafe { self.move_to_not_pinned_locked(token, page, offset) };
                    }
                }
                Status::NEXT
            });
        }

        Ok(zx_vmo_lock_state_t {
            offset: range.offset,
            size: range.len,
            discarded_offset: 0,
            discarded_size: if ret.was_discarded { self.size_locked(token) } else { 0 },
        })
    }

    /// See `VmObjectInterface::try_lock_range`.
    ///
    /// # Safety
    ///
    /// The caller must ensure `token` witnesses ownership of `self`'s own `VmCowPages` lock.
    pub unsafe fn try_lock_range_locked(
        &self,
        token: &mut LockToken<'_, VmCowPagesLockClass>,
        range: VmCowRange,
    ) -> Result<(), Status> {
        self.assert_canary();
        debug_assert!(self.lock_is_held());
        let discardable_tracker =
            self.discardable_tracker().expect("try_lock_range_locked requires discardable_tracker");

        if !self.is_lock_range_valid_locked(token, range) {
            core::hint::cold_path();
            return Err(Status::OUT_OF_RANGE);
        }

        // SAFETY: `discardable_tracker` belongs to `self` and `self`'s lock is held via `token`.
        let ret = unsafe {
            discardable_tracker.lock_discardable_locked(token, /*try_lock=*/ true)
        }?;

        // If the VMO just became unreclaimable as a result of this lock, refresh the page queue
        // state of all of its pages, which will move them out of any reclaimable queue.
        if ret.updated_reclaim_candidates {
            let _ = self.page_list_locked(token).for_every_page(|page_or_marker, offset| {
                if page_or_marker.is_page() {
                    let page = page_or_marker.page();
                    // SAFETY: `page` is in `self`'s page list (`OBJECT` state) while `self`'s lock
                    // is held via `token`, excluding all concurrent writers of the packed `flags`
                    // byte.
                    if unsafe { page.get_pin_count() } == 0 {
                        // SAFETY: Per `# Safety`, `token` witnesses ownership of `self`'s own
                        // lock, and `page` is owned by `self` (`OBJECT` state) and already in a
                        // page queue.
                        unsafe { self.move_to_not_pinned_locked(token, page, offset) };
                    }
                }
                Status::NEXT
            });
        }

        Ok(())
    }

    /// See `VmObjectInterface::unlock_range`.
    ///
    /// # Safety
    ///
    /// The caller must ensure `token` witnesses ownership of `self`'s own `VmCowPages` lock.
    pub unsafe fn unlock_range_locked(
        &self,
        token: &mut LockToken<'_, VmCowPagesLockClass>,
        range: VmCowRange,
    ) -> Result<(), Status> {
        self.assert_canary();
        debug_assert!(self.lock_is_held());
        let discardable_tracker =
            self.discardable_tracker().expect("unlock_range_locked requires discardable_tracker");

        if !self.is_lock_range_valid_locked(token, range) {
            core::hint::cold_path();
            return Err(Status::OUT_OF_RANGE);
        }

        // SAFETY: `discardable_tracker` belongs to `self` and `self`'s lock is held via `token`.
        let updated_reclaim_candidates =
            unsafe { discardable_tracker.unlock_discardable_locked(token) }?;

        // If the VMO just became reclaimable as a result of this unlock, refresh the page queue
        // state of all of its pages, which will move them into the reclaimable queue.
        if updated_reclaim_candidates {
            // SAFETY: `discardable_tracker` belongs to `self` and `self`'s lock is held via
            // `token`.
            debug_assert!(unsafe { discardable_tracker.is_eligible_for_reclamation_locked(token) });
            let _ = self.page_list_locked(token).for_every_page(|page_or_marker, offset| {
                if page_or_marker.is_page() {
                    let page = page_or_marker.page();
                    // SAFETY: `page` is in `self`'s page list (`OBJECT` state) while `self`'s lock
                    // is held via `token`, excluding all concurrent writers of the packed `flags`
                    // byte.
                    if unsafe { page.get_pin_count() } == 0 {
                        // SAFETY: Per `# Safety`, `token` witnesses ownership of `self`'s own
                        // lock, and `page` is owned by `self` (`OBJECT` state) and already in a
                        // page queue.
                        unsafe { self.move_to_not_pinned_locked(token, page, offset) };
                    }
                }
                Status::NEXT
            });
        }

        Ok(())
    }
}
