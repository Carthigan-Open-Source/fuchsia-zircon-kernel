// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

// This file was split out of the parent module without changing the code in it. The glob
// import keeps the single namespace that the code had in one file, so that the move did not
// depend on writing a new import list for each file. It can be narrowed to explicit imports.
use super::*;

/// Used to track dirty_state in the vm_page_t.
///
/// The transitions between the three states can roughly be summarized as follows:
/// 1. A page starts off as Clean when supplied.
/// 2. A write transitions the page from Clean to Dirty.
/// 3. A writeback_begin moves the Dirty page to AwaitingClean.
/// 4. A writeback_end moves the AwaitingClean page to Clean.
/// 5. A write that comes in while the writeback is in progress (i.e. the page is AwaitingClean)
///    moves the AwaitingClean page back to Dirty.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DirtyState {
    /// The page does not track dirty state. Used for non pager backed pages.
    Untracked = 0,
    /// The page is clean, i.e. its contents have not been altered from when the page was supplied.
    Clean = 1,
    /// The page's contents have been modified from the time of supply, and should be written back
    /// to the page source at some point.
    Dirty = 2,
    /// The page still has modified contents, but the page source is in the process of writing back
    /// the changes. This is used to ensure that a consistent version is written back, and that any
    /// new modifications that happen during the writeback are not lost. The page source will mark
    /// pages AwaitingClean before starting any writeback.
    AwaitingClean = 3,
    /// Number of states.
    NumStates = 4,
}
::zr::static_assert!((DirtyState::NumStates as u32) <= crate::vm::page::object::MAX_DIRTY_STATES);

impl VmCowPages {
    /// Returns the raw dirty state bits of `page`.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `page` points to a valid `VmPage` in the `OBJECT` state, and
    /// that reading its `object` union variant / `flags` is safe without data races (e.g. by
    /// holding the owning `VmCowPages` lock).
    #[inline]
    pub(super) unsafe fn page_dirty_state(page: VmPagePtr) -> u8 {
        debug_assert_eq!(page.state(), VmPageState::OBJECT);
        // SAFETY: The caller guarantees `object` is the active union variant and that reading its
        // flags does not race with concurrent writes.
        unsafe { page.get_dirty_state() }
    }

    /// # Safety
    ///
    /// The caller must ensure that `page` points to a valid `VmPage` in the `OBJECT` state, and
    /// that reading its `object` union variant / `flags` is safe without data races (e.g. by
    /// holding the owning `VmCowPages` lock).
    #[inline]
    pub(super) unsafe fn is_page_dirty_tracked(page: VmPagePtr) -> bool {
        // SAFETY: The caller upholds the safety preconditions of `page_dirty_state`.
        unsafe { Self::page_dirty_state(page) != DirtyState::Untracked as u8 }
    }

    /// # Safety
    ///
    /// The caller must ensure that `page` points to a valid `VmPage` in the `OBJECT` state, and
    /// that reading its `object` union variant / `flags` is safe without data races (e.g. by
    /// holding the owning `VmCowPages` lock).
    #[inline]
    pub(super) unsafe fn is_page_dirty(page: VmPagePtr) -> bool {
        // SAFETY: The caller upholds the safety preconditions of `page_dirty_state`.
        unsafe { Self::page_dirty_state(page) == DirtyState::Dirty as u8 }
    }

    /// # Safety
    ///
    /// The caller must ensure that `page` points to a valid `VmPage` in the `OBJECT` state, and
    /// that reading its `object` union variant / `flags` is safe without data races (e.g. by
    /// holding the owning `VmCowPages` lock).
    #[inline]
    pub(super) unsafe fn is_page_clean(page: VmPagePtr) -> bool {
        // SAFETY: The caller upholds the safety preconditions of `page_dirty_state`.
        unsafe { Self::page_dirty_state(page) == DirtyState::Clean as u8 }
    }

    /// # Safety
    ///
    /// The caller must ensure that `page` points to a valid `VmPage` in the `OBJECT` state, and
    /// that reading its `object` union variant / `flags` is safe without data races (e.g. by
    /// holding the owning `VmCowPages` lock).
    #[inline]
    pub(super) unsafe fn is_page_awaiting_clean(page: VmPagePtr) -> bool {
        // SAFETY: The caller upholds the safety preconditions of `page_dirty_state`.
        unsafe { Self::page_dirty_state(page) == DirtyState::AwaitingClean as u8 }
    }

    /// The modified state is only supported for root pager-backed VMOs, and will get queried (and
    /// possibly reset) on the next `query_pager_vmo_stats_locked()` call. Although the modified
    /// state is only tracked for the root VMO.
    #[inline]
    pub fn mark_modified_locked(&self, token: &mut LockToken<'_, VmCowPagesLockClass>) {
        if !self.is_dirty_tracked() {
            return;
        }
        debug_assert!(self.page_source_type() == PageSourceType::UserPager);
        self.set_pager_stats_modified_locked(token, true);
    }

    /// Tries to prepare the range [offset, offset + len) for writing by marking pages dirty or
    /// verifying that they are already dirty. It is possible for only some or none of the pages in
    /// the range to be dirtied at the end of this call. The returned (page-aligned) length starting
    /// at `offset` contains dirty pages, either already dirty before making the call or dirtied
    /// during the call. In other words, the range [offset, offset + dirty_len) will be dirty when
    /// this call returns, i.e. prepared for the write to proceed, where `dirty_len <= len`.
    ///
    /// If the specified range starts with pages that are not already dirty and need to request the
    /// page source before transitioning to dirty, a DIRTY page request will be forwarded to the
    /// page source. In this case `Err(Status::SHOULD_WAIT)` will be returned and the caller should
    /// wait on `page_request`. If no page requests need to be generated, i.e. we could find some
    /// pages that are already dirty at the start of the range, or if the VMO does not require dirty
    /// transitions to be trapped, `Ok(dirty_len)` is returned.
    ///
    /// `offset` and `len` should be page-aligned.
    ///
    /// # Safety
    ///
    /// The caller must ensure `token` witnesses ownership of `self`'s own `VmCowPages` lock.
    ///
    /// # Safety-usable invariant
    ///
    /// On `Ok(dirty_len)`, `dirty_len` is a multiple of `page::SIZE` and `<= range.len`, and no
    /// request was queued on `page_request`: a DIRTY request is only queued when this returns an
    /// `Err`.
    #[inline(never)]
    pub unsafe fn prepare_for_write_locked(
        &self,
        token: &LockToken<'_, VmCowPagesLockClass>,
        range: VmCowRange,
        page_request: Pin<&LazyPageRequest>,
    ) -> Result<u64, Status> {
        debug_assert!(range.is_page_aligned());
        debug_assert!(range.is_bounded_by(self.size_locked(token)));

        let page_source =
            self.page_source().expect("prepare_for_write_locked requires a page source");
        debug_assert!(self.page_source_type() == PageSourceType::UserPager);

        let start_offset = range.offset;
        let end_offset = range.end();

        // If the VMO does not require us to trap dirty transitions, simply mark the pages dirty,
        // and move them to the dirty page queue. Do this only for the first consecutive run of
        // committed pages within the range starting at offset. Any absent pages will need to be
        // provided by the page source, which might fail and terminate the lookup early. Any zero
        // page markers and zero intervals might need to be forked, which can fail too. Only mark
        // those pages dirty that the lookup is guaranteed to return successfully.
        if !page_source.should_trap_dirty_transitions() {
            let mut dirty_len: u64 = 0;
            // Capture `self`, `token` and `start_offset` by value and `dirty_len` by `&mut`, so
            // that the closure does not reload them through an extra pointer on every page.
            let dirty_len_ref = &mut dirty_len;
            let status = self.page_list_locked(token).for_every_page_and_gap_in_range(
                start_offset,
                end_offset,
                move |p, off| {
                    if p.is_marker() || p.is_interval_zero() {
                        // Found a marker or zero interval. End the traversal.
                        return Status::STOP;
                    }
                    // VMOs with a page source will never have compressed references, so this
                    // should be a real page.
                    debug_assert!(p.is_page());
                    let page = p.page();
                    // SAFETY: `page` is in `self`'s page list in the `OBJECT` state and `token`
                    // proves `self`'s lock is held, serializing all accesses to its object state.
                    unsafe {
                        debug_assert!(Self::is_page_dirty_tracked(page));
                        debug_assert!(page.get_object() == self.as_raw().cast::<c_void>());
                        debug_assert!(page.get_page_offset() == off);

                        // End the traversal if we encounter a loaned page. We reclaim loaned
                        // pages by evicting them, and dirty pages cannot be evicted.
                        if page.is_loaned() {
                            core::hint::cold_path();
                            // If this is a loaned page, it should be clean.
                            debug_assert!(Self::is_page_clean(page));
                            return Status::STOP;
                        }
                        debug_assert!(!page.is_loaned());

                        // Mark the page dirty.
                        if !Self::is_page_dirty(page) {
                            self.update_dirty_state_locked(
                                token,
                                page,
                                off,
                                DirtyState::Dirty,
                                /*is_pending_add=*/ false,
                            );
                        }
                    }
                    // The page was either already dirty, or we just marked it dirty. Proceed to
                    // the next one.
                    debug_assert!(start_offset + *dirty_len_ref == off);
                    *dirty_len_ref += ::page::SIZE as u64;
                    Status::NEXT
                },
                |_start, _end| {
                    // We found a gap. End the traversal.
                    Status::STOP
                },
            );
            // We don't expect a failure from the traversal.
            debug_assert!(status.is_ok());

            return Ok(dirty_len);
        }

        // Otherwise, generate a DIRTY page request for pages in the range which need to transition
        // to Dirty. Pages that qualify are:
        //  - Any contiguous run of non-Dirty pages (committed pages as well as zero page markers).
        //  For the purpose of generating DIRTY requests, both Clean and AwaitingClean pages are
        //  considered equivalent. This is because pages that are in AwaitingClean will need
        //  another acknowledgment from the user pager before they can be made Dirty (the
        //  filesystem might need to reserve additional space for them etc.).
        //  - Any zero intervals are implicit zero pages, i.e. the kernel supplies zero pages when
        //  they are accessed. Since these pages are not supplied by the user pager via
        //  zx_pager_supply_pages, we will need to wait on a DIRTY request before the sparse range
        //  can be replaced by an actual page for writing (the filesystem might need to reserve
        //  additional space).

        // Helpers used in the page list traversal below. Both helpers (and the traversal) update
        // `dirty_len` and `pages_to_dirty_len`, so they are held together in one struct, along
        // with the rest of the state that the page callback updates. This way the page callback
        // captures a single pointer.
        struct DirtyRuns {
            start_offset: u64,
            dirty_len: u64,
            pages_to_dirty_len: u64,
            // This tracks the beginning of an interval that falls in the specified range. Since we
            // might start partway inside an interval, this is initialized to start_offset so that
            // we only consider the portion of the interval inside the range. If we did not start
            // inside an interval, we will end up reinitializing this when we do find an interval
            // start, before this value is used, so it is safe to initialize to start_offset in all
            // cases.
            interval_start_off: u64,
            // This tracks whether we saw an interval start sentinel in the traversal, but have not
            // yet encountered a matching interval end sentinel. Should we end the traversal
            // partway in an interval, we will need to handle the portion of the interval between
            // the interval start and the end of the specified range.
            unmatched_interval_start: bool,
            // Whether the page callback ran. The gap callback tracks `found_gap` separately, as
            // the two callbacks cannot share one `&mut` flag.
            found_page: bool,
        }
        impl DirtyRuns {
            /// Try to add pages in the range [dirty_pages_start, dirty_pages_end) to the run of
            /// dirty pages being tracked. Return codes are the same as those used by
            /// `VmPageList::for_every_page_and_gap_in_range` to continue or terminate traversal.
            #[inline]
            fn accumulate_dirty_pages(
                &mut self,
                dirty_pages_start: u64,
                dirty_pages_end: u64,
            ) -> Status {
                // Bail if we were tracking a non-zero run of pages to be dirtied as we cannot
                // extend pages_to_dirty_len anymore.
                if self.pages_to_dirty_len > 0 {
                    return Status::STOP;
                }
                // Append the page to the dirty range being tracked if it immediately follows it.
                if self.start_offset + self.dirty_len == dirty_pages_start {
                    self.dirty_len += dirty_pages_end - dirty_pages_start;
                    return Status::NEXT;
                }
                // Otherwise we cannot accumulate any more contiguous dirty pages.
                Status::STOP
            }

            /// Try to add pages in the range [to_dirty_start, to_dirty_end) to the run of
            /// to-be-dirtied pages being tracked. Return codes are the same as those used by
            /// `VmPageList::for_every_page_and_gap_in_range` to continue or terminate traversal.
            #[inline]
            fn accumulate_pages_to_dirty(
                &mut self,
                to_dirty_start: u64,
                to_dirty_end: u64,
            ) -> Status {
                // Bail if we were already accumulating a non-zero run of Dirty pages.
                if self.dirty_len > 0 {
                    return Status::STOP;
                }
                // Append the pages to the range being tracked if they immediately follow it.
                if self.start_offset + self.pages_to_dirty_len == to_dirty_start {
                    self.pages_to_dirty_len += to_dirty_end - to_dirty_start;
                    return Status::NEXT;
                }
                // Otherwise we cannot accumulate any more contiguous to-dirty pages.
                Status::STOP
            }
        }
        let mut runs = DirtyRuns {
            start_offset,
            dirty_len: 0,
            pages_to_dirty_len: 0,
            interval_start_off: start_offset,
            unmatched_interval_start: false,
            found_page: false,
        };
        let mut found_gap = false;
        let status = self.page_list_locked(token).for_every_page_and_gap_in_range(
            start_offset,
            end_offset,
            |p, off| {
                runs.found_page = true;
                if p.is_page() {
                    let page = p.page();
                    // SAFETY: `page` is in `self`'s page list in the `OBJECT` state and `token`
                    // proves `self`'s lock is held, serializing all accesses to its object state.
                    unsafe {
                        debug_assert!(Self::is_page_dirty_tracked(page));
                        // VMOs that trap dirty transitions should not have loaned pages.
                        debug_assert!(!page.is_loaned());
                        // Page is already dirty. Try to add it to the dirty run.
                        if Self::is_page_dirty(page) {
                            return runs.accumulate_dirty_pages(off, off + (::page::SIZE as u64));
                        }
                        // If the page is clean, mark it accessed to grant it some protection from
                        // eviction until the pager has a chance to respond to the DIRTY request.
                        if Self::is_page_clean(page) {
                            pmm_page_queues().mark_accessed(page);
                        }
                    }
                } else if p.is_interval_zero() {
                    if p.is_interval_start() || p.is_interval_slot() {
                        runs.unmatched_interval_start = true;
                        runs.interval_start_off = off;
                    }
                    if p.is_interval_end() || p.is_interval_slot() {
                        runs.unmatched_interval_start = false;
                        // We need to commit pages if this is an interval, irrespective of the
                        // dirty state.
                        return runs.accumulate_pages_to_dirty(
                            runs.interval_start_off,
                            off + (::page::SIZE as u64),
                        );
                    }
                    return Status::NEXT;
                }

                // We don't compress pages in pager-backed VMOs.
                debug_assert!(!p.is_reference());
                // Parent content markers do not appear in pager-backed hierarchies.
                debug_assert!(!p.is_parent_content());
                // This is a either a zero page marker (which represents a clean zero page) or a
                // committed page which is not already Dirty. Try to add it to the range of pages
                // to be dirtied.
                // SAFETY: Any page here is in `self`'s page list under `self`'s lock (see above).
                debug_assert!(p.is_marker() || !unsafe { Self::is_page_dirty(p.page()) });
                runs.accumulate_pages_to_dirty(off, off + (::page::SIZE as u64))
            },
            |_start, _end| {
                found_gap = true;
                // We found a gap. End the traversal.
                Status::STOP
            },
        );

        // We don't expect an error from the traversal above. If an incompatible contiguous page or
        // a gap is encountered, we will simply terminate early.
        debug_assert!(status.is_ok());

        // Process the last remaining interval if there is one.
        if runs.unmatched_interval_start {
            core::hint::cold_path();
            runs.accumulate_pages_to_dirty(runs.interval_start_off, end_offset);
        }
        let DirtyRuns { dirty_len, mut pages_to_dirty_len, found_page, .. } = runs;

        // Account for the case where we started and ended in unpopulated slots inside an interval,
        // i.e we did not find either a page or a gap in the traversal. We would not have
        // accumulated any pages in that case.
        if !(found_page || found_gap) {
            core::hint::cold_path();
            debug_assert!(self.page_list_locked(token).is_offset_in_zero_interval(start_offset));
            debug_assert!(
                self.page_list_locked(token)
                    .is_offset_in_zero_interval(end_offset - (::page::SIZE as u64))
            );
            debug_assert!(dirty_len == 0);
            debug_assert!(pages_to_dirty_len == 0);
            // The entire range falls in an interval so it needs a DIRTY request.
            pages_to_dirty_len = end_offset - start_offset;
        }

        // We should either have found dirty pages or pages that need to be dirtied, but not both.
        debug_assert!(dirty_len == 0 || pages_to_dirty_len == 0);
        // Check that dirty_len and pages_to_dirty_len both specify valid ranges.
        debug_assert!(start_offset + dirty_len <= end_offset);
        debug_assert!(pages_to_dirty_len == 0 || start_offset + pages_to_dirty_len <= end_offset);

        // No pages need to transition to Dirty.
        if pages_to_dirty_len == 0 {
            return Ok(dirty_len);
        }

        // Found a contiguous run of pages that need to transition to Dirty. There might be more
        // such pages later in the range, but we will come into this call again for them via
        // another LookupCursor call after the waiting caller is unblocked for this range.

        let mut vmo_debug_info = VmoDebugInfo::default();
        // We have a page source so this cannot be a hidden node, but the VmObjectPaged could have
        // been destroyed. We could be looking up a page via a lookup in a child (slice) after the
        // parent VmObjectPaged has gone away, so paged_ref could be null. Let the page source
        // handle any failures requesting the dirty transition.
        // SAFETY: Per `# Safety`, `token` witnesses ownership of `self`'s own lock, and we only
        // inspect borrowed metadata (`user_id` and `get_name_locked`) without calling
        // `RefPtr::from_ref` or `RefPtr::add_ref`.
        if let Some(paged_ref) = unsafe { self.get_paged_backlink_locked(token) } {
            vmo_debug_info.vmo_id = paged_ref.vmo().user_id();
            // SAFETY: `paged_ref` is `self`'s paged backlink so it shares `self`'s object lock,
            // which `token` witnesses.
            vmo_debug_info.vmo_name = unsafe { paged_ref.vmo().get_name_locked(token) }.truncated();
        }
        let status = page_source.request_dirty_transition(
            page_request.get(),
            start_offset,
            pages_to_dirty_len,
            vmo_debug_info,
        );
        // The page source will never succeed synchronously.
        debug_assert!(status.is_err());
        status.map(|()| dirty_len)
    }

    /// Helper to invalidate any READ requests in the specified range by spuriously resolving them.
    pub(super) fn invalidate_read_requests_locked(
        &self,
        token: &LockToken<'_, VmCowPagesLockClass>,
        offset: u64,
        len: u64,
    ) {
        debug_assert!(self.lock_is_held());
        debug_assert!(::page::is_page_rounded(offset as usize));
        debug_assert!(::page::is_page_rounded(len as usize));
        debug_assert!(::range_check::in_range_max(offset, len, self.size_locked(token)));

        let page_source =
            self.page_source().expect("invalidate_read_requests_locked requires a page source");

        let start = offset;
        let end = offset + len;

        let status = self.page_list_locked(token).for_every_page_and_gap_in_range(
            start,
            end,
            |_p, _off| Status::NEXT,
            |gap_start, gap_end| {
                page_source.on_pages_supplied(gap_start, gap_end - gap_start);
                Status::NEXT
            },
        );
        debug_assert!(status.is_ok());
    }

    /// Helper to invalidate any DIRTY requests in the specified range by spuriously resolving them.
    pub(super) fn invalidate_dirty_requests_locked(
        &self,
        token: &LockToken<'_, VmCowPagesLockClass>,
        offset: u64,
        len: u64,
    ) {
        debug_assert!(self.lock_is_held());
        debug_assert!(::page::is_page_rounded(offset as usize));
        debug_assert!(::page::is_page_rounded(len as usize));
        debug_assert!(::range_check::in_range_max(offset, len, self.size_locked(token)));

        debug_assert!(self.page_source_type() == PageSourceType::UserPager);
        let page_source =
            self.page_source().expect("invalidate_dirty_requests_locked requires a page source");
        debug_assert!(page_source.should_trap_dirty_transitions());

        let start = offset;
        let end = offset + len;

        let status = self.page_list_locked(token).for_every_page_and_contiguous_run_in_range(
            start,
            end,
            #[inline(always)]
            |p, _off| {
                // A marker is a clean zero page and might have an outstanding DIRTY request.
                if p.is_marker() {
                    return true;
                }
                // An interval is an uncommitted zero page and might have an outstanding DIRTY
                // request irrespective of dirty state.
                if p.is_interval_zero() {
                    return true;
                }
                // Although a reference is implied to be clean, VMO backed by a page source should
                // never have references.
                debug_assert!(!p.is_reference());
                // Not parent content in pager-backed VMOs.
                debug_assert!(!p.is_parent_content());

                let page = p.page();
                // SAFETY: `page` is in `self`'s page list (`OBJECT` state) and `token` proves
                // `self`'s lock is held.
                debug_assert!(unsafe { Self::is_page_dirty_tracked(page) });

                // A page that is not Dirty already might have an outstanding DIRTY request.
                // SAFETY: As above.
                !unsafe { Self::is_page_dirty(page) }
            },
            |_p, _off| {
                // Nothing to update for the page as we're not actually marking it Dirty.
                Status::NEXT
            },
            |start, end, _unused| {
                // Resolve any DIRTY requests in this contiguous range.
                page_source.on_pages_dirtied(start, end - start);
                Status::NEXT
            },
        );
        // We don't expect an error from the traversal.
        debug_assert!(status.is_ok());

        // Now resolve DIRTY requests for any gaps. After request generation, pages could either
        // have been evicted, or zero intervals written back, leading to gaps. So it is possible
        // for gaps to have outstanding DIRTY requests.
        let status = self.page_list_locked(token).for_every_page_and_gap_in_range(
            start,
            end,
            |_p, _off| {
                // Nothing to do for pages. We already handled them above.
                Status::NEXT
            },
            |gap_start, gap_end| {
                // Resolve any DIRTY requests in this gap.
                page_source.on_pages_dirtied(gap_start, gap_end - gap_start);
                Status::NEXT
            },
        );
        // We don't expect an error from the traversal.
        debug_assert!(status.is_ok());
    }

    /// See `VmObjectInterface::fail_page_requests`.
    ///
    /// This is a transient operation used only to fail currently outstanding page requests. It
    /// does not alter the state of the VMO, or any pages that might have already been populated
    /// within the specified range.
    ///
    /// If certain pages in this range are populated, we must have done so via a previous
    /// `supply_pages` call that succeeded. So it might be fine for clients to continue accessing
    /// them, despite the larger range having failed.
    pub fn fail_page_requests_locked(
        &self,
        token: &LockToken<'_, VmCowPagesLockClass>,
        range: VmCowRange,
        error_status: Status,
    ) -> Result<(), Status> {
        // TODO(rashaeqbal): If we support a more permanent failure mode in the future, we will
        // need to free populated pages in the specified range, and possibly detach the VMO from
        // the page source.
        self.assert_canary();

        debug_assert!(range.is_page_aligned());

        let page_source =
            self.page_source().expect("fail_page_requests_locked requires a page source");

        if !PageSource::is_valid_internal_failure_code(error_status) {
            core::hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }

        if !range.is_bounded_by(self.size_locked(token)) {
            core::hint::cold_path();
            return Err(Status::OUT_OF_RANGE);
        }

        if page_source.is_detached() {
            core::hint::cold_path();
            return Err(Status::BAD_STATE);
        }

        page_source.on_pages_failed(range.offset, range.len, error_status);
        Ok(())
    }

    /// See `VmObjectInterface::writeback_begin`.
    ///
    /// # Safety
    ///
    /// The caller must ensure `token` witnesses ownership of `self`'s own `VmCowPages` lock.
    pub unsafe fn writeback_begin_locked(
        &self,
        token: &mut LockToken<'_, VmCowPagesLockClass>,
        range: VmCowRange,
        is_zero_range: bool,
    ) -> Result<(), Status> {
        self.assert_canary();

        debug_assert!(range.is_page_aligned());

        assert!(self.page_source().is_some());

        if !range.is_bounded_by(self.size_locked(token)) {
            core::hint::cold_path();
            return Err(Status::OUT_OF_RANGE);
        }

        if self.page_source_type() != PageSourceType::UserPager {
            core::hint::cold_path();
            return Err(Status::NOT_SUPPORTED);
        }

        let start_offset = range.offset;
        let end_offset = range.end();
        // We only need to consider transitioning committed pages if the caller has specified that
        // this is not a zero range. For a zero range, we cannot start cleaning any pages because
        // the caller has expressed intent to write back zeros in this range; any pages we clean
        // might get evicted and incorrectly supplied again as zero pages, leading to data loss.
        //
        // When querying dirty ranges, zero page intervals are indicated as dirty zero ranges. So
        // it's perfectly reasonable for the user pager to write back these zero ranges efficiently
        // without having to read the actual contents of the range, which would read zeroes anyway.
        // There can exist a race however, where the user pager has just discovered a dirty zero
        // range, and before it starts writing it out, an actual page gets dirtied in that range.
        // Consider the following example that demonstrates the race:
        //  1. The zero interval [5, 10) is indicated as a dirty zero range when the user pager
        //  queries dirty ranges.
        //  2. A write comes in for page 7 and it is marked Dirty. The interval is split up into
        //  two: [5, 7) and [8, 10).
        //  3. The user pager prepares to write the range [5, 10) with `writeback_begin_locked`.
        //  4. Both the intervals as well as page 7 are marked AwaitingClean.
        //  5. The user pager still thinks that [5, 10) is zero and writes back zeroes for the
        //  range.
        //  6. The user pager does a `writeback_end_locked` on [5, 10), and page 7 gets marked
        //  Clean.
        //  7. At some point in the future, page 7 gets evicted. The data on page 7 (which was
        //  prematurely marked Clean) is now lost.
        //
        // This race occurred because there was a mismatch between what the user pager and the
        // kernel think the contents of the range being written back are. The user pager intended
        // to mark only zero ranges clean, not actual pages. The is_zero_range flag captures this
        // intent, so that the kernel does not incorrectly clean actual committed pages. Committed
        // dirty pages will be returned as actual dirty pages (not dirty zero ranges) on a
        // subsequent call to query dirty ranges, and can be cleaned then.

        // The start sentinel of the dirty interval currently being tracked, and its offset. Held
        // as the raw slot pointer handed out by the traversal rather than a `VmPageOrMarkerRef`
        // because it outlives the callback that received it.
        let mut interval_start: Option<(NonNull<VmPageOrMarker>, u64)> = None;
        // The traversal goes through the raw page list pointer, so that no `&mut VmPageList` is
        // live while the callback uses `token`.
        let page_list = self.page_list_locked_ptr(token);
        // Capture the `Copy` state by value and the interval tracker by `&mut`, so that the
        // closure does not reload constants through pointers on every page.
        let per_page = {
            let interval_start = &mut interval_start;
            let token = &*token;
            move |slot: NonNull<VmPageOrMarker>, off: u64| {
                // SAFETY: By the `# Safety-usable invariant` of
                // `VmPageList::for_every_page_in_range_raw`, `slot` is non-null, aligned and points
                // to a live, initialized slot of `self`'s page list, and the traversal holds no
                // reference to it. It is only read through `p`, and nothing writes to it while `p`
                // is in use: the only other page list pointer kept here, `interval_start`, is not
                // written through until after the last use of `p` (see below).
                let p = unsafe { slot.as_ref() };
                // VMOs with a page source should never have references.
                debug_assert!(!p.is_reference());
                if p.is_page() {
                    // If the caller indicates that they're only cleaning zero pages, any committed
                    // pages need to be left dirty. This is checked first as it does not need the
                    // page to be looked up.
                    if is_zero_range {
                        return Status::NEXT;
                    }
                    let page = p.page();
                    // If the page is pinned we have to leave it Dirty in case it is still being
                    // written to via DMA. The VM system will be unaware of these writes, and so we
                    // choose to be conservative here and might end up with pinned pages being left
                    // dirty for longer, until a writeback is attempted after the unpin.
                    // SAFETY: `page` is in `self`'s page list in the `OBJECT` state, and per
                    // `# Safety` `token` is for `self`'s lock, so that lock is held and serializes
                    // all accesses to the page's object state.
                    if unsafe { page.get_pin_count() } > 0 {
                        return Status::NEXT;
                    }
                    // Transition pages from Dirty to AwaitingClean.
                    // SAFETY: See above.
                    if unsafe { Self::is_page_dirty(page) } {
                        // SAFETY: See above; the page is already in `self`'s page list.
                        unsafe {
                            self.update_dirty_state_locked(
                                token,
                                page,
                                off,
                                DirtyState::AwaitingClean,
                                /*is_pending_add=*/ false,
                            );
                        }
                    }
                    // The page is not Dirty at this point: either it was not, or it has just been
                    // transitioned.
                    // SAFETY: See above.
                    debug_assert!(!unsafe { Self::is_page_dirty(page) });
                    return Status::NEXT;
                }
                // Transition dirty zero intervals to AwaitingClean.
                if p.is_interval_zero() {
                    if !p.is_zero_interval_dirty() {
                        // The only other state we support is Untracked.
                        debug_assert!(p.is_zero_interval_untracked());
                        return Status::NEXT;
                    }
                    if p.is_interval_start() || p.is_interval_slot() {
                        // Start tracking a dirty interval. It will only transition once the end is
                        // encountered.
                        debug_assert!(interval_start.is_none());
                        *interval_start = Some((slot, off));
                    }
                    if p.is_interval_end() || p.is_interval_slot() {
                        // Now that we've encountered the end, the entire interval can be
                        // transitioned to AwaitingClean. This is done by setting the
                        // `zero_interval_awaiting_clean_length` of the start sentinel.
                        // TODO: If the writeback began partway into the interval, try to coalesce
                        // the start's awaiting clean length with the range being cleaned here if it
                        // immediately follows.
                        // Taking the start also resets it so we can track a new one later.
                        if let Some((mut start, start_off)) = interval_start.take() {
                            // Set the new AwaitingClean length to the max of the old value and the
                            // new one. See comments in writeback_end_locked for an explanation.
                            // SAFETY: `start` is a slot pointer handed out by this traversal (to
                            // an earlier callback, or to this one for an interval slot). The
                            // traversal frees no nodes, so the slot is live, and nothing else
                            // accesses it: the traversal holds no reference to it, and `p`, which
                            // for an interval slot refers to the same slot, is not used again.
                            let start = unsafe { start.as_mut() };
                            let old_len = start.zero_interval_awaiting_clean_length();
                            start.set_zero_interval_awaiting_clean_length(cmp::max(
                                off - start_off + (::page::SIZE as u64),
                                old_len,
                            ));
                        }
                    }
                    return Status::NEXT;
                }
                // This was a marker (which is already clean).
                debug_assert!(p.is_marker());
                Status::NEXT
            }
        };
        // SAFETY: Contract of `for_every_page_in_range_raw`: `page_list` points to `self`'s page
        // list, whose lock is held per `# Safety`, so it is valid and no other thread accesses it.
        // It comes from the `KCell`'s `UnsafeCell`, not from a `&VmPageList` or `&mut VmPageList`,
        // and no reference into the list is live across the call: the caller has none from a token
        // accessor, as `token` is borrowed mutably, and `interval_start` keeps raw slot pointers.
        // `per_page` reaches the list only through slot pointers the traversal handed it (the
        // current one, and the one kept in `interval_start`), and reaches `token` only via
        // `update_dirty_state_locked`, which per its `# Safety-usable invariant` does not access
        // the page list, so it inserts or erases no node. Its only write is to a slot that the
        // traversal has already handed to it (in an earlier call, or in the current one for an
        // interval slot) and does not read again. The references it makes to slots (`p`, and the
        // one to the start sentinel of an interval) are locals that end before it returns.
        let status = unsafe {
            VmPageList::for_every_page_in_range_raw(page_list, start_offset, end_offset, per_page)
        };
        // We don't expect a failure from the traversal.
        debug_assert!(status.is_ok());

        // Process the last partial interval.
        if let Some((mut start, start_off)) = interval_start {
            // SAFETY: `start` is a slot pointer handed out by the traversal above, which freed no
            // nodes, and nothing has touched the page list since it returned, so the slot is live
            // and no reference to it exists.
            let start = unsafe { start.as_mut() };
            debug_assert!(start.is_interval_start());
            let old_len = start.zero_interval_awaiting_clean_length();
            start
                .set_zero_interval_awaiting_clean_length(cmp::max(end_offset - start_off, old_len));
        }

        // Set any mappings for this range to read-only, so that a permission fault is triggered
        // the next time the page is written to in order for us to track it as dirty. This might
        // cover more pages than the Dirty pages found in the page list traversal above, but we
        // choose to do this once for the entire range instead of per page; pages in the
        // AwaitingClean and Clean states will already have their write permission removed, so this
        // is a no-op for them.
        let range_update = VmCowRange::new(start_offset, end_offset - start_offset);
        // SAFETY: Per `# Safety`, `token` witnesses ownership of `self`'s own lock.
        unsafe {
            self.range_change_update_locked(token, range_update, RangeChangeOp::RemoveWrite, None);
        }
        // No range change needs to be processed for the children since children, by virtue of
        // being copy-on-write, cannot have a writable mapping.

        self.continuous_attribution_validation_assert(token);
        Ok(())
    }

    /// See `VmObjectInterface::writeback_end`.
    ///
    /// # Safety
    ///
    /// The caller must ensure `token` witnesses ownership of `self`'s own `VmCowPages` lock.
    pub unsafe fn writeback_end_locked(
        &self,
        token: &mut LockToken<'_, VmCowPagesLockClass>,
        range: VmCowRange,
    ) -> Result<(), Status> {
        self.assert_canary();

        debug_assert!(range.is_page_aligned());

        assert!(self.page_source().is_some());

        if !range.is_bounded_by(self.size_locked(token)) {
            core::hint::cold_path();
            return Err(Status::OUT_OF_RANGE);
        }

        if self.page_source_type() != PageSourceType::UserPager {
            core::hint::cold_path();
            return Err(Status::NOT_SUPPORTED);
        }

        let start_offset = range.offset;
        let end_offset = range.end();

        // This tracks the end offset until which all zero intervals can be marked clean. This is a
        // running counter that is maintained across multiple zero intervals. Each time we
        // encounter a new interval start, we take the max of the existing value and the
        // `zero_interval_awaiting_clean_length` of the new interval. This is because when zero
        // intervals are truncated at the end or split, their awaiting clean length does not get
        // updated, even if it's larger than the current interval length. This is an optimization
        // to avoid having to potentially walk to another node to find the relevant start to
        // update. The reason it is safe to leave the awaiting clean length unchanged is that it
        // should be possible to apply it to any new zero intervals that get added later beyond the
        // truncated interval. The user pager has indicated its intent to write a range as zeros,
        // so until the point that it actually completes the writeback, it doesn't matter if zero
        // intervals are removed and re-added, as long as they fall in the range that was initially
        // indicated as being written back as zeros.
        let mut interval_awaiting_clean_end: u64 = 0;

        // Mark any AwaitingClean pages Clean. Remove AwaitingClean intervals that can be fully
        // cleaned, otherwise clip the interval start removing the part that has been cleaned. Any
        // intervals are handled outside the for_every_page_in_range callback in the main loop body
        // to allow for safely modifying the page_list.
        let mut remove_start = start_offset;
        while remove_start < end_offset {
            let mut interval_offset = u64::MAX;
            {
                // The walk only reads the page list: `update_dirty_state_locked` changes a
                // page's dirty state and page queue, not its slot.
                let shared_token: &LockToken<'_, _> = token;
                let page_list = self.page_list_locked(shared_token);
                let _ = page_list.for_every_page_in_range(remove_start, end_offset, |p, off| {
                    // VMOs with a page source should never have references.
                    debug_assert!(!p.is_reference());
                    if p.is_page() {
                        let page = p.page();
                        // Transition pages from AwaitingClean to Clean.
                        // SAFETY: `page` is in `self`'s page list in the `OBJECT` state, and per
                        // `# Safety` the token that `shared_token` reborrows is for `self`'s
                        // lock, so that lock is held and serializes all accesses to the page's
                        // object state.
                        if unsafe { Self::is_page_awaiting_clean(page) } {
                            // SAFETY: See above; the page is already in `self`'s page list.
                            unsafe {
                                self.update_dirty_state_locked(
                                    shared_token,
                                    page,
                                    off,
                                    DirtyState::Clean,
                                    /*is_pending_add=*/ false,
                                );
                            }
                        }
                        // The page is not AwaitingClean at this point: either it was not, or it
                        // has just been transitioned.
                        // SAFETY: See above.
                        debug_assert!(!unsafe { Self::is_page_awaiting_clean(page) });
                        return Status::NEXT;
                    }
                    // Exit out to handle any zero intervals.
                    if p.is_interval_zero() {
                        if !p.is_zero_interval_dirty() {
                            // The only other state we support is Untracked.
                            debug_assert!(p.is_zero_interval_untracked());
                            return Status::NEXT;
                        }
                        // If we see an end interval then we have started processing somewhere
                        // inside a zero interval. In this case there's nothing for us to do.
                        if p.is_interval_end() {
                            return Status::NEXT;
                        }
                        interval_offset = off;
                        return Status::STOP;
                    }
                    // This was a marker (which is already clean).
                    debug_assert!(p.is_marker());
                    Status::NEXT
                });
            }
            // If no interval found then we are done.
            if interval_offset >= end_offset {
                break;
            }
            let page_list = self.page_list_locked(token);
            let interval = page_list
                .lookup(interval_offset)
                .expect("interval sentinel found by the traversal above");
            debug_assert!(
                interval.is_interval_zero()
                    && interval.is_zero_interval_dirty()
                    && !interval.is_interval_end()
            );
            // First determine where this interval ends, which includes where we would resume
            // iteration from.
            let mut interval_end = interval_offset;
            if interval.is_interval_start() {
                let _ = page_list.for_every_page_in_range(
                    interval_offset + (::page::SIZE as u64),
                    VmPageList::MAX_SIZE,
                    |slot, offset| {
                        debug_assert!(slot.is_interval_end());
                        interval_end = offset;
                        Status::STOP
                    },
                );
                debug_assert!(interval_end > interval_offset);
            }
            remove_start = interval_end + (::page::SIZE as u64);

            // See if we can advance interval_awaiting_clean_end to include the
            // `zero_interval_awaiting_clean_length` of this interval.
            interval_awaiting_clean_end = cmp::max(
                interval_awaiting_clean_end,
                interval_offset + interval.zero_interval_awaiting_clean_length(),
            );

            // Handle interval slots separately for simplicity.
            if interval.is_interval_slot() {
                if interval_offset < interval_awaiting_clean_end {
                    self.page_list_locked_mut(token).remove_content(interval_offset);
                }
                continue;
            }
            debug_assert!(interval.is_interval_start());

            if interval_end < end_offset && interval_awaiting_clean_end > interval_end {
                // The entire interval is clean (and within the range of our operation), so can
                // remove it.
                let page_list = self.page_list_locked_mut(token);
                page_list.remove_content(interval_offset);
                page_list.remove_content(interval_end);
            } else {
                // The entire interval cannot be marked clean. Move forward the start by awaiting
                // clean length, which will also set the `zero_interval_awaiting_clean_length` for
                // the resulting interval.
                let clean_length =
                    cmp::min(interval_awaiting_clean_end, end_offset) - interval_offset;
                // Ignore any errors. Cleaning is best effort. If this fails, the interval will
                // remain as is and get retried on another writeback attempt.
                let _ = self
                    .page_list_locked_mut(token)
                    .clip_interval_start(interval_offset, clean_length);
            }
        }

        self.continuous_attribution_validation_assert(token);
        Ok(())
    }

    /// Detaches the page source and removes all pages except those that are pinned or
    /// dirty-tracked and not Clean.
    pub fn detach_source(&self) {
        self.assert_canary();

        stack_pin_init!(let deferred = DeferredOps::new(self));
        #[rustfmt::skip]
        ksync::lock!(let mut guard = self
            .lock_ref()
            .lock_policy_with::<CriticalMutexOrderedPolicy>(self.lock_order() as usize));
        let token = guard.as_mut().token_mut();

        let page_source = self.page_source().expect("detach_source requires a page source");
        page_source.detach();

        // We would like to remove all committed pages so that all future page faults on this VMO
        // and its clones can fail in a deterministic manner. However, if the page source is a
        // userpager, we need to hold on to un-Clean (Dirty and AwaitingClean pages) so that they
        // can be written back by the page source. If the page source is not a userpager, its pages
        // will not be dirty tracked to begin with i.e. their dirty state will be Untracked, so we
        // will end up removing all pages.

        // We should only be removing pages from the root VMO.
        debug_assert!(!self.has_parent_locked(token));

        // Even though we might end up removing only a subset of the pages, unmap them all at once
        // as an optimization. Only the userpager is expected to access (dirty) pages beyond this
        // point, in order to write back their contents, where the cost of the writeback is
        // presumably much larger than page faults to update hardware page table mappings for
        // resident pages.
        let size = self.size_locked(token);
        // SAFETY: `guard` holds `self`'s own lock, and `deferred` was constructed for `self`.
        unsafe {
            self.range_change_update_locked(
                token,
                VmCowRange::new(0, size),
                RangeChangeOp::Unmap,
                Some(deferred.as_mut()),
            );
        }

        let mut populated_slots_removed: u32 = 0;
        {
            let freed_list = deferred.as_mut().freed_list(self);
            let mut page_remover = BatchPQRemove::new(freed_list);

            // Remove all clean (or untracked) pages.
            // TODO(rashaeqbal): Pages that linger after this will be written back and marked clean
            // at some point, and will age through the pager-backed queues and eventually get
            // evicted. We could adopt an eager approach instead, and decommit those pages as soon
            // as they get marked clean. If we do that, we could also extend the eager approach to
            // supply_pages, where pages get decommitted on supply, i.e. the supply is a no-op.
            let _ = self.page_list_locked_mut(token).remove_pages(0, size, |p, _off| {
                // A marker is a clean zero page. Replace it with an empty slot.
                if p.is_marker() {
                    *p = VmPageOrMarker::empty();
                    return Status::NEXT;
                }

                // Zero intervals are dirty so they cannot be removed.
                if p.is_interval_zero() {
                    // TODO: Remove clean intervals once they are supported.
                    debug_assert!(!p.is_zero_interval_clean());
                    return Status::NEXT;
                }

                // VMOs with a page source cannot have references.
                debug_assert!(p.is_page());
                let page = p.page();

                // We cannot remove the page if it is dirty-tracked but not clean.
                // SAFETY: `page` is in `self`'s page list in the `OBJECT` state and the lock is
                // held by `guard`, serializing all accesses to its object state.
                if unsafe { Self::is_page_dirty_tracked(page) && !Self::is_page_clean(page) } {
                    // SAFETY: See above.
                    debug_assert!(!unsafe { page.is_loaned() });
                    return Status::NEXT;
                }

                // We cannot remove the page if it's pinned.
                // SAFETY: See above.
                if unsafe { page.get_pin_count() } > 0 {
                    return Status::NEXT;
                }

                // SAFETY: `page` is released from a populated slot of `self`'s page list under
                // `self`'s lock, so it is owned by `self` and present in the page queues.
                unsafe { page_remover.push(p.release_page()) };
                populated_slots_removed += 1;
                Status::NEXT
            });

            page_remover.flush();
        }
        if populated_slots_removed > 0 {
            self.continuous_attribution_tracker_locked_mut(token)
                .decrement(populated_slots_removed);
        }
    }

    /// Preprocesses a [`VmPageSpliceList`] for supply by converting any compressed references in
    /// `pages` into real pages when `self` has a page source.
    ///
    /// If there is a page source, references are converted to pages. When allocating pages from
    /// references, `Status::SHOULD_WAIT` can be returned which is managed by this function.
    /// TODO(sagebarreda): handle `initialize_vm_page` from `PhysicalPageProvider` here.
    ///
    /// # Safety
    ///
    /// * Any compressed reference in `pages` must be a valid, live reference belonging to the PMM's
    ///   `VmCompression` instance, must not be the compressor's temporary reference, and must be
    ///   owned by its one slot of `pages`: it must not be in another slot or in the page list of a
    ///   `VmCowPages`.
    /// * The caller must be in ordinary blocking thread context with no chain-lock transaction
    ///   active (and no locks held if `self` has a page source).
    ///
    /// # Safety-usable invariant
    ///
    /// On `Ok(())`, if `self` has a page source, `pages` holds no compressed references. On any
    /// return, each page put in `pages` in place of a reference is a freshly initialized
    /// `OBJECT`-state page in no page queue or list, owned by its one slot of `pages`.
    pub(in crate::vm) unsafe fn process_pages_for_supply(
        &self,
        mut pages: Pin<&mut VmPageSpliceList>,
    ) -> Result<(), Status> {
        // With a page source only actual pages are supported, so convert references to real pages.
        if self.page_source().is_some() {
            debug_assert!(self.page_source_type() == PageSourceType::UserPager);
            // A `Cell` because the closure given to `mutate_pages` updates it and the same call
            // reads it as the position to start from.
            let processed = Cell::new(0u64);
            let mut page_request = AnonymousPageRequest::new();

            let status = loop {
                let status = pages.as_mut().mutate_pages(
                    |slot, offset| {
                        if slot.is_reference() {
                            // SAFETY: Per `# Safety`, `slot` in `pages` holds a valid,
                            // non-temporary compressed reference of the PMM's `VmCompression`
                            // instance, not in any `VmCowPages` page list, and the caller is in
                            // ordinary blocking thread context with no chain-lock transaction
                            // active.
                            if let Err(status) = unsafe {
                                self.make_page_from_reference(slot, Some(&mut page_request))
                            } {
                                core::hint::cold_path();
                                if status == Status::SHOULD_WAIT
                                    && let Err(wait_status) = page_request.allocate(true)
                                {
                                    return wait_status;
                                }
                                return status;
                            }
                        }
                        processed.set(offset + (::page::SIZE as u64));
                        Status::NEXT
                    },
                    processed.get(),
                );
                if status != Err(Status::SHOULD_WAIT) {
                    break status;
                }
            };

            debug_assert!(status != Err(Status::SHOULD_WAIT));
            return status;
        }

        // No errors encountered, range is processed.
        Ok(())
    }

    /// Supplies `pages` into `range` of `self`; see `VmObjectInterface::supply_pages`.
    ///
    /// Should never return `Err(Status::SHOULD_WAIT)`, waiting on page requests is managed by
    /// [`Self::process_pages_for_supply`].
    ///
    /// May walk and acquire the lock of each ancestor of `self` in turn
    /// (`find_initial_page_content_locked`, `release_owned_pages_range_locked`), so callers must
    /// uphold the locking rules of [`LockedPtr::acquire_raw`].
    ///
    /// # Safety
    ///
    /// * `token` must witness ownership of `self`'s own `VmCowPages` lock.
    /// * `self` must not be a hidden node.
    /// * `range` must be page-aligned.
    /// * `pages` must be finalized, at position 0, and of length `range.len`. Its entries are
    ///   written at their offset from `range.offset`, while the bounds and pin checks here cover
    ///   only `range`.
    /// * `deferred` must have been constructed for `self`.
    /// * Each page and each compressed reference in `pages` must be owned by its one slot of
    ///   `pages`: it must not be in another slot, in the page list of a `VmCowPages`, or in any
    ///   page queue or other list.
    /// * If `options == SupplyOptions::PhysicalPageProvider`, `self` must not be user-pager backed,
    ///   every entry in `pages` must be a valid `VmPage` in the `ALLOC` state that belongs to
    ///   `self` and is not loaned, and `self` must have been `LifeCycle::Alive` when `deferred` was
    ///   constructed. A page that cannot be inserted is freed through `deferred` when that is
    ///   dropped, for a contiguous `self` to its page source, whose `paged_vmo_lock` `deferred`
    ///   holds only if `self` was alive when it was constructed.
    /// * Otherwise, `self` must not be contiguous, and every page in `pages` must be a valid
    ///   `VmPage` in the `OBJECT` state (`initialize_vm_page` has run) that meets the contract of
    ///   [`Self::free_page`], which frees a page that cannot be inserted. Every reference in
    ///   `pages` must be a valid compressed reference that belongs to `pmm::node()`'s
    ///   `VmCompression` instance and is not the compressor's temporary reference.
    /// * If `self` has a page source, `pages` must hold no reference at all (see
    ///   [`Self::process_pages_for_supply`]). That is only `debug_assert!`ed.
    /// * No reference into `self.page_list` may be live across the call, and this must not be
    ///   called from a callback of a raw traversal of `self.page_list` (see
    ///   [`Self::begin_add_page_locked`]).
    pub(in crate::vm) unsafe fn supply_pages_locked(
        &self,
        token: &mut LockToken<'_, VmCowPagesLockClass>,
        range: VmCowRange,
        mut pages: Pin<&mut VmPageSpliceList>,
        options: SupplyOptions,
        mut deferred: Pin<&mut DeferredOps<'_>>,
    ) -> Result<(), Status> {
        self.assert_canary();
        debug_assert!(self.lock_is_held());
        debug_assert!(!self.is_hidden());

        debug_assert!(range.is_page_aligned());
        assert!(options != SupplyOptions::PagerSupply || self.page_source().is_some());

        if !range.is_bounded_by(self.size_locked(token)) {
            core::hint::cold_path();
            return Err(Status::OUT_OF_RANGE);
        }

        if options == SupplyOptions::TransferData {
            if self.page_source().is_some() {
                core::hint::cold_path();
                return Err(Status::NOT_SUPPORTED);
            }
            if self.any_pages_pinned_locked(token, range.offset, range.len as usize) {
                core::hint::cold_path();
                return Err(Status::BAD_STATE);
            }
            // SAFETY: Per `# Safety`, `token` witnesses ownership of `self`'s own lock, and we only
            // read the mapping cache policy without calling `RefPtr::from_ref` or
            // `RefPtr::add_ref`.
            if let Some(paged) = unsafe { self.get_paged_backlink_locked(token) }
                // SAFETY: `paged` is `self`'s paged backlink so it shares `self`'s object lock,
                // which `token` witnesses.
                && unsafe { paged.vmo().get_mapping_cache_policy_locked(token) }
                    != ARCH_MMU_FLAG_CACHED
            {
                core::hint::cold_path();
                return Err(Status::BAD_STATE);
            }
            // Unmap the destination range upfront before overwriting slots or releasing hidden
            // ancestor share counts. Otherwise a sibling observing a decremented share_count could
            // free or mutate a physical page while this node still has live hardware mappings to
            // it.
            // SAFETY: Per `# Safety`, `token` witnesses ownership of `self`'s own lock, `range` is
            // page-aligned per `# Safety`, and `any_pages_pinned_locked` above returned false so no
            // kernel-mapped pages exist in `range`. Per `# Safety`, `deferred` was constructed
            // for `self`.
            unsafe {
                self.range_change_update_locked(
                    token,
                    range,
                    RangeChangeOp::Unmap,
                    Some(deferred.as_mut()),
                );
            }
        } else if options == SupplyOptions::PagerSupply {
            // SAFETY: Per `# Safety`, `token` witnesses ownership of `self`'s own lock, and we only
            // read the mapping cache policy without calling `RefPtr::from_ref` or
            // `RefPtr::add_ref`.
            debug_assert!(unsafe { self.get_paged_backlink_locked(token) }.is_none_or(|paged| {
                // SAFETY: `paged` is `self`'s paged backlink so it shares `self`'s object lock,
                // which `token` witnesses.
                let cache_policy = unsafe { paged.vmo().get_mapping_cache_policy_locked(token) };
                cache_policy == ARCH_MMU_FLAG_CACHED
            }));
        }

        if let Some(ps) = self.page_source()
            && ps.is_detached()
        {
            core::hint::cold_path();
            return Err(Status::BAD_STATE);
        }

        let overwrite_policy = if options == SupplyOptions::TransferData {
            CanOverwriteSlot::PageOrRef
        } else {
            CanOverwriteSlot::Empty
        };

        let start = range.offset;
        let end = range.end();

        // [new_pages_start, new_pages_start + new_pages_len) tracks the current run of
        // consecutive new pages added to this vmo.
        //
        // Bundled into a single struct of `Cell`s so `handle_gap`, the callback given to
        // `remove_pages_and_iterate_gaps`, and the outlined `handle_add_page_error` helper can
        // share them through one pointer.
        struct SupplyCounters {
            new_pages_start: Cell<u64>,
            new_pages_len: Cell<u64>,
            supplied_pages_len: Cell<u64>,
        }
        let counters = SupplyCounters {
            new_pages_start: Cell::new(start),
            new_pages_len: Cell::new(0),
            supplied_pages_len: Cell::new(0),
        };

        let initial_list_position = pages.position();
        debug_assert_eq!(initial_list_position, 0);

        // With a page source `compression` is not used: `TransferData` was rejected above, so no
        // content is overwritten, and `self` is the root, so there is no ancestor content to
        // release.
        let compression =
            if self.page_source().is_none() { pmm::node().get_page_compression() } else { None };

        let handle_add_page_result = |token: &LockToken<'_, VmCowPagesLockClass>,
                                      deferred: Pin<&mut DeferredOps<'_>>,
                                      mut old_page: VmPageOrMarker,
                                      offset: u64| {
            debug_assert!(
                !old_page.is_empty()
                    || (!self.node_has_parent_content_markers()
                        && self.is_parent_hidden_locked(token))
            );
            if old_page.is_page() {
                let page = old_page.release_page();
                // SAFETY: `page` was just released from `self.page_list` under `self.lock()` and
                // was in the page queues.
                unsafe { pmm_page_queues().remove(page) };
                // SAFETY: `page` is an `OBJECT`-state page removed from `self.page_list` and the
                // page queues above. It is exclusively owned (`!self.is_hidden()` per `# Safety`),
                // unpinned (`TransferData` checked `any_pages_pinned_locked` over `range`, and per
                // `# Safety` `pages` has length `range.len`), and non-loaned (`TransferData`
                // rejected `page_source().is_some()`). Per `# Safety`, `deferred` was constructed
                // for `self`.
                let list = unsafe { deferred.freed_list(self).list() };
                // SAFETY: `page` was just removed from the page queues above, so it is not in any
                // list.
                unsafe { list.push_back_raw(page.as_non_null()) };
            } else if old_page.is_reference() {
                let compression =
                    compression.expect("reference cannot exist without page compression");
                // SAFETY: The reference was just taken out of `self.page_list` under the lock of
                // `self`, so it is a valid reference of `pmm::node()`'s `VmCompression`, which
                // `compression` is, it is owned here and it is not used again; if it is the
                // temporary reference, `self` is the VMO that owns it.
                unsafe { compression.free(old_page.release_reference()) };
            } else if old_page.is_parent_content() || old_page.is_empty() {
                // If we freed a parent_content_marker, the share count on the initial content
                // should be decremented as we can no longer see it. Note that the marker may be
                // spurious (see the comment on `tree_has_parent_content_markers`), in which case
                // there is no initial content.
                //
                // If we have supplied a page into an empty slot, check if there is content in our
                // ancestor chain that we will no longer see. If we find one, decrement the share
                // count.
                debug_assert!(
                    !old_page.is_parent_content() || self.node_has_parent_content_markers()
                );
                // SAFETY: `lookup_info.cursor` is only used via `current_ptr()`, which is passed
                // to `decrement_cow_content_share_count` (mutating `owner`'s page list only after
                // its last use of the pointer) and never used again. Per `# Safety`, the ancestor
                // lock-acquisition preconditions hold.
                let lookup_init = unsafe { self.find_initial_page_content_locked(token, offset) };
                ksync::lock!(let lookup_info = lookup_init);
                if let Some(content_ptr) = lookup_info.cursor.current_ptr()
                    && {
                        // SAFETY: `content_ptr` points to the live slot at
                        // `lookup_info.owner_offset` in the locked owner's page list, with no live
                        // `&mut` to it.
                        let content = unsafe { content_ptr.as_ref() };
                        content.is_page_or_ref() || content.is_marker()
                    }
                {
                    let owner_is_hidden =
                        lookup_info.owner.get().is_some_and(VmCowPages::is_hidden);
                    debug_assert!(!old_page.is_parent_content() || owner_is_hidden);
                    if owner_is_hidden {
                        let lookup_proj = lookup_info.project();
                        let owner_offset = *lookup_proj.owner_offset;
                        let (owner, owner_token) = lookup_proj.owner.locked_mut();
                        // SAFETY: `owner_token` comes from the `LockedPtr` that holds `owner`'s
                        // lock. `content_ptr` points to the page, reference, or zero marker slot at
                        // `owner_offset` in `owner`'s page list (checked above), with no live
                        // reference into that list, and `lookup_info`'s cursor is not used again.
                        // A page in a locked node's page list is in the `OBJECT` state and in the
                        // page queues, and a reference belongs to `pmm::node()`'s `VmCompression`.
                        // `owner.is_hidden()` was checked above, and loaned pages are restricted
                        // by `can_borrow` to direct user-pager root VMOs, so a page in a hidden
                        // node is never loaned. The CoW share given up is the one `self` held
                        // through the overwritten parent content marker or empty slot, and
                        // `deferred` was constructed for `self` in the same hierarchy as `owner`.
                        unsafe {
                            owner.decrement_cow_content_share_count(
                                owner_token,
                                content_ptr,
                                owner_offset,
                                deferred.freed_list(self),
                                compression,
                            );
                        }
                    }
                }
            }
        };

        /// Outlined error handler for `add_page_locked` / `add_new_page_locked` failures during
        /// `supply_pages_locked`, so LTO does not duplicate it into `handle_gap` and the main loop.
        ///
        /// # Safety
        ///
        /// * `token` must be for `cow.lock()`, with no live reference or cursor into
        ///   `cow.page_list`.
        /// * `deferred` must have been constructed for `cow`.
        /// * `[counters.new_pages_start, counters.new_pages_start + counters.new_pages_len)` must
        ///   be a page-aligned subrange of `range` that satisfies the range clause of
        ///   `VmCowPages::range_change_update_locked` for `cow` with a `deferred`: no unpinned
        ///   subrange of it in `cow` or in a descendant of `cow` may include a page mapped in the
        ///   kernel address space without `VMAR_FLAG_DEBUG_DYNAMIC_KERNEL_MAPPING`. Its slots need
        ///   not have been empty before they were supplied: `SupplyOptions::TransferData` can
        ///   overwrite a page or a reference.
        #[inline(always)]
        unsafe fn handle_add_page_error(
            cow: &VmCowPages,
            token: &LockToken<'_, VmCowPagesLockClass>,
            deferred: Pin<&mut DeferredOps<'_>>,
            status: Status,
            offset: u64,
            options: SupplyOptions,
            counters: &SupplyCounters,
        ) -> Status {
            // `ALREADY_EXISTS` is handled, in the body, only for a node that takes no parent
            // content markers, and `TransferData` must not get it for such a node.
            debug_assert!(
                status != Status::ALREADY_EXISTS
                    || options != SupplyOptions::TransferData
                    || cow.node_has_parent_content_markers()
            );
            // SAFETY: The contract of `handle_add_page_error_impl` is this function's.
            unsafe { handle_add_page_error_impl(cow, token, deferred, status, offset, counters) }
        }

        /// Outlined body of `handle_add_page_error`.
        ///
        /// `token` is the reference that the caller has, passed on as it is: a token made here
        /// would need a stack slot for its address to be passed to `range_change_update_locked`.
        ///
        /// # Safety
        ///
        /// Same as `handle_add_page_error`.
        #[inline(never)]
        unsafe fn handle_add_page_error_impl(
            cow: &VmCowPages,
            token: &LockToken<'_, VmCowPagesLockClass>,
            deferred: Pin<&mut DeferredOps<'_>>,
            status: Status,
            offset: u64,
            counters: &SupplyCounters,
        ) -> Status {
            if cow.node_has_parent_content_markers() {
                return status;
            }

            if status == Status::ALREADY_EXISTS {
                // We hit the end of a run of absent pages, so notify the page source
                // of any new pages that were added and reset the tracking variables.
                let cur_new_len = counters.new_pages_len.get();
                if cur_new_len > 0 {
                    let cur_new_start = counters.new_pages_start.get();
                    // SAFETY: Per `# Safety`, `token` is for `cow.lock()`, `deferred` was
                    // constructed for `cow`, and `[cur_new_start, cur_new_start + cur_new_len)`
                    // is a page-aligned subrange of `range` that satisfies the range clause of
                    // `range_change_update_locked` for `cow` and its descendants.
                    unsafe {
                        cow.range_change_update_locked(
                            token,
                            VmCowRange::new(cur_new_start, cur_new_len),
                            RangeChangeOp::Unmap,
                            Some(deferred),
                        );
                    }
                    if let Some(ps) = cow.page_source() {
                        ps.on_pages_supplied(cur_new_start, cur_new_len);
                    }
                }
                counters.new_pages_start.set(offset + (::page::SIZE as u64));
                counters.new_pages_len.set(0);
                counters
                    .supplied_pages_len
                    .set(counters.supplied_pages_len.get() + (::page::SIZE as u64));
                Status::NEXT
            } else {
                core::hint::cold_path();
                // Only cause for this should be an out of memory from the kernel heap when
                // attempting to allocate a page list node.
                assert!(status == Status::NO_MEMORY);
                status
            }
        }

        // Handles a gap `[gap_start, gap_end)` in the splice list. Not `#[inline(always)]`, unlike
        // the closure given to `remove_pages_and_iterate_gaps` below, which calls this for a gap:
        // the traversal reports gaps from more than one place.
        let handle_gap = |token: &mut LockToken<'_, VmCowPagesLockClass>,
                          mut deferred: Pin<&mut DeferredOps<'_>>,
                          gap_start: u64,
                          gap_end: u64|
         -> Status {
            let gap_dst_start = gap_start + start;
            let gap_dst_end = gap_end + start;

            if self.node_has_parent_content_markers() {
                // Any gaps in the splice list imply zeroes which, given this node uses parent
                // content markers, can be represented by ensuring the corresponding range in this
                // VMO is empty. It's OK to simply release pages as from here, there is no way to
                // fail to supply to this range and leak parent content.
                // SAFETY: Per `# Safety`, `token` is for the lock of `self`, the `parent` argument
                // is `None`, and `deferred` was constructed for `self`, so its freed list is freed
                // against `self`. The gap is a run of whole pages inside `range`, which is page
                // aligned per `# Safety` and was checked above to be within the size of `self`,
                // and the ancestor locks this may acquire are covered by the ancestor clause of
                // `# Safety`. `self` uses parent content markers (checked above), so it is not
                // hidden, and the last clause (for nodes without them) does not apply. No
                // reference or cursor into `self.page_list` is live: this closure holds none, and
                // the traversal it is called from is over the page list of `pages`.
                unsafe {
                    self.release_owned_pages_range_locked(
                        token,
                        gap_dst_start,
                        gap_dst_end - gap_dst_start,
                        None,
                        deferred.as_mut().freed_list(self),
                    );
                }
                counters
                    .supplied_pages_len
                    .set(counters.supplied_pages_len.get() + (gap_dst_end - gap_dst_start));
                counters
                    .new_pages_len
                    .set(counters.new_pages_len.get() + (gap_dst_end - gap_dst_start));
            } else {
                // The pager API does not allow the source VMO of supply pages to have a page
                // source, so we can assume that any empty pages are zeroes and insert explicit
                // markers here. We need to insert explicit markers to actually resolve the pager
                // fault.
                // TODO(sagebarreda): consider clean dirty intervals if there are large runs of
                // markers.
                for zero_offset in (gap_dst_start..gap_dst_end).step_by(::page::SIZE) {
                    // SAFETY: Per `# Safety`, `token` is for the lock of `self`.
                    // `VmPageOrMarker::marker()` is neither a page nor a reference, and `deferred`
                    // is `None`. The page list conditions of `begin_add_page_locked` hold: per
                    // `# Safety` no reference into `self.page_list` is live across this function
                    // and it is not called from a callback of a raw traversal of
                    // `self.page_list`; this closure holds no such reference, and the traversal
                    // it is called from is over the page list of `pages`.
                    match unsafe {
                        self.add_page_locked(
                            token,
                            zero_offset,
                            VmPageOrMarker::marker(),
                            overwrite_policy,
                            None,
                        )
                    } {
                        Err(status) => {
                            // SAFETY: Per `# Safety`, `token` is for `self.lock()` and `deferred`
                            // was constructed for `self`. No reference or cursor into
                            // `self.page_list` is live: this closure holds none, and the
                            // traversal that it is called from is over the page list of `pages`.
                            // `counters` tracks the current run of slots of `self` that this
                            // call supplied, a page-aligned subrange of `range`. They were empty
                            // before, except under `TransferData`, which can overwrite a page or
                            // a reference and for which `any_pages_pinned_locked` found no pinned
                            // page in `range` at the top of this function. What this call put in
                            // them is not pinned either, and by the pinning invariants on
                            // `VmCowPages` a page mapped in the kernel address space without
                            // `VMAR_FLAG_DEBUG_DYNAMIC_KERNEL_MAPPING` is pinned through the node
                            // it is mapped from, so no unpinned subrange of the run in `self` or
                            // in a descendant includes such a page.
                            let add_status = unsafe {
                                handle_add_page_error(
                                    self,
                                    &*token,
                                    deferred.as_mut(),
                                    status,
                                    zero_offset,
                                    options,
                                    &counters,
                                )
                            };
                            if add_status != Status::NEXT {
                                core::hint::cold_path();
                                return add_status;
                            }
                        }
                        Ok(old_page) => {
                            // An empty old slot needs `handle_add_page_result` only if the parent
                            // is hidden and this node does not use parent content markers.
                            if !old_page.is_empty()
                                || (!self.node_has_parent_content_markers()
                                    && self.is_parent_hidden_locked(token))
                            {
                                handle_add_page_result(
                                    token,
                                    deferred.as_mut(),
                                    old_page,
                                    zero_offset,
                                );
                            }
                            counters
                                .new_pages_len
                                .set(counters.new_pages_len.get() + (::page::SIZE as u64));
                            counters
                                .supplied_pages_len
                                .set(counters.supplied_pages_len.get() + (::page::SIZE as u64));
                        }
                    }
                }
            }

            Status::NEXT
        };

        // Iterate content in the splice list that we want to insert into our page list. In the case
        // of a pager-backed VMO existing content is left unchanged, content in the
        // `VmPageSpliceList` is freed and markers are inserted on gaps in the splice list. For
        // nodes using parent content markers (anonymous memory), existing content is overwritten
        // (freed).
        let status = pages.as_mut().remove_pages_and_iterate_gaps(
            #[inline(always)]
            |entry| match entry {
                SplicePageOrGap::Page(mut slot, src_offset) => {
                    debug_assert!(!slot.is_interval());
                    debug_assert!(!slot.is_empty());

                    // References should have been removed if there is a page source.
                    debug_assert!(!slot.is_reference() || self.page_source().is_none());

                    let dst_offset = start + src_offset;

                    // A newly supplied page starts off as Clean.
                    if slot.is_page() && self.page_source_type() == PageSourceType::UserPager {
                        // SAFETY: `self` is user-pager backed here, so per `# Safety` `options` is
                        // not `PhysicalPageProvider` and `slot.page()` is a valid page in the
                        // `OBJECT` state, owned by `slot` alone and about to be added to `self` at
                        // `dst_offset`.
                        unsafe {
                            self.update_dirty_state_locked(
                                token,
                                slot.page(),
                                dst_offset,
                                DirtyState::Clean,
                                /*is_pending_add=*/ true,
                            );
                        }
                    }

                    // When being called from a pager-backed VMO, we only want to populate offsets
                    // that have true absence of content, so do not overwrite anything in the page
                    // list.
                    debug_assert!(
                        overwrite_policy == CanOverwriteSlot::Empty || self.page_source().is_none()
                    );

                    if options == SupplyOptions::PhysicalPageProvider {
                        // When being called from PhysicalPageProvider, we need to call
                        // `initialize_vm_page` so we call `add_new_page_locked`.
                        debug_assert!(slot.is_page());
                        // SAFETY: Per `# Safety`, for `PhysicalPageProvider`, `slot.page()` is a
                        // valid `ALLOC`-state page owned by `slot` alone and not in any page queue
                        // or container, and `self` is not user-pager backed. `zero` is false and
                        // `deferred` is `None`. Per `# Safety`, `token` is for the lock of `self`,
                        // no reference into `self.page_list` is live across this function and it
                        // is not called from a callback of a raw traversal of `self.page_list`;
                        // this closure holds no such reference, and the traversal it is called
                        // from is over the page list of `pages`.
                        let old_page = match unsafe {
                            self.add_new_page_locked(
                                token,
                                dst_offset,
                                slot.page(),
                                overwrite_policy,
                                /*zero=*/ false,
                                None,
                            )
                        } {
                            Ok(old_page) => old_page,
                            Err(status) => {
                                core::hint::cold_path();
                                let page = slot.release_page();
                                // SAFETY: `add_new_page_locked` failed before consuming `page`, so
                                // it is still an exclusively owned `ALLOC`-state page in no page
                                // queue or list.
                                unsafe { initialize_vm_page(page) };
                                // SAFETY: `page` is now an `OBJECT`-state page that belongs to
                                // `self` and is not loaned (per `# Safety`), in no page queue or
                                // list. `deferred` was constructed for `self`, and per `# Safety`
                                // `self` was `LifeCycle::Alive` then, so `deferred` holds the
                                // `paged_vmo_lock` of the page source of a contiguous `self` and
                                // `DeferredOps::drop` returns the page via `self.free_pages` with
                                // it held.
                                let list = unsafe { deferred.as_mut().freed_list(self).list() };
                                // SAFETY: `page` is a valid `VmPage` not in any list.
                                unsafe { list.push_back_raw(page.as_non_null()) };
                                // SAFETY: Per `# Safety`, `token` is for `self.lock()` and
                                // `deferred` was constructed for `self`. No reference or cursor
                                // into `self.page_list` is live: this closure holds none, and the
                                // traversal that it is called from is over the page list of
                                // `pages`. `counters` tracks the current run of slots of `self`
                                // that were empty and that this call supplied, a page-aligned
                                // subrange of the range that is supplied. What it put in them is
                                // not pinned, so it is not mapped in the kernel.
                                return unsafe {
                                    handle_add_page_error(
                                        self,
                                        &*token,
                                        deferred.as_mut(),
                                        status,
                                        dst_offset,
                                        options,
                                        &counters,
                                    )
                                };
                            }
                        };
                        // Can't free pages from PhysicalPageProvider.
                        debug_assert!(
                            old_page.is_empty() && overwrite_policy == CanOverwriteSlot::Empty
                        );
                        let _unused: VmPagePtr = slot.release_page();
                    } else {
                        // Not being called from PhysicalPageProvider, so we do not need to
                        // initialize a `VmPage`.
                        // SAFETY: Per `# Safety`, `token` is for the lock of `self`, `self` is not
                        // contiguous (`options` is not `PhysicalPageProvider` here), a page in
                        // `slot` is in the `OBJECT` state and meets the contract of `free_page`,
                        // and a reference in it is a non-temporary one of `pmm::node()`'s
                        // `VmCompression`; either is owned by `slot` alone and is in no page queue
                        // or list. `slot` can also be a marker, which has no such clauses.
                        // `deferred` is `None`. The page list conditions of
                        // `begin_add_page_locked` hold: per `# Safety` no reference into
                        // `self.page_list` is live across this function and it is not called from
                        // a callback of a raw traversal of `self.page_list`; this closure holds no
                        // such reference, and the traversal it is called from is over the page
                        // list of `pages`.
                        let result = match unsafe {
                            self.add_page_locked(token, dst_offset, slot, overwrite_policy, None)
                        } {
                            Ok(result) => result,
                            Err(status) => {
                                core::hint::cold_path();
                                // SAFETY: As for the call to `handle_add_page_error` in
                                // `handle_gap`: `token` is for `self.lock()`, `deferred` was
                                // constructed for `self`, no reference or cursor into
                                // `self.page_list` is live, and `counters` tracks the current run
                                // of slots of `self` that this call supplied. They were empty
                                // before, except under `TransferData`, which can overwrite a page
                                // or a reference and which found no pinned page in `range`. No
                                // unpinned subrange of the run in `self` or in a descendant
                                // includes a page mapped in the kernel address space without
                                // `VMAR_FLAG_DEBUG_DYNAMIC_KERNEL_MAPPING`, as such a page is
                                // pinned through the node it is mapped from.
                                return unsafe {
                                    handle_add_page_error(
                                        self,
                                        &*token,
                                        deferred.as_mut(),
                                        status,
                                        dst_offset,
                                        options,
                                        &counters,
                                    )
                                };
                            }
                        };
                        // If the content overwrite policy was `Empty`, the old page should be
                        // empty.
                        debug_assert!(
                            overwrite_policy != CanOverwriteSlot::Empty || result.is_empty()
                        );
                        // An empty old slot needs `handle_add_page_result` only if the parent is
                        // hidden and this node does not use parent content markers.
                        if !result.is_empty()
                            || (!self.node_has_parent_content_markers()
                                && self.is_parent_hidden_locked(token))
                        {
                            handle_add_page_result(token, deferred.as_mut(), result, dst_offset);
                        }
                    }

                    counters
                        .new_pages_len
                        .set(counters.new_pages_len.get() + (::page::SIZE as u64));
                    debug_assert!(
                        counters.new_pages_start.get() + counters.new_pages_len.get() <= end
                    );
                    counters
                        .supplied_pages_len
                        .set(counters.supplied_pages_len.get() + (::page::SIZE as u64));
                    Status::NEXT
                }
                SplicePageOrGap::Gap(gap_start, gap_end) => {
                    handle_gap(token, deferred.as_mut(), gap_start, gap_end)
                }
            },
        );

        // Unless there was an error and we exited the loop early, then there should have been the
        // correct number of pages in the splice list.
        debug_assert!((start + counters.supplied_pages_len.get()) == end || status.is_err());

        let final_new_len = counters.new_pages_len.get();
        if final_new_len > 0 {
            let final_new_start = counters.new_pages_start.get();
            if options != SupplyOptions::TransferData {
                // SAFETY: Per `# Safety`, `token` witnesses ownership of `self`'s own lock,
                // `[final_new_start, final_new_start + final_new_len)` is a page-aligned subrange
                // of `range`, and these newly supplied slots were previously empty (or released
                // from a node with parent content markers) so no kernel-mapped pages are in this
                // subrange. Per `# Safety`, `deferred` was constructed for `self`.
                unsafe {
                    self.range_change_update_locked(
                        token,
                        VmCowRange::new(final_new_start, final_new_len),
                        RangeChangeOp::Unmap,
                        Some(deferred),
                    );
                }
            }
            if let Some(ps) = self.page_source() {
                ps.on_pages_supplied(final_new_start, final_new_len);
            }
        }

        self.continuous_attribution_validation_assert(token);

        // Shouldn't have had to wait on a page request.
        debug_assert!(status != Err(Status::SHOULD_WAIT));

        // In the case of `Ok(())` we should have supplied exactly as many pages as we
        // processed. In any other case the value is undefined.
        debug_assert!(
            ((pages.position() - initial_list_position) == counters.supplied_pages_len.get())
                || status.is_err()
        );
        status
    }

    /// See `VmObject::dirty_pages`.
    ///
    /// `page_request` is required to support delayed PMM allocations; if `Status::SHOULD_WAIT` is
    /// returned the caller should wait on `page_request`. `alloc_list` will hold any pages that
    /// were allocated but not used in case of delayed PMM allocations, so that it can be reused
    /// across multiple successive calls while ensuring forward progress.
    ///
    /// # Safety
    ///
    /// * `range` must be page-aligned.
    /// * `self` must remain `LifeCycle::Alive` for the duration of the call and must not be a
    ///   hidden node.
    /// * This acquires `DeferredOps::new(self)` (`paged_vmo_lock`) and `self.lock()`. The caller
    ///   must not hold `paged_vmo_lock`, `self.lock()`, or any other `VmCowPages` lock, and must
    ///   be in a blockable thread context with no spinlocks held and no active
    ///   `ChainLockTransaction`.
    /// * Any pages already in `alloc_list` on entry must be valid, exclusively owned `VmPage`s in
    ///   the `ALLOC` state that are in no page queue and in no list other than `alloc_list`, and
    ///   each page's physical frame must be writable in the physmap with no other access during the
    ///   call.
    ///
    /// # Safety-usable invariant
    ///
    /// On return, `alloc_list` holds only valid, exclusively owned, non-loaned `ALLOC`-state pages
    /// that are in no page queue and in no other list. Nothing is added to `alloc_list` when `self`
    /// is `PageSourceType::Contiguous`.
    #[inline(never)]
    pub(in crate::vm) unsafe fn dirty_pages(
        &self,
        range: VmCowRange,
        mut alloc_list: Pin<&mut VmPageDoublyLinkedList>,
        page_request: &mut AnonymousPageRequest,
    ) -> Result<(), Status> {
        self.assert_canary();

        debug_assert!(range.is_page_aligned());

        let page_source = self.page_source().expect("page_source");

        if !page_source.should_trap_dirty_transitions() {
            core::hint::cold_path();
            return Err(Status::NOT_SUPPORTED);
        }
        debug_assert!(self.page_source_type() == PageSourceType::UserPager);

        let start_offset = range.offset;
        let end_offset = range.offset.wrapping_add(range.len);

        stack_pin_init!(let deferred = DeferredOps::new(self));
        #[rustfmt::skip]
        ksync::lock!(let mut guard = self
            .lock_ref()
            .lock_policy_with::<CriticalMutexOrderedPolicy>(self.lock_order() as usize));
        let token = guard.as_mut().token_mut();

        if start_offset > self.size_locked(token) {
            core::hint::cold_path();
            return Err(Status::OUT_OF_RANGE);
        }

        // Overflow check.
        if end_offset < start_offset {
            core::hint::cold_path();
            return Err(Status::OUT_OF_RANGE);
        }

        // After the above checks, the page source has tried to respond correctly to a range of
        // dirty requests, so the kernel should resolve those outstanding dirty requests, even in
        // the failure case. From a returned error, the page source currently has no ability to
        // detect which ranges caused the error, so the kernel should either completely succeed or
        // fail the request instead of holding onto a partial outstanding request that will block
        // pager progress.
        let len = range.len;
        let mut invalidate_requests_on_error = ::zr::defer(|| {
            // SAFETY: `invalidate_requests_on_error` is declared after `guard`, so this cleanup
            // runs while `guard` still holds `self.lock()`; no borrow derived from `guard`'s token
            // is live when this cleanup runs, and `token` does not escape the closure.
            let token = unsafe { LockToken::new() };
            debug_assert!(self.size_locked(&token) >= start_offset);

            let invalidate_len = cmp::min(self.size_locked(&token) - start_offset, len);
            self.invalidate_dirty_requests_locked(&token, start_offset, invalidate_len);
        });

        // The page source may have tried to mark a larger range than necessary as dirty. Invalidate
        // the requests and return an error.
        if end_offset > self.size_locked(token) {
            core::hint::cold_path();
            return Err(Status::OUT_OF_RANGE);
        }

        if page_source.is_detached() {
            core::hint::cold_path();
            return Err(Status::BAD_STATE);
        }

        // If any of the pages in the range are zero page markers (Clean zero pages), they need to
        // be forked in order to be dirtied (written to). Find the number of such pages that need to
        // be allocated. We also need to allocate zero pages to replace sparse zero intervals.
        let mut zero_pages_count: usize = 0;
        // This tracks the beginning of an interval that falls in the specified range. Since we
        // might start partway inside an interval, this is initialized to `start_offset` so that we
        // only consider the portion of the interval inside the range. If we did not start inside an
        // interval, we will end up reinitializing this when we do find an interval start, before
        // this value is used, so it is safe to initialize to `start_offset` in all cases.
        let mut interval_start = start_offset;
        // This tracks whether we saw an interval start sentinel in the traversal, but have not yet
        // encountered a matching interval end sentinel. Should we end the traversal partway in an
        // interval, we will need to handle the portion of the interval between the interval start
        // and the end of the specified range.
        let mut unmatched_interval_start = false;
        let mut found_page = false;
        let status = self.page_list_locked(token).for_every_page_and_gap_in_range(
            start_offset,
            end_offset,
            #[inline(always)]
            |p, off| {
                found_page = true;
                if p.is_marker() {
                    zero_pages_count += 1;
                    return Status::NEXT;
                }
                if p.is_interval_zero() {
                    if p.is_interval_start() {
                        interval_start = off;
                        unmatched_interval_start = true;
                    } else if p.is_interval_end() {
                        zero_pages_count += ((off - interval_start + (::page::SIZE as u64))
                            / (::page::SIZE as u64))
                            as usize;
                        unmatched_interval_start = false;
                    } else {
                        debug_assert!(p.is_interval_slot());
                        zero_pages_count += 1;
                    }
                    return Status::NEXT;
                }
                // Pager-backed VMOs cannot have compressed references, so the only other type is a
                // page.
                debug_assert!(p.is_page());
                Status::NEXT
            },
            #[inline(always)]
            |_start, _end| {
                core::hint::cold_path();
                // A gap indicates a page that has not been supplied yet. It will need to be
                // supplied first. Although we will never generate a DIRTY request for absent pages
                // in the first place, it is still possible for a clean page to get evicted after
                // the DIRTY request was generated. It is also possible for a dirty zero interval to
                // have been written back such that we have an old DIRTY request for the interval.
                //
                // Spuriously resolve the DIRTY page request, and let the waiter(s) retry looking up
                // the page, which will generate a READ request first to supply the missing page.
                Status::NOT_FOUND
            },
        );

        if let Err(status) = status {
            core::hint::cold_path();
            return Err(status);
        }

        // Handle the last interval or if we did not enter the traversal callbacks at all.
        if unmatched_interval_start || !found_page {
            core::hint::cold_path();
            debug_assert!(found_page || interval_start == start_offset);
            zero_pages_count += ((end_offset - interval_start) / (::page::SIZE as u64)) as usize;
        }

        // If we have found any zero pages to populate, then we need to allocate and transition them
        // to the dirty state.
        if zero_pages_count > 0 {
            // Allocate the number of zero pages required upfront, so that we can fail the call
            // early if the page allocation fails. First determine how many pages we still need to
            // allocate, based on the number of existing pages in the list.
            let alloc_list_len = alloc_list.forward_iter().count();
            zero_pages_count = zero_pages_count.saturating_sub(alloc_list_len);

            // First try to allocate all the pages at once. This is an optimization and avoids
            // repeated calls to the PMM to allocate single pages. If the PMM returns
            // `Status::SHOULD_WAIT`, fall back to allocating one page at a time below, giving
            // reclamation strategies a better chance to catch up with incoming allocation requests.
            match pmm::alloc_pages(zero_pages_count, self.pmm_alloc_flags(), alloc_list.as_mut()) {
                Ok(()) => {
                    // All requested pages allocated.
                    zero_pages_count = 0;
                }
                Err(status) => {
                    core::hint::cold_path();
                    if status != Status::SHOULD_WAIT {
                        return Err(status);
                    }

                    // Fall back to allocating a single page at a time. We want to do this before
                    // we can start inserting pages into the page list, to avoid rolling back any
                    // pages we inserted but could not dirty in case we fail partway after having
                    // inserted some pages into the page list. Rolling back like this can lead to a
                    // livelock where we are constantly allocating some pages, freeing them,
                    // waiting on the `page_request`, and then repeating.
                    //
                    // If allocations do fail partway here, we will have accumulated the allocated
                    // pages in `alloc_list`, so we will be able to reuse them on a subsequent call
                    // to `dirty_pages`. This ensures we are making forward progress across
                    // successive calls.
                    while zero_pages_count > 0 {
                        // We will initialize this page later when passing it to
                        // `complete_add_new_page_locked`.
                        let new_page = match self.alloc_uninitialized_page(Some(&mut *page_request))
                        {
                            Ok(new_page) => new_page,
                            // If single page allocation fails, bubble up the failure.
                            Err(status) => {
                                core::hint::cold_path();
                                // If propagating up `Status::SHOULD_WAIT` do not consider this
                                // an error that requires invalidating the dirty request as we
                                // are going to retry it.
                                if status == Status::SHOULD_WAIT {
                                    invalidate_requests_on_error.cancel();
                                }
                                return Err(status);
                            }
                        };
                        // SAFETY: `new_page` was just allocated by `alloc_uninitialized_page` and
                        // is not in any container.
                        unsafe { alloc_list.as_mut().push_back_raw(new_page.as_non_null()) };
                        zero_pages_count -= 1;
                    }
                }
            }
            debug_assert_eq!(zero_pages_count, 0);

            // We have to mark all the requested pages Dirty *atomically*. The user pager might be
            // tracking filesystem space reservations based on the success / failure of this call.
            // So if we fail partway, the user pager might think that no pages in the specified
            // range have been dirtied, which would be incorrect. If there are any conditions that
            // would cause us to fail, evaluate those before actually adding the pages, so that we
            // can return the failure early before starting to mark pages Dirty.
            //
            // Install page slots for all the intervals we'll be adding zero pages in. Page
            // insertion will only proceed once we've allocated all the slots without any errors.
            // Populating slots will alter the page list. So break out of the traversal upon finding
            // an interval, populate slots in it, and then resume the traversal after the interval.
            let mut next_start_offset = start_offset;
            struct IntervalState {
                found_interval: bool,
                start: u64,
                end: u64,
            }
            loop {
                let mut state = IntervalState { found_interval: false, start: 0, end: 0 };
                let status =
                    self.page_list_locked(token).for_every_page_and_contiguous_run_in_range(
                        next_start_offset,
                        end_offset,
                        #[inline(always)]
                        |p, _off| p.is_interval_start() || p.is_interval_end(),
                        #[inline(always)]
                        |p, _off| {
                            debug_assert!(p.is_interval_zero());
                            Status::NEXT
                        },
                        #[inline(always)]
                        |start, end, is_interval| {
                            debug_assert!(is_interval);
                            state = IntervalState { found_interval: true, start, end };
                            Status::STOP
                        },
                    );
                debug_assert_eq!(status, Ok(()));

                // No intervals remain.
                if !state.found_interval {
                    break;
                }
                // Ensure we're making forward progress.
                debug_assert!(state.end - state.start >= (::page::SIZE as u64));
                // SAFETY: `compare_func` above only accepts interval start and interval end
                // sentinels, so the traversal only reports the non-empty part of one interval of
                // `self.page_list` that falls in `[next_start_offset, end_offset)`: there is an
                // interval `[S, E]` with `S <= state.start < state.end <= E + page::SIZE`, where
                // `state.start` is `S` (or `next_start_offset` inside the interval) and
                // `state.end` is one page past `E` (or `end_offset` inside the interval).
                // `VmCowPages` only creates and modifies `self.page_list` through `VmPageList`'s
                // APIs, which keep every interval well formed (an interval start sentinel at `S`
                // and its matching interval end sentinel at `E` in the same dirty state, with no
                // slot strictly between them populated), and it populates or returns every slot
                // that it allocates, so the list holds no empty `VmPageListNode`. Slot offsets are
                // multiples of the page size, `next_start_offset` and `end_offset` are
                // page-aligned because `range` is (per `# Safety`), and nothing has modified the
                // list since the traversal (`self`'s lock is held).
                let populate_status = unsafe {
                    self.page_list_locked_mut(token)
                        .populate_slots_in_interval(state.start, state.end)
                };
                if let Err(st) = populate_status {
                    core::hint::cold_path();
                    debug_assert_eq!(st, Status::NO_MEMORY);
                    // Before returning, we need to undo any slots we might have populated in
                    // intervals we previously encountered. This is a rare error case and can be
                    // inefficient.
                    for off in (start_offset..state.start).step_by(::page::SIZE) {
                        let is_interval_slot = self
                            .page_list_locked(token)
                            .lookup(off)
                            .is_some_and(VmPageOrMarker::is_interval_slot);
                        // If this is an interval slot, return it. Note that even though we did
                        // populate all slots until this point, not all will remain slots in this
                        // loop. When returning slots, they can merge with intervals both before and
                        // after, so it's possible that the next slot we were expecting has already
                        // been consumed.
                        if is_interval_slot {
                            self.page_list_locked_mut(token).return_interval_slot(off);
                        }
                    }
                    return Err(st);
                }
                next_start_offset = state.end;
                if next_start_offset >= end_offset {
                    break;
                }
            }

            // All operations from this point on must succeed so we can atomically mark pages dirty.

            // Install newly allocated pages in place of the zero page markers and interval
            // sentinels. Start with clean zero pages even for the intervals, so that the dirty
            // transition logic below can uniformly transition them to dirty along with pager
            // supplied pages.
            let page_list_ptr = self.page_list_locked_ptr(token);
            // The closure is the tail expression of a block because an attribute is not accepted
            // directly on the initializer of a `let`.
            let per_page = {
                #[inline(always)]
                |slot_ptr: NonNull<VmPageOrMarker>, off: u64| {
                    let is_marker_or_interval_slot = {
                        // SAFETY: `slot_ptr` points to a live slot in the current node of
                        // `self.page_list`, and this reference is dropped before
                        // `complete_add_new_page_locked` mutates the slot.
                        let p = unsafe { slot_ptr.as_ref() };
                        p.is_marker() || p.is_interval_slot()
                    };
                    if is_marker_or_interval_slot {
                        // `complete_add_new_page_locked` will also zero the page and update any
                        // mappings.
                        //
                        // TODO(rashaeqbal): Depending on how often we end up forking zero markers,
                        // we might want to pass `None` here instead of `Some(deferred.as_mut())`
                        // and perform a single batch update later.
                        let page = VmPagePtr::new(
                            alloc_list.as_mut().pop_front().expect("alloc_list not empty"),
                        );
                        // Replace the already-allocated marker or interval slot in place without
                        // re-walking or mutably borrowing `self.page_list`.
                        // SAFETY: `slot_ptr` is the live marker or interval slot at `off` in
                        // `self.page_list` (not in the middle of an interval; any interval in the
                        // range was populated above), with no other reference live.
                        let mut txn = unsafe {
                            self.begin_add_page_with_slot_locked(
                                token,
                                off,
                                slot_ptr,
                                CanOverwriteSlot::ZeroMarkerOrInterval,
                            )
                        }
                        .expect("begin_add_page_with_slot_locked must succeed");
                        // SAFETY: `token` witnesses ownership of `self`'s own lock (from `guard`).
                        // `txn` was begun on `self` just above with no intervening page-list
                        // operation, and no reference to the slot, to its node, or to
                        // `self.page_list` is live across the call. `page` was just popped from
                        // `alloc_list`, so it is in no list; either from entry (`# Safety`) or
                        // freshly allocated above, it is a valid, exclusively owned `VmPage` in
                        // the `ALLOC` state, in no page queue, with a writable physmap frame and no
                        // other access (`zero == true`). `deferred` was constructed for `self`.
                        let _old = unsafe {
                            self.complete_add_new_page_locked(
                                token,
                                &mut txn,
                                page,
                                true,
                                Some(deferred.as_mut()),
                            )
                        };
                    }
                    Status::NEXT
                }
            };
            // SAFETY: `guard` holds `self`'s lock and `page_list_ptr` carries raw
            // `KCell`/`UnsafeCell` provenance (not derived from `&mut VmPageList`), with no
            // reference into `self.page_list` live across the call. `per_page` only modifies the
            // passed already-allocated marker/interval `slot_ptr` in place via
            // `begin_add_page_with_slot_locked` + `complete_add_new_page_locked` (whose
            // `range_change_update_locked` may perform read-only `for_every_page_in_range` reads
            // of `self.page_list` if `self` has pinned pages), without inserting/erasing B-tree
            // nodes or materializing `&mut VmPageList` or `&mut VmPageListNode`. The shared
            // reference `per_page` makes to `slot_ptr` is dropped before `txn` mutates the slot,
            // and no reference into the list made during a call of `per_page` is kept after that
            // call returns.
            let status = unsafe {
                VmPageList::for_every_page_in_range_raw(
                    page_list_ptr,
                    start_offset,
                    end_offset,
                    per_page,
                )
            };

            // We don't expect an error from the traversal.
            debug_assert_eq!(status, Ok(()));
        }

        let status = self.page_list_locked(token).for_every_page_and_contiguous_run_in_range(
            start_offset,
            end_offset,
            #[inline(always)]
            |p, _off| {
                debug_assert!(!p.is_reference());
                if p.is_page() {
                    let page = p.page();
                    debug_assert!({
                        // SAFETY: `page` is in `self.page_list`, so it is in the `OBJECT` state,
                        // and `guard` holds the lock of `self`.
                        unsafe { Self::is_page_dirty_tracked(page) }
                    });
                    debug_assert!(
                        {
                            // SAFETY: `page` is in `self.page_list`, so it is in the `OBJECT`
                            // state, and `guard` holds the lock of `self`.
                            unsafe { Self::is_page_clean(page) }
                        } || !{
                            // SAFETY: `page` is in `self.page_list` under `self.lock()`, so its
                            // loaned state cannot change during the read.
                            unsafe { page.is_loaned() }
                        }
                    );
                    // SAFETY: `page` is in `self.page_list`, so it is in the `OBJECT` state, and
                    // `guard` holds the lock of `self`.
                    return !unsafe { Self::is_page_dirty(page) };
                }
                false
            },
            #[inline(always)]
            |p, off| {
                debug_assert!(p.is_page());
                let page = p.page();
                debug_assert!({
                    // SAFETY: `page` is in `self.page_list`, so it is in the `OBJECT` state, and
                    // `guard` holds the lock of `self`.
                    unsafe { Self::is_page_dirty_tracked(page) }
                });
                debug_assert!(!{
                    // SAFETY: `page` is in `self.page_list`, so it is in the `OBJECT` state, and
                    // `guard` holds the lock of `self`.
                    unsafe { Self::is_page_dirty(page) }
                });
                // SAFETY: `token` witnesses ownership of `self`'s own lock (from `guard`), `page`
                // is a valid `OBJECT`-state page owned by `self` and already in `self`'s page list
                // at `off`, and `is_pending_add` is false.
                unsafe {
                    self.update_dirty_state_locked(token, page, off, DirtyState::Dirty, false);
                }
                Status::NEXT
            },
            #[inline(always)]
            |start, end, _is_interval| {
                page_source.on_pages_dirtied(start, end - start);
                Status::NEXT
            },
        );
        // We don't expect a failure from the traversal.
        debug_assert_eq!(status, Ok(()));

        // All pages have been dirtied successfully, so cancel the cleanup on error.
        invalidate_requests_on_error.cancel();

        self.continuous_attribution_validation_assert(token);
        status
    }

    /// Query pager VMO stats, and reset them too if `reset` is set to true.
    pub fn query_pager_vmo_stats_locked(
        &self,
        token: &mut LockToken<'_, VmCowPagesLockClass>,
        reset: bool,
    ) -> Result<zx_pager_vmo_stats_t, Status> {
        self.assert_canary();
        // The modified state should only be set for VMOs directly backed by a pager.
        debug_assert!(
            !self.pager_stats_modified_locked(token)
                || self.page_source_type() == PageSourceType::UserPager
        );

        if self.page_source_type() != PageSourceType::UserPager {
            core::hint::cold_path();
            return Err(Status::NOT_SUPPORTED);
        }

        let stats = zx_pager_vmo_stats_t {
            modified: if self.pager_stats_modified_locked(token) {
                ZX_PAGER_VMO_STATS_MODIFIED
            } else {
                0
            },
        };
        if reset {
            self.reset_pager_vmo_stats_locked(token);
        }
        Ok(stats)
    }

    /// Updates the page's dirty state to the one specified, and also moves the page between page
    /// queues if required by the dirty state. `dirty_state` should be a valid dirty tracking
    /// state, i.e. one of `Clean`, `AwaitingClean`, or `Dirty`.
    ///
    /// `offset` is the page-aligned offset of the page in this object.
    ///
    /// `is_pending_add` indicates whether this page is yet to be added to this object's page list.
    /// If the page is yet to be added, this function will skip updating the page queue as an
    /// optimization, since the page queue will be updated later when the page gets added to the
    /// page list. `is_pending_add` also helps determine certain validation checks that can be
    /// performed on the page.
    ///
    /// # Panics
    ///
    /// Panics if `self` is not backed by a user pager, if `dirty_state` is not one of `Clean`,
    /// `AwaitingClean`, or `Dirty`, or if the requested transition is not valid for the page's
    /// current dirty state (see the per-state assertions below).
    ///
    /// # Safety
    ///
    /// * `token` must witness ownership of `self`'s own `VmCowPages` lock.
    /// * `page` must be a valid `VmPage` in the `OBJECT` state that is either owned by `self` and
    ///   already in `self`'s page list (`is_pending_add == false`), or exclusively owned by the
    ///   caller and about to be added to `self` (`is_pending_add == true`).
    ///
    /// # Safety-usable invariant
    ///
    /// Does not access `self`'s page list, so callers may hold an exclusive page list borrow.
    pub(super) unsafe fn update_dirty_state_locked(
        &self,
        token: &LockToken<'_, VmCowPagesLockClass>,
        page: VmPagePtr,
        offset: u64,
        dirty_state: DirtyState,
        is_pending_add: bool,
    ) {
        assert!(self.page_source_type() == PageSourceType::UserPager);

        // SAFETY: Per this function's `# Safety`, `page` is in the `OBJECT` state (its `object`
        // union variant is active). When `!is_pending_add` the page is in `self`'s page list, so
        // every `PageQueues` update of `object_priv` / `page_offset_priv` and every writer of the
        // packed `flags` byte is initiated under `self`'s lock, proven held by `token`; when
        // `is_pending_add` the caller has exclusive ownership of the not-yet-inserted page. Either
        // way none of the reads below can race. Each `is_page_*` reads the `dirty_state` bits.
        let (is_dirty, is_clean, is_awaiting_clean) = unsafe {
            (
                Self::is_page_dirty(page),
                Self::is_page_clean(page),
                Self::is_page_awaiting_clean(page),
            )
        };

        // If the page is not pending being added to the page list, it should have valid object
        // info.
        // SAFETY: As above; these read `object_priv` and `page_offset_priv`.
        debug_assert!(
            is_pending_add
                || unsafe { page.get_object() } == self.as_raw().cast::<core::ffi::c_void>()
        );
        debug_assert!(is_pending_add || unsafe { page.get_page_offset() } == offset);

        // If the page is Dirty or AwaitingClean, it should not be loaned.
        // SAFETY: `page` is owned by `self` (or exclusively by the caller when `is_pending_add`),
        // so its loaned state cannot change under us.
        debug_assert!(!(is_dirty || is_awaiting_clean) || !unsafe { page.is_loaned() });

        // Perform state-specific checks. We will finally update the state below.
        let mut update_page_queues = false;
        match dirty_state {
            DirtyState::Clean => {
                // If the page is not in the process of being added, we can only see a transition
                // to Clean from AwaitingClean.
                assert!(is_pending_add || is_awaiting_clean);

                // If we are expecting a pending `add_[new_]page_locked`, we can defer updating the
                // page queue.
                if !is_pending_add {
                    update_page_queues = true;
                }
            }
            DirtyState::Dirty => {
                // If the page is not in the process of being added, we can only see a transition
                // to Dirty from Clean or AwaitingClean.
                assert!(is_pending_add || is_clean || is_awaiting_clean);

                // A loaned page cannot be marked Dirty as loaned pages are reclaimed by eviction;
                // Dirty pages cannot be evicted.
                // SAFETY: As above.
                debug_assert!(!unsafe { page.is_loaned() });

                // If we are expecting a pending `add_[new_]page_locked`, we can defer updating the
                // page queue.
                if !is_pending_add {
                    update_page_queues = true;
                }
            }
            DirtyState::AwaitingClean => {
                // A newly added page cannot start off as AwaitingClean.
                assert!(!is_pending_add);
                // A pinned page will be kept Dirty as long as it is pinned.
                //
                // Note that there isn't a similar constraint when setting the Clean state as it is
                // possible to pin a page for read after it has been marked AwaitingClean. Since it
                // is a pinned read it does not need to dirty the page. So when the writeback is
                // done it can transition from AwaitingClean -> Clean with a non-zero pin count.
                //
                // It is also possible for us to observe an intermediate pin count for a write-pin
                // that has not fully completed yet, as we will only attempt to dirty pages after
                // pinning them. So it is possible for a thread to be waiting on a DIRTY request on
                // a pinned page, while a racing writeback transitions the page from
                // AwaitingClean -> Clean with a non-zero pin count.
                // SAFETY: As above; `pin_count` lives in the packed `flags` byte.
                assert!(unsafe { page.get_pin_count() } == 0);
                // We can only transition to AwaitingClean from Dirty.
                assert!(is_dirty);
                // A loaned page cannot be marked AwaitingClean as loaned pages are reclaimed by
                // eviction; AwaitingClean pages cannot be evicted.
                // SAFETY: As above.
                debug_assert!(!unsafe { page.is_loaned() });
                // No page queue update. Leave the page in the Dirty queue for now as it is not
                // clean yet; it will be moved out on `writeback_end_locked`.
                // SAFETY: `page` is in the `OBJECT` state and, being `!is_pending_add`, already
                // assigned to a page queue; the read of `page_queue_priv` is atomic.
                debug_assert!(unsafe { pmm_page_queues().debug_page_is_pager_backed_dirty(page) });
            }
            DirtyState::Untracked | DirtyState::NumStates => {
                panic!("Invalid dirty state");
            }
        }

        // SAFETY: `page` is in the `OBJECT` state and, as established above, no other writer of
        // the packed `flags` byte can run concurrently (owning lock held, or exclusive ownership
        // of a not-yet-inserted page).
        unsafe { page.set_dirty_state(dirty_state as u8) };
        // SAFETY: As above; `update_page_queues` implies `!is_pending_add`.
        if update_page_queues && unsafe { page.get_pin_count() } == 0 {
            // Move the page to the appropriate page queue, checking for global state such as
            // high priority count etc.
            //
            // If Clean:
            // Move to evictable pager backed queue to start tracking age information.
            //
            // If Dirty:
            // Move the page to the Dirty queue, which does not track page age. While the page
            // is in the Dirty queue, age information is not required (yet). It will be required
            // when the page becomes Clean (and hence evictable) again, at which point it will
            // get moved to the MRU pager backed queue and will age as normal.
            // TODO(rashaeqbal): We might want age tracking for the Dirty queue in the future
            // when the kernel generates writeback pager requests.
            // SAFETY: Per `# Safety`, `token` witnesses ownership of `self`'s own lock, and
            // `update_page_queues` implies `!is_pending_add`, i.e. `page` is already in `self`'s
            // page list and therefore assigned to a page queue, as `move_to_not_pinned_locked`
            // requires.
            unsafe { self.move_to_not_pinned_locked(token, page, offset) };
        }
    }

    /// See `VmObjectInterface::enumerate_dirty_ranges_raw`.
    ///
    /// `dirty_range_fn` is called while the page list of `self` is being traversed and must not
    /// modify it.
    pub fn enumerate_dirty_ranges_locked<F>(
        &self,
        token: &LockToken<'_, VmCowPagesLockClass>,
        range: VmCowRange,
        mut dirty_range_fn: F,
    ) -> Result<(), Status>
    where
        F: FnMut(u64, u64, bool) -> Status,
    {
        self.assert_canary();

        // Dirty pages are only tracked if the page source is a user pager.
        if self.page_source_type() != PageSourceType::UserPager {
            core::hint::cold_path();
            return Err(Status::NOT_SUPPORTED);
        }

        if !range.is_bounded_by(self.size_locked(token)) {
            core::hint::cold_path();
            return Err(Status::OUT_OF_RANGE);
        }

        let start_offset = ::page::round_down(range.offset as usize) as u64;
        let end_offset = ::page::round_up(range.end() as usize) as u64;

        let status = self.page_list_locked(token).for_every_page_and_contiguous_run_in_range(
            start_offset,
            end_offset,
            |p, _off| {
                // Enumerate both AwaitingClean and Dirty pages, i.e. anything that is not Clean.
                // AwaitingClean pages are "dirty" too for the purposes of this enumeration, since
                // their modified contents are still in the process of being written back.
                if p.is_page() {
                    let page = p.page();
                    // SAFETY: `page` is in `self`'s page list and `self`'s lock is held.
                    unsafe {
                        debug_assert!(Self::is_page_dirty_tracked(page));
                        debug_assert!(Self::is_page_clean(page) || !page.is_loaned());
                        return !Self::is_page_clean(page);
                    }
                }
                // Enumerate any dirty zero intervals.
                if p.is_interval_zero() {
                    // For now we do not support clean intervals.
                    debug_assert!(!p.is_zero_interval_clean());
                    return p.is_zero_interval_dirty();
                }
                // Pager-backed VMOs cannot have compressed references, so the only other type is a
                // marker.
                debug_assert!(p.is_marker());
                false
            },
            |p, off| {
                if p.is_page() {
                    let page = p.page();
                    // SAFETY: `page` is in `self`'s page list and `self`'s lock is held.
                    unsafe {
                        debug_assert!(Self::is_page_dirty_tracked(page));
                        debug_assert!(!Self::is_page_clean(page));
                        debug_assert!(!page.is_loaned());
                        debug_assert_eq!(page.get_page_offset(), off);
                    }
                } else if p.is_interval_zero() {
                    debug_assert!(p.is_zero_interval_dirty());
                }
                Status::NEXT
            },
            |start, end, is_interval| {
                // Zero intervals are enumerated as zero ranges.
                dirty_range_fn(start, end - start, /*range_is_zero=*/ is_interval)
            },
        );

        self.continuous_attribution_validation_assert(token);
        status
    }

    #[inline]
    pub(crate) fn reset_pager_vmo_stats_locked(
        &self,
        token: &mut LockToken<'_, VmCowPagesLockClass>,
    ) {
        self.set_pager_stats_modified_locked(token, false);
    }
}
