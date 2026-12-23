// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

// This file was split out of the parent module without changing the code in it. The glob
// import keeps the single namespace that the code had in one file, so that the move did not
// depend on writing a new import list for each file. It can be narrowed to explicit imports.
use super::*;

impl VmCowPages {
    /// Locked version of [`VmCowPages::decommit_range`].
    ///
    /// # Safety
    ///
    /// * `token` must witness ownership of `self`'s own `VmCowPages` lock.
    /// * `deferred` must have been constructed for `self`.
    #[inline]
    pub unsafe fn decommit_range_locked(
        &self,
        token: &mut LockToken<'_, VmCowPagesLockClass>,
        range: VmCowRange,
        deferred: Pin<&mut DeferredOps<'_>>,
    ) -> Result<(), Status> {
        self.assert_canary();
        debug_assert!(ptr::eq(self, deferred.cow));
        // Validate the size and perform our zero-length hot-path check before we recurse
        // up to our top-level ancestor. Size bounding needs to take place relative
        // to the child the operation was originally targeted against.
        if !range.is_bounded_by(self.size_locked(token)) {
            core::hint::cold_path();
            return Err(Status::OUT_OF_RANGE);
        }

        // was in range, just zero length
        if range.is_empty() {
            return Ok(());
        }

        // Currently, we can't decommit if the absence of a page doesn't imply zeroes. This is not a
        // cold path: `VmObjectPaged::zero_range_internal` probes `decommit_range` first on every
        // non-contiguous VMO and falls back to zeroing when this fails.
        if self.has_parent_locked(token) || self.page_source_type() == PageSourceType::UserPager {
            return Err(Status::NOT_SUPPORTED);
        }

        debug_assert!(
            self.page_source_type() == PageSourceType::Anonymous
                || self.page_source_type() == PageSourceType::Contiguous
        );

        // Demand offset and length be correctly aligned to not give surprising user semantics.
        if !range.is_page_aligned() {
            core::hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }

        // SAFETY: Per `# Safety`, `token` witnesses ownership of `self`'s own lock, and `deferred`
        // was constructed for `self`.
        unsafe { self.unmap_and_free_pages_locked(token, range.offset, range.len, deferred) }
            .map(|_| ())
    }

    /// Attempts to release pages in the page list causing the range to become copy-on-write again.
    /// For consistency if there is a parent or a backing page source, such that the range would not
    /// explicitly copy-on-write the zero page then this will fail. Use `zero_pages_locked` for an
    /// operation that is guaranteed to succeed, but may not release memory.
    // Kept out of line so ThinLTO does not inline `DeferredOps` into
    // `VmObjectPaged::decommit_range` before its early checks.
    #[inline(never)]
    pub fn decommit_range(&self, range: VmCowRange) -> Result<(), Status> {
        self.assert_canary();

        stack_pin_init!(let deferred = DeferredOps::new(self));
        #[rustfmt::skip]
        ksync::lock!(let mut guard = self
            .lock_ref()
            .lock_policy_with::<CriticalMutexOrderedPolicy>(self.lock_order() as usize));
        let token = guard.as_mut().token_mut();
        // SAFETY: `token` witnesses ownership of `self`'s own lock, and `deferred` was constructed
        // for `self`.
        unsafe { self.decommit_range_locked(token, range, deferred.as_mut()) }
    }

    /// Unmaps and frees all the committed pages in the specified range.
    /// Upon success the removed pages are placed in the `DeferredOps` freed list, and the number of
    /// such pages is returned.
    ///
    /// Unlike `decommit_range()`, this function only operates on `self`, which must have no
    /// parent. `offset` must be page aligned. `len` must be less than or equal to `size - offset`.
    /// If `len` is less than `size - offset` it must be page aligned.
    ///
    /// # Safety
    ///
    /// * The caller must ensure `token` witnesses ownership of `self`'s own `VmCowPages` lock.
    /// * `deferred` must have been constructed for `self`.
    ///
    /// # Safety-usable invariant
    ///
    /// The only error is `Status::BAD_STATE` for a pinned page in the range, and it is returned
    /// before anything is changed: on `Err` the page list of `self` and the page-queue membership
    /// of its pages are as they were. `self`'s lock is not released.
    pub(super) unsafe fn unmap_and_free_pages_locked(
        &self,
        token: &mut LockToken<'_, VmCowPagesLockClass>,
        offset: u64,
        len: u64,
        mut deferred: Pin<&mut DeferredOps<'_>>,
    ) -> Result<u64, Status> {
        self.assert_canary();

        if self.any_pages_pinned_locked(token, offset, len as usize) {
            core::hint::cold_path();
            return Err(Status::BAD_STATE);
        }

        ltracef!("start offset {:#x}, end {:#x}\n", offset, offset + len);

        // We've already trimmed the range in `decommit_range()`.
        debug_assert!(VmCowRange::new(offset, len).is_bounded_by(self.size_locked(token)));

        // Verify page alignment.
        debug_assert!(::page::is_page_rounded(offset as usize));
        debug_assert!(
            ::page::is_page_rounded(len as usize) || (offset + len == self.size_locked(token))
        );

        // `decommit_range()` will call this function only on a VMO with no parent.
        debug_assert!(!self.has_parent_locked(token));

        // unmap all of the pages in this range on all the mapping regions
        // SAFETY: Per `# Safety`, `token` witnesses ownership of `self`'s own lock, and
        // `deferred` was constructed for `self`.
        unsafe {
            self.range_change_update_locked(
                token,
                VmCowRange::new(offset, len),
                RangeChangeOp::Unmap,
                Some(deferred.as_mut()),
            );
        }

        let mut populated_slots_removed: u32 = 0;
        let freed_count = {
            let freed_list = deferred.as_mut().freed_list(self);
            let mut page_remover = BatchPQRemove::new(freed_list);

            let _ =
                self.page_list_locked_mut(token).remove_pages(offset, offset + len, |p, _off| {
                    // Despite there being no `parent`, we must check for parent content markers
                    // here. See the comment on `tree_has_parent_content_markers` for more about
                    // spurious parent content markers.
                    if p.is_page_or_ref() || p.is_parent_content() {
                        populated_slots_removed += 1;
                    }
                    // SAFETY: `p` is a slot of `self.page_list` handed to this closure by
                    // `remove_pages` while `token` proves `self`'s lock is held.
                    unsafe { page_remover.push_content(p) };
                    Status::NEXT
                });
            page_remover.flush();
            page_remover.freed_count() as u64
        };
        if populated_slots_removed > 0 {
            self.continuous_attribution_tracker_locked_mut(token)
                .decrement(populated_slots_removed);
        }

        self.continuous_attribution_validation_assert(token);
        Ok(freed_count)
    }

    /// Releases any pages this VMO can reference from the provided start offset till the end of the
    /// VMO.
    ///
    /// This releases both directly owned pages, as well as pages in hidden parents that may be
    /// considered owned by this VMO.
    /// If applicable this method will update the `parent_limit` to reflect that it has removed any
    /// reference to its parent range, and it can be assumed that upon return that
    /// `parent_limit <= start`.
    /// The caller is responsible for actually freeing the pages, which are returned in
    /// `freed_list`.
    /// If the caller has locked the immediate parent, then it can pass the parent and a token for
    /// its lock in as `parent` to avoid double locking, otherwise if no parent or not locked `None`
    /// can be given.
    ///
    /// Acquires the lock of each ancestor of `self` that it walks into (other than `parent`), so
    /// callers must uphold the locking rules of [`LockedPtr::acquire_raw`] (blockable context, no
    /// spinlocks or active `ChainLockTransaction`, no other ancestor locks held, and under lockdep
    /// every held `VmCowPages` lock must have a lock order below that of each ancestor acquired).
    ///
    /// # Safety
    ///
    /// * `start` must be page aligned and at most the size of `self`.
    /// * `token` must be for the lock of `self`, and the token in `parent` (if any) for the lock
    ///   of the parent it is paired with: a `LockToken` only proves that some `VmCowPages` lock
    ///   is held.
    /// * `parent`, if given, must be the immediate parent of `self`.
    /// * `freed_list` must only later be freed against `self` or another `VmCowPages` in the same
    ///   hierarchy.
    /// * `self` must not be a hidden node, and no reference or cursor into the page list of `self`,
    ///   or into the page list or to the continuous attribution tracker of the parent given in
    ///   `parent` (if any), may be live across the call (obtained before it and used during or
    ///   after it), as for `release_owned_pages_range_locked`.
    #[inline]
    pub(super) unsafe fn release_owned_pages_locked(
        &self,
        token: &mut LockToken<'_, VmCowPagesLockClass>,
        start: u64,
        parent: Option<(&VmCowPages, &LockToken<'_, VmCowPagesLockClass>)>,
        freed_list: Pin<&mut ScopedPageFreedList>,
    ) {
        let len = self.size_locked(token) - start;
        // SAFETY: All but the last clause of the contract of `release_owned_pages_range_locked` are
        // this function's `# Safety`; for the range, `start` is page aligned and at most the size
        // of `self`, which is a multiple of the page size and is where the range ends. For the last
        // clause: the range runs to the end of `self`, so afterwards no part of it can see the
        // parent, as `parent_limit` is at most the size of `self` (the invariant of
        // `VmCowPages::parent_limit`).
        unsafe {
            self.release_owned_pages_range_locked(token, start, len, parent, freed_list);
        }
    }

    /// Similar to `release_owned_pages_locked`, but only releases the specified range, and as such
    /// provides no guarantee on the value of `parent_limit`, with respect to `offset`, requiring
    /// the caller to handle any issues with potential visibility into the parent range and content
    /// that should no longer be referenced.
    ///
    /// More specifically, whereupon the conclusion of `release_owned_pages_locked` it can be
    /// assumed that `parent_limit <= start` it CANNOT be assumed that `parent_limit <= offset`.
    ///
    /// Acquires the lock of each ancestor of `self` that it walks into (other than `parent`), so
    /// callers must uphold the locking rules of [`LockedPtr::acquire_raw`] (blockable context, no
    /// spinlocks or active `ChainLockTransaction`, no other ancestor locks held, and under lockdep
    /// every held `VmCowPages` lock must have a lock order below that of each ancestor acquired).
    ///
    /// # Safety
    ///
    /// * `[offset, offset + len)` must be page aligned and within the size of `self`.
    /// * `token` must be for the lock of `self`, and the token in `parent` (if any) for the lock
    ///   of the parent it is paired with: a `LockToken` only proves that some `VmCowPages` lock
    ///   is held.
    /// * `parent`, if given, must be the immediate parent of `self`.
    /// * `freed_list` must only later be freed against `self` or another `VmCowPages` in the same
    ///   hierarchy.
    /// * `self` must not be a hidden node: content in `self`'s own page list is released without
    ///   looking at a share count, so it must have no other owner.
    /// * No reference or cursor into the page list of `self` may be live across the call (obtained
    ///   before it and used during or after it).
    /// * If `parent` is `Some`, no reference or cursor into the page list of that parent, and no
    ///   reference to its continuous attribution tracker, may be live across the call (obtained
    ///   before it and used during or after it): both are mutated, although the token passed for
    ///   the parent is shared.
    /// * If `self` can still see its parent in part of the released range when this returns (the
    ///   range ends below `parent_limit` and `self` does not use parent content markers), the
    ///   caller must stop that part from seeing the parent, for example by populating it, before it
    ///   is released again: a second release would walk into the hidden ancestors again and
    ///   decrement share counts there for content that `self` has already released.
    // Kept out of line: releasing a range is not on any fast path, and its callers (the dead
    // transition, resize, and supply paths) should not each inline a copy of it.
    #[inline(never)]
    pub(super) unsafe fn release_owned_pages_range_locked(
        &self,
        token: &mut LockToken<'_, VmCowPagesLockClass>,
        offset: u64,
        len: u64,
        parent: Option<(&VmCowPages, &LockToken<'_, VmCowPagesLockClass>)>,
        freed_list: Pin<&mut ScopedPageFreedList>,
    ) {
        debug_assert!(self.lock_is_held());
        debug_assert!(!self.is_hidden());
        debug_assert!(offset <= self.size_locked(token));
        debug_assert!(offset + len <= self.size_locked(token));

        // A `Cell` because the count is shared: the deferred closure below holds a reference to it
        // until this function returns, while the callbacks given to the page list and to the
        // hierarchy walk increment it.
        let populated_slots_removed_from_this = Cell::new(0u32);
        // Must record these to the `continuous_attribution_tracker` before returning.
        let tracker_ptr = self.continuous_attribution_tracker_locked_ptr(token);
        let _do_record = ::zr::defer(|| {
            let removed = populated_slots_removed_from_this.get();
            if removed > 0 {
                // SAFETY: `tracker_ptr` points to `self.continuous_attribution_tracker`
                // (obtained up front so `_do_record` does not borrow `token` across the body),
                // `self`'s lock is held for the entire duration of this function, and no other
                // reference to `self`'s tracker is live when this deferred closure runs on return.
                unsafe { (*tracker_ptr).decrement(removed) };
            }
        });

        let mut page_remover = BatchPQRemove::new(freed_list);

        // If we know that the only pages in this range that need to be freed are from our own page
        // list, and we no longer need to consider our parent, then just remove them.
        if !self.is_parent_hidden_locked(token) || offset >= self.parent_limit_locked(token) {
            if offset == 0 && len == self.size_locked(token) {
                self.page_list_locked_mut(token).remove_all_content(|mut p| {
                    if p.is_page_or_ref() || p.is_parent_content() {
                        populated_slots_removed_from_this
                            .set(populated_slots_removed_from_this.get() + 1);
                    }
                    // SAFETY: `p` is a slot removed from `self`'s page list while `self`'s lock is
                    // held, and `page_remover`'s `freed_list` will be freed against `self`'s
                    // hierarchy per `# Safety`.
                    unsafe { page_remover.push_content(&mut p) };
                });
            } else {
                let _ = self.page_list_locked_mut(token).remove_pages(
                    offset,
                    offset + len,
                    |p, _off| {
                        if p.is_page_or_ref() || p.is_parent_content() {
                            populated_slots_removed_from_this
                                .set(populated_slots_removed_from_this.get() + 1);
                        }
                        // SAFETY: `p` is a slot of `self`'s page list while `self`'s lock is held,
                        // and `page_remover`'s `freed_list` will be freed against `self`'s
                        // hierarchy per `# Safety`.
                        unsafe { page_remover.push_content(p) };
                        Status::NEXT
                    },
                );
            }
            page_remover.flush();
            if page_remover.freed_count() > 0 && self.ever_pinned_locked(token) {
                core::hint::cold_path();
                page_remover.set_delay_reuse();
            }
            // Potentially trim the parent limit to reflect the range that has been freed.
            let parent_limit = self.parent_limit_locked(token);
            if offset + len >= parent_limit {
                self.set_parent_limit_locked(token, cmp::min(parent_limit, offset));
            }
            return;
        }

        let compression = pmm::node().get_page_compression();
        let self_ever_pinned = self.ever_pinned_locked(token);

        // Track whether any page was pushed from an ancestor (`owner != self`) so `on_node_done`
        // flushes `page_remover` before the walk releases that ancestor's lock.
        struct RemoveCtx<'a, 'b> {
            page_remover: &'a mut BatchPQRemove<'b>,
            ancestor_pushed: bool,
        }
        let mut remove_ctx = RemoveCtx { page_remover: &mut page_remover, ancestor_pushed: false };

        // Decrement the share count on all pages, both directly owned by us and shared via our
        // parents, that this node can see, and free any pages with a zero ref count.
        let remove_fn = |ctx: &mut RemoveCtx<'_, '_>,
                         p: &mut VmPageOrMarker,
                         owner: &VmCowPages,
                         _this_offset: u64,
                         _owner_offset: u64| {
            // Handle slots directly in `self` separately: because `self` is a visible node, all
            // content in `self` is exclusively owned (share_count == 0) and can be removed directly
            // without checking share counts, including any markers and parent content markers.
            if ptr::eq(self, owner) {
                if p.is_page_or_ref() || p.is_parent_content() {
                    populated_slots_removed_from_this
                        .set(populated_slots_removed_from_this.get() + 1);
                }
                if p.is_page() && self_ever_pinned {
                    core::hint::cold_path();
                    ctx.page_remover.set_delay_reuse();
                }
                // SAFETY: `p` is a slot of `self`'s page list while `self`'s lock is held,
                // `self`'s lock stays held until `page_remover.flush()` below, and `freed_list`
                // will be freed against `self`'s hierarchy per `# Safety`.
                unsafe { ctx.page_remover.push_content(p) };
                return Status::NEXT;
            }

            if p.is_page() {
                let page = p.page();
                // SAFETY: `page` is in `owner`'s page list (`OBJECT` state) and `owner`'s lock is
                // held per `remove_owned_hierarchy_pages_in_range_locked`'s postcondition.
                let share_count = unsafe { page.get_share_count() };
                if share_count == 0 {
                    // SAFETY: `remove_owned_hierarchy_pages_in_range_locked` holds `owner`'s lock
                    // while invoking this callback, and nothing else borrows `owner`'s attribution
                    // tracker during the callback: for the parent given in `parent` that is this
                    // function's `# Safety`, and any other `owner` here is an ancestor that the
                    // walk locked itself.
                    let mut owner_token = unsafe { LockToken::new() };
                    owner.continuous_attribution_tracker_locked_mut(&mut owner_token).decrement(1);
                    if owner.ever_pinned_locked(&owner_token) {
                        core::hint::cold_path();
                        ctx.page_remover.set_delay_reuse();
                    }
                    ctx.ancestor_pushed = true;
                    // SAFETY: `p` is a slot of `owner`'s page list (`owner` is in `self`'s
                    // hierarchy) with `share_count == 0` while `owner`'s lock is held, and
                    // `ctx.ancestor_pushed` ensures `on_node_done` flushes `ctx.page_remover`
                    // before the walk releases `owner`'s lock.
                    unsafe { ctx.page_remover.push_content(p) };
                } else {
                    // SAFETY: `page` is in `owner`'s page list (`OBJECT` state) and `owner`'s lock
                    // is held.
                    unsafe { page.set_share_count(share_count - 1) };
                }
            } else if p.is_reference() {
                let compression = compression.expect("reference requires page compression");
                // SAFETY: `p.reference()` is a valid compressed reference in `owner`'s page list
                // and `owner`'s lock is held.
                let share_count = unsafe { compression.get_metadata(p.reference()) };
                if share_count == 0 {
                    // SAFETY: `remove_owned_hierarchy_pages_in_range_locked` holds `owner`'s lock
                    // while invoking this callback, and nothing else borrows `owner`'s attribution
                    // tracker during the callback: for the parent given in `parent` that is this
                    // function's `# Safety`, and any other `owner` here is an ancestor that the
                    // walk locked itself.
                    let mut owner_token = unsafe { LockToken::new() };
                    owner.continuous_attribution_tracker_locked_mut(&mut owner_token).decrement(1);
                    // SAFETY: `p` is a reference slot of `owner`'s page list (`owner` is in
                    // `self`'s hierarchy) with `share_count == 0` while `owner`'s lock is held;
                    // `push_content` frees references immediately without buffering in `pages`.
                    unsafe { ctx.page_remover.push_content(p) };
                } else {
                    // SAFETY: `p.reference()` is a valid compressed reference in `owner`'s page
                    // list and `owner`'s lock is held.
                    unsafe { compression.set_metadata(p.reference(), share_count - 1) };
                }
            } else if p.is_marker() {
                if p.marker_share_count() == 0 {
                    // SAFETY: `p` is a marker slot of `owner`'s page list; `push_content` empties
                    // it without buffering in `pages`.
                    unsafe { ctx.page_remover.push_content(p) };
                } else {
                    p.decrement_marker_share_count();
                }
            }
            Status::NEXT
        };
        let on_node_done = |ctx: &mut RemoveCtx<'_, '_>, owner: &VmCowPages| {
            if ctx.ancestor_pushed {
                debug_assert!(!ptr::eq(self, owner));
                ctx.page_remover.flush();
                ctx.ancestor_pushed = false;
            }
        };
        // SAFETY: `remove_fn` only mutates the `p` handed to it and
        // `owner.continuous_attribution_tracker`, without accessing `owner`'s `page_list` other
        // than through `p`. Per `# Safety` no reference or cursor into the page list of `self`, or
        // of the parent given in `parent`, is live across this call, and this function holds none
        // of its own here. Also per `# Safety`, `token` and the token in `parent` are for the locks
        // of `self` and of that parent.
        let status = unsafe {
            self.remove_owned_hierarchy_pages_in_range_locked(
                token,
                &mut remove_ctx,
                remove_fn,
                on_node_done,
                offset,
                len,
                parent,
            )
        };
        debug_assert!(status.is_ok());

        if self.node_has_parent_content_markers() {
            // Any parent content markers for the pages that we removed the reference counts for
            // need to be separately removed.
            let _ = self.page_list_locked_mut(token).remove_pages(
                offset,
                offset + len,
                |slot, _off| {
                    debug_assert!(slot.is_parent_content());
                    populated_slots_removed_from_this
                        .set(populated_slots_removed_from_this.get() + 1);
                    *slot = VmPageOrMarker::empty();
                    Status::NEXT
                },
            );
        }

        // This node can no longer see into its parent in the range we just released.
        debug_assert!(offset < self.parent_limit_locked(token));
        if offset + len >= self.parent_limit_locked(token) {
            self.set_parent_limit_locked(token, offset);
        }

        page_remover.flush();
    }

    /// Attempts to commit a range of pages.
    ///
    /// This has three kinds of return status:
    /// * `Ok(())` => The whole range was successfully committed and `range.len` is returned as the
    ///   committed length.
    /// * `Err(Status::SHOULD_WAIT)` => A partial (potentially 0) range was committed (returned as
    ///   the committed length) and the passed in `page_request` should be waited on before retrying
    ///   the commit operation. The portion that was successfully committed does not need to be
    ///   retried.
    /// * `Err(_)` => Any other error, the number of pages committed is undefined.
    ///
    /// The `range.offset` and `range.len` are assumed to be page aligned and within the range of
    /// `size`. May acquire ancestor `VmCowPages` locks via [`Self::get_lookup_cursor_locked`], so
    /// callers must uphold its locking rules.
    ///
    /// # Safety
    ///
    /// * `token` must be for the lock of `self`.
    /// * `range` must be page-aligned.
    /// * `deferred` must have been constructed for `self`.
    /// * `page_request` must not hold an active request.
    /// * `self` must be `LifeCycle::Alive` and must not be a hidden node.
    /// * No reference into `self.page_list` may be live across the call, and this must not be
    ///   called from a callback of a raw traversal of `self.page_list` (see
    ///   [`Self::begin_add_page_locked`]).
    ///
    /// # Safety-usable invariant
    ///
    /// The returned length is a multiple of `page::SIZE` and `<= range.len`. If the status is
    /// `Ok(())`, the length is `range.len` and `page_request` holds no active request.
    #[inline(never)]
    pub unsafe fn commit_range_locked(
        &self,
        token: &mut LockToken<'_, VmCowPagesLockClass>,
        range: VmCowRange,
        mut deferred: Pin<&mut DeferredOps<'_>>,
        page_request: Pin<&MultiPageRequest>,
    ) -> (Result<(), Status>, u64) {
        self.assert_canary();
        debug_assert!(self.lock_is_held());
        ltracef!("offset {:#x}, len {:#x}\n", range.offset, range.len);

        debug_assert!(range.is_page_aligned());
        debug_assert!(range.is_bounded_by(self.size_locked(token)));
        self.continuous_attribution_validation_assert(token);

        // If this vmo has a direct page source, then the source will provide the backing memory.
        // For children that eventually depend on a page source, we skip preallocating memory to
        // avoid potentially overallocating pages if something else touches the vmo while we're
        // blocked on the request. Otherwise we optimize things by preallocating all the pages.
        stack_pin_init!(let page_list = VmPageDoublyLinkedList::new());
        if !self.root_has_page_source() {
            // make a pass through the list to find out how many pages we need to allocate
            let mut count = (range.len / (::page::SIZE as u64)) as usize;
            let _ = self.page_list_locked(token).for_every_page_in_range(
                range.offset,
                range.end(),
                |p, _off| {
                    if p.is_page() {
                        count -= 1;
                    }
                    Status::NEXT
                },
            );

            if count == 0 {
                return (Ok(()), range.len);
            }

            let status = pmm::alloc_pages(count, self.pmm_alloc_flags(), page_list.as_mut());
            // Ignore Status::SHOULD_WAIT since the loop below will fall back to a page by page
            // allocation, allowing us to wait for single pages should we need to.
            if let Err(err) = status
                && err != Status::SHOULD_WAIT
            {
                core::hint::cold_path();
                return (Err(err), 0);
            }
        }

        // SAFETY: `page_list` is pinned on the stack and never moved; consuming `page_list` into a
        // raw pointer here avoids aliasing `&mut VmPageDoublyLinkedList` between `_list_cleanup`
        // and `cursor.give_alloc_list`.
        let page_list_ptr = NonNull::from(unsafe { page_list.get_unchecked_mut() });
        let _list_cleanup = ::zr::defer(|| {
            // SAFETY: Two operations. `&mut *page_list_ptr.as_ptr()`: `page_list_ptr` points to the
            // list that `stack_pin_init!` declared above. That declaration precedes this guard, so
            // the list is still live when this runs, and nothing else accesses it then: the only
            // other user, `cursor`, is declared in the inner block below and has been dropped.
            // `Pin::new_unchecked`: the list was pinned in place and is never moved; it is dropped
            // in place, after this guard has run.
            let page_list = unsafe { Pin::new_unchecked(&mut *page_list_ptr.as_ptr()) };
            if !page_list.is_empty() {
                // SAFETY: `page_list` only contains non-loaned pages allocated above when
                // `!self.root_has_page_source()`, which are exclusively owned valid allocated
                // pages not in any page queue, freed in initialized, blockable, non-interrupt
                // `ThreadState::Running` context with no spinlocks, thread lock, local scheduler
                // `queue_lock_`, or conflicting current `Thread`/`SchedulerState` reference held.
                unsafe { self.free_pages(page_list) };
            }
        });

        let start_offset = range.offset;
        let end = range.end();
        let (status, committed_len) = {
            stack_try_pin_init!(
                // SAFETY: Per `# Safety`, `token` is for `self`'s lock, `range` is page-aligned,
                // and `self` is alive and not hidden.
                let cursor = unsafe { self.get_lookup_cursor_locked(token, range) }
            );
            let mut cursor = match cursor {
                Ok(cursor) => cursor,
                Err(err) => {
                    core::hint::cold_path();
                    return (Err(err), 0);
                }
            };
            // Commit represents an explicit desire to have pages and should not be deduped back to
            // the zero page.
            cursor.as_mut().disable_zero_fork();
            // SAFETY: `page_list_ptr` points to `page_list`, which is only accessed by `cursor`
            // until `clear_alloc_list` below, and every page in it was returned by
            // `pmm::alloc_pages` in the `ALLOC` state.
            unsafe { cursor.as_mut().give_alloc_list(page_list_ptr) };

            let mut status = Ok(());
            let mut offset = start_offset;
            while offset < end {
                // SAFETY: Per `# Safety` `deferred` was made for `self` and `page_request` has no
                // active request on entry (and the loop breaks on the first error, before a request
                // made by `require_owned_page` could be overwritten). `(end - offset) / page::SIZE`
                // is non-zero (since `offset < end` and both are page-aligned) and equals the
                // number of pages remaining in `cursor`. Per `# Safety` no reference into
                // `self.page_list`, the page list of the target of `cursor`, is live, and this is
                // not called from a callback of a raw traversal of it.
                let result = unsafe {
                    cursor.as_mut().require_owned_page(
                        false,
                        (end - offset) / (::page::SIZE as u64),
                        deferred.as_mut(),
                        page_request,
                        None,
                    )
                };

                if let Err(err) = result {
                    status = Err(err);
                    break;
                }
                offset += ::page::SIZE as u64;
            }
            // Record how much we were able to process.
            let committed_len = offset - start_offset;

            // Clear the alloc list from the cursor and let `_list_cleanup` free any remaining
            // pages.
            cursor.as_mut().clear_alloc_list();
            (status, committed_len)
        };

        self.continuous_attribution_validation_assert(token);
        (status, committed_len)
    }

    /// Resizes the range of this cow pages. `s` must be a multiple of the page size.
    ///
    /// Acquires `self.lock()`, and can acquire the `paged_vmo_lock` of the page source at the root
    /// of `self`'s hierarchy and the locks of other nodes in that hierarchy. Callers must not hold
    /// `self.lock()`, the lock of any other `VmCowPages`, or that `paged_vmo_lock`, and must be in
    /// a blockable thread context with no spinlocks held and no active `ChainLockTransaction`.
    ///
    /// # Safety
    ///
    /// * `self` must not be a hidden node.
    /// * `s` must be page-aligned and `<= VmPageList::MAX_SIZE`.
    pub unsafe fn resize(&self, s: u64) -> Result<(), Status> {
        self.assert_canary();

        ltracef!("vmcp {:p}, size {}\n", self, s);

        stack_pin_init!(let deferred = DeferredOps::new(self));
        // In the case where we are shrinking any child limits may need to be updated, but the
        // locking order requires their locks to be acquired without our lock held, and so we do
        // this after dropping the main lock, but before any pages are freed from the deferred ops.
        // See the comment and checks where this is set to true for details on the correctness.
        let mut update_child_limits = false;
        {
            #[rustfmt::skip]
            ksync::lock!(let mut guard = self
                .lock_ref()
                .lock_policy_with::<CriticalMutexOrderedPolicy>(self.lock_order() as usize));
            let token = guard.as_mut().token_mut();

            // make sure everything is aligned before we get started
            debug_assert!(::page::is_page_rounded(self.size_locked(token) as usize));
            debug_assert!(::page::is_page_rounded(s as usize));

            // see if we're shrinking or expanding the vmo
            if s < self.size_locked(token) {
                // shrinking
                let start = s;
                let end = self.size_locked(token);
                let len = end - start;

                // bail if there are any pinned pages in the range we're trimming
                if self.any_pages_pinned_locked(token, start, len as usize) {
                    core::hint::cold_path();
                    return Err(Status::BAD_STATE);
                }

                // unmap all of the pages in this range on all the mapping regions
                // SAFETY: `guard` holds `self`'s own lock, and `deferred` was constructed for
                // `self`.
                unsafe {
                    self.range_change_update_locked(
                        token,
                        VmCowRange::new(start, len),
                        RangeChangeOp::Unmap,
                        Some(deferred.as_mut()),
                    );
                }

                // Resolve any outstanding page requests tracked by the page source that are now
                // out-of-bounds.
                if let Some(page_source) = self.page_source() {
                    // Tell the page source that any non-resident pages that are now out-of-bounds
                    // were supplied, to ensure that any reads of those pages get woken up.
                    self.invalidate_read_requests_locked(token, start, len);

                    // If DIRTY requests are supported, also tell the page source that any
                    // non-Dirty pages that are now out-of-bounds were dirtied (without actually
                    // dirtying them), to ensure that any threads blocked on DIRTY requests for
                    // those pages get woken up.
                    if self.page_source_type() == PageSourceType::UserPager
                        && page_source.should_trap_dirty_transitions()
                    {
                        self.invalidate_dirty_requests_locked(token, start, len);
                    }
                }

                // If pager-backed and the new size falls partway in an interval, we will need to
                // clip the interval.
                if self.page_source_type() == PageSourceType::UserPager {
                    // Check if the first populated slot we find in the now-invalid range is an
                    // interval end.
                    let mut interval_end = u64::MAX;
                    let status = self.page_list_locked(token).for_every_page_in_range(
                        start,
                        end,
                        |p, off| {
                            if p.is_interval_end() {
                                interval_end = off;
                            }
                            // We found the first populated slot. Stop the traversal.
                            Status::STOP
                        },
                    );
                    debug_assert!(status.is_ok());

                    if interval_end != u64::MAX {
                        let status = self.page_list_locked_mut(token).clip_interval_end(
                            interval_end,
                            interval_end - start + (::page::SIZE as u64),
                        );
                        if let Err(err) = status {
                            core::hint::cold_path();
                            debug_assert_eq!(err, Status::NO_MEMORY);
                            return Err(err);
                        }
                    }
                }

                // Clip the parent limit and release any pages, if any, in this node or the parents.
                //
                // It should never exceed this node's size, either the current size (which is `end`)
                // or the new size (which is `start`).
                debug_assert!(self.parent_limit_locked(token) <= end);

                // SAFETY: `token` is from the guard on `self`'s lock taken above. `deferred` was
                // constructed for `self`, so `deferred.freed_list(self)` will be freed against
                // `self`. Per `# Safety`, `self` is not a hidden node and `start` (`s`) is
                // page-aligned, and this branch is only taken when it is below the size of `self`.
                // No reference or cursor into `self`'s page list is live here, and `parent` is
                // `None`.
                unsafe {
                    self.release_owned_pages_locked(
                        token,
                        start,
                        None,
                        deferred.as_mut().freed_list(self),
                    );
                }

                // If the tail of a parent disappears, the children shouldn't be able to see that
                // region again, even if the parent is later reenlarged. So update the children's
                // parent limits.
                if self.children_list_len_locked(token) != 0 {
                    // The only scenario where we can have children is if this is a pager backed
                    // hierarchy, in which case the DeferredOps constructed at the top of this
                    // function holds the pager hierarchy lock (`paged_vmo_lock`), which is held
                    // over all resize, clone, fault, and read/write operations in the hierarchy.
                    // Due to this lock being held we know that, even once the VMO lock is dropped,
                    // no resize operation to reenlarge can occur until after we have completed
                    // updating the child limits.
                    //
                    // In the window before child `parent_limit`s are updated, a child lookup can
                    // still walk up to us beyond our new size. Lookups do not check an ancestor's
                    // size, so if we are the page-source root an empty slot here would generate a
                    // page request instead of providing a zero page. However, any lookup that can
                    // generate a page request or mutate content (e.g. page faults, reads, writes,
                    // commits, clone creation) must first construct a DeferredOps, acquiring the
                    // same `paged_vmo_lock`, and so cannot run until our child limits are updated.
                    // Lookups that do not take that lock (e.g. `lookup_readable_locked`,
                    // `page_would_read_zero_locked`, and `promote_range_for_reclamation` via
                    // `maybe_page`) only inspect existing content and never generate page requests.
                    // Because `release_owned_pages_locked` above already released our pages beyond
                    // the new size and trimmed our own `parent_limit` to at most the new size,
                    // those lookups observe no content past the new size, the same as once child
                    // `parent_limit`s are updated.
                    assert!(self.root_has_page_source());
                    update_child_limits = true;
                }
            } else if s > self.size_locked(token) {
                // Check that this VMOs new size would not cause it to overflow if projected onto
                // the root.
                if self.root_parent_offset_locked(token).checked_add(s).is_none() {
                    core::hint::cold_path();
                    return Err(Status::INVALID_ARGS);
                }
                // expanding
                // figure the starting and ending page offset that is affected
                let start = self.size_locked(token);
                let end = s;
                let len = end - start;

                // inform all our children or mapping that there's new bits
                // SAFETY: `guard` holds `self`'s own lock, and `deferred` was constructed for
                // `self`.
                unsafe {
                    self.range_change_update_locked(
                        token,
                        VmCowRange::new(start, len),
                        RangeChangeOp::Unmap,
                        Some(deferred.as_mut()),
                    );
                }

                // If pager-backed, need to insert a dirty zero interval beyond the old size.
                if self.page_source_type() == PageSourceType::UserPager {
                    let status = self.page_list_locked_mut(token).add_zero_interval(
                        start,
                        end,
                        ZeroRangeDirtyState::Dirty,
                    );
                    if let Err(err) = status {
                        core::hint::cold_path();
                        debug_assert_eq!(err, Status::NO_MEMORY);
                        return Err(err);
                    }
                }
            }

            // save bytewise size
            self.set_size_locked(token, s);

            // We were able to successfully resize. Mark as modified.
            self.mark_modified_locked(token);

            self.continuous_attribution_validation_assert(token);
        }
        // Now that the lock is dropped, check if we need to update the child limits before the
        // DeferredOps get finalized. When iterating over our children it is important that we
        // iterate precisely over *all* of our children and exactly our direct children (i.e. not
        // our children's children). The TreeWalkCursor is able to provide these guarantees in this
        // case since clone creation is serialized with the page_source_lock in the DeferredOps,
        // just like here.
        // Serializing the clone calls with resize ensures that any child we are iterating cannot
        // move down in the tree and gain a new parent, which happens when a hidden node needs to
        // be inserted. The deletion path is not an issue since if the node we are iterating at
        // gets deleted then the cursor will just move to its sibling (or get deleted if no
        // sibling), which is the behavior that we want anyway.
        if update_child_limits {
            self.resize_update_child_limits(s);
        }
        Ok(())
    }

    /// Updates the parent limits of the direct children of `self` after a shrinking resize to `s`
    /// has dropped the lock of `self`, which must not be held.
    // `#[cold]` and out of line: only a shrinking resize of a node that has children gets here,
    // and this keeps the `TreeWalkCursor` out of the stack frame of every other resize.
    #[cold]
    #[inline(never)]
    fn resize_update_child_limits(&self, s: u64) {
        // Use a TreeWalkCursor to walk all our children.
        // A child's parent limit will also limit that child's descendants' views into this node,
        // so this method only needs to touch the direct children.
        TreeWalkCursor::with(self, |mut cursor| {
            // Go to the first child, if we still have one.
            if cursor.as_mut().next_child() {
                // Update this child and all its siblings.
                loop {
                    let (cur, cur_token) = cursor.as_mut().cur_mut();
                    // Ensure that we are only modifying direct descendants.
                    debug_assert!(cur.parent_locked(cur_token).is_some_and(|p| ptr::eq(p, self)));
                    let limit = clamped_limit(
                        cur.parent_offset_locked(cur_token),
                        cur.parent_limit_locked(cur_token),
                        s,
                    );
                    cur.set_parent_limit_locked(cur_token, limit);
                    if !cursor.as_mut().next_sibling() {
                        break;
                    }
                }
            }
        });
    }

    /// Looks up and zeroes a pinned page at `offset` in a direct user-pager-backed VMO.
    ///
    /// Looking up through a `LookupCursor` ensures that we request a dirty transition if needed by
    /// the pager before zeroing. May acquire ancestor `VmCowPages` locks via `LookupCursor`, so
    /// callers must uphold [`Self::get_lookup_cursor_locked`]'s locking rules.
    ///
    /// # Safety
    ///
    /// * `_token` must be for the lock of `self`.
    /// * `offset` must be page-aligned and within `self`'s size, and `self.page_list` must hold
    ///   the pinned page `slot_page` at `offset`.
    /// * `deferred` must have been constructed for `self`.
    /// * `page_request` must not hold an active request.
    /// * `self` must be `LifeCycle::Alive`, directly backed by a user pager, and not a hidden
    ///   node.
    /// * No reference into `self.page_list` may be live across the call.
    #[cold]
    #[inline(never)]
    unsafe fn zero_pinned_user_pager_page_locked(
        &self,
        _token: &LockToken<'_, VmCowPagesLockClass>,
        offset: u64,
        slot_page: VmPagePtr,
        deferred: Pin<&mut DeferredOps<'_>>,
        page_request: Pin<&MultiPageRequest>,
    ) -> Result<(), Status> {
        // SAFETY: Per `# Safety`, `_token` proves `self`'s lock is held for as long as `cursor`
        // exists. `cursor` is only used for the `require_owned_page` call below and is then
        // dropped, so nothing else changes a page list, parent link, parent limit, or size while
        // it is used. `offset` is page-aligned and within `self`'s size, and `self` is alive and
        // not hidden.
        stack_pin_init!(let cursor = unsafe {
            LookupCursor::new(self, VmCowRange::new(offset, ::page::SIZE as u64))
        });
        // SAFETY: `deferred` was constructed for `self`, `1` is non-zero and at most the 1-page
        // window of `cursor`, and `page_request` has no active request. Per `# Safety` no
        // reference into `self.page_list` is live, and the slot of `self` at `offset`, where
        // `cursor` is, holds the pinned page `slot_page`. A pinned page is not loaned (a loaned
        // page cannot be pinned, see `VmPage::is_loaned`), so the condition of
        // `require_owned_page` for a call from a callback of a raw traversal of `self.page_list`
        // is met.
        let result =
            unsafe { cursor.as_mut().require_owned_page(true, 1, deferred, page_request, None) }?;
        debug_assert_eq!(result.page, slot_page);
        // Zero the page we looked up.
        // SAFETY: `result.page` is a valid allocated page in `self.page_list` with a writable
        // physmap mapping.
        unsafe { zero_page_paddr(result.page.paddr()) };
        Ok(())
    }

    /// Specialized internal version of [`Self::zero_pages_locked`] that only operates for a VMO
    /// with a user pager.
    ///
    /// `dirty_track` can be set to `true` if any zeroes inserted are to be treated as Dirty,
    /// otherwise they are not dirty tracked.
    ///
    /// Returns the number of bytes that were actually zeroed, which may be nonzero even if the
    /// returned status is an error. May acquire ancestor `VmCowPages` locks via
    /// [`Self::get_lookup_cursor_locked`], so callers must uphold its locking rules.
    ///
    /// # Safety
    ///
    /// * `token` must be for the lock of `self`.
    /// * `range` must be page-aligned.
    /// * `deferred` must have been constructed for `self`.
    /// * `page_request` must not hold an active request.
    /// * `self` must be `LifeCycle::Alive` and must not be a hidden node.
    /// * No reference into `self.page_list` may be live across the call, and this must not be
    ///   called from a callback of a raw traversal of `self.page_list`: it runs such a traversal
    ///   itself, which erases empty nodes, and adds zero intervals to the list.
    #[inline(never)]
    unsafe fn zero_pages_direct_user_pager_locked(
        &self,
        token: &mut LockToken<'_, VmCowPagesLockClass>,
        range: VmCowRange,
        dirty_track: bool,
        mut deferred: Pin<&mut DeferredOps<'_>>,
        page_request: Pin<&MultiPageRequest>,
    ) -> (Result<(), Status>, u64) {
        // Validate inputs.
        debug_assert!(range.is_page_aligned());
        debug_assert!(range.is_bounded_by(self.size_locked(token)));
        debug_assert!(self.page_source_type() == PageSourceType::UserPager);

        // Give us easier names for our range.
        let start = range.offset;
        let end = range.end();

        let mut processed_len: u64 = 0;

        if start == end {
            return (Ok(()), processed_len);
        }

        // If we're not asked to dirty track, we will need to drop pages, because if a page is
        // present it is going to be in one of the dirty tracked states (Clean, Dirty,
        // AwaitingClean). So check for any pinned pages first.
        if !dirty_track && self.any_pages_pinned_locked(token, start, (end - start) as usize) {
            core::hint::cold_path();
            return (Err(Status::BAD_STATE), processed_len);
        }

        // Unmap any page that is touched by this range in any of our, or our children's, mapping
        // regions. We do this on the assumption we are going to be able to free pages either
        // completely or by turning them into markers and it's more efficient to unmap once in bulk
        // here.
        // SAFETY: Per `# Safety`, `token` witnesses ownership of `self`'s own lock, and
        // `deferred` was constructed for `self`.
        unsafe {
            self.range_change_update_locked(
                token,
                range,
                RangeChangeOp::Unmap,
                Some(deferred.as_mut()),
            );
        }

        // Inserting zero intervals can modify the page list such that new nodes are added and
        // deleted. So we cannot safely insert zero intervals while iterating the page list. The
        // pattern we follow here is:
        // 1. Traverse the page list to find a range that can be represented by a zero interval
        //    instead.
        // 2. When such a range is found, break out of the traversal, and insert the zero interval.
        // 3. Advance past the zero interval we inserted and resume the traversal from there, until
        //    we've covered the entire range.

        // The start offset at which to start the next traversal loop.
        let mut next_start_offset = start;
        // Dirty state for zero intervals we insert.
        let required_state =
            if dirty_track { ZeroRangeDirtyState::Dirty } else { ZeroRangeDirtyState::Untracked };
        let page_source =
            self.page_source().expect("zero_pages_direct_user_pager_locked requires a page source");
        #[derive(Copy, Clone, Default)]
        struct ZeroIntervalState {
            add_zero_interval: bool,
            start: u64,
            end: u64,
            replace_page: bool,
            overwrite_interval: bool,
        }
        loop {
            // Track whether we find ourselves in a zero interval.
            let mut in_interval = false;
            // The start of the zero interval if we are in one.
            let mut interval_start = next_start_offset;
            let prev_start_offset = next_start_offset;
            // State tracking information for inserting a new zero interval.
            let state = Cell::new(ZeroIntervalState::default());

            let page_list_ptr = self.page_list_locked_ptr(token);
            let per_page = |mut p: NonNull<VmPageOrMarker>, off: u64| {
                // SAFETY: `p` points to a live slot in the current node of `self.page_list`, and
                // no other reference to the slot is live.
                let slot = unsafe { p.as_ref() };
                // We cannot have references in pager-backed VMOs.
                debug_assert!(!slot.is_reference());

                // If this is a page, see if we can remove it and absorb it into a zero interval.
                if slot.is_page() {
                    let slot_page = slot.page();
                    // SAFETY: `slot_page` is in `self.page_list` in the `OBJECT` state under
                    // `self`'s lock.
                    if unsafe { slot_page.get_pin_count() } > 0 {
                        core::hint::cold_path();
                        debug_assert!(dirty_track);
                        // Cannot remove this page if it is pinned. Lookup the page and zero it.
                        // Looking up ensures that we request dirty transition if needed by the
                        // pager.
                        // SAFETY: Per `# Safety`, `token` is for `self`'s lock, `self` is alive,
                        // directly user-pager backed, and not hidden, `deferred` was constructed
                        // for `self`, and `page_request` has no active request (any error aborts
                        // the traversal and returns). `slot_page` is the pinned page at `off` in
                        // `self.page_list`. No reference into `self.page_list` is live: per
                        // `# Safety` none is live across this function, and `slot` is not used
                        // after this call.
                        if let Err(err) = unsafe {
                            self.zero_pinned_user_pager_page_locked(
                                token,
                                off,
                                slot_page,
                                deferred.as_mut(),
                                page_request,
                            )
                        } {
                            return err;
                        }
                        processed_len += ::page::SIZE as u64;
                        next_start_offset = off + (::page::SIZE as u64);
                        return Status::NEXT;
                    }
                    // Break out of the traversal. We can release the page and add a zero interval
                    // instead.
                    state.set(ZeroIntervalState {
                        add_zero_interval: true,
                        start: off,
                        end: off,
                        replace_page: true,
                        overwrite_interval: false,
                    });
                    return Status::STOP;
                }

                // Otherwise this is a marker or zero interval, in which case we already have
                // zeroes, but we might need to change the dirty state.
                debug_assert!(slot.is_marker() || slot.is_interval_zero());
                if slot.is_interval_start() {
                    // Track the interval start so we know how much to add to processed_len later.
                    interval_start = off;
                    in_interval = true;
                    if slot.zero_interval_dirty_state() != required_state {
                        // If we find the matching end, we will update state.end with the correct
                        // offset. Do not terminate the traversal yet.
                        state.set(ZeroIntervalState {
                            add_zero_interval: true,
                            start: interval_start,
                            end: u64::MAX,
                            replace_page: false,
                            overwrite_interval: true,
                        });
                    }
                } else if slot.is_interval_end() {
                    if slot.zero_interval_dirty_state() != required_state {
                        state.set(ZeroIntervalState {
                            add_zero_interval: true,
                            start: if in_interval { interval_start } else { u64::MAX },
                            end: off,
                            replace_page: false,
                            overwrite_interval: true,
                        });
                        return Status::STOP;
                    }
                    // Add the range from interval start to end.
                    processed_len += off + (::page::SIZE as u64) - interval_start;
                    in_interval = false;
                } else {
                    // This is either a single interval slot or a marker. Terminate the traversal
                    // to overwrite with a zero interval if:
                    //  - this is an interval slot with a different dirty state, OR
                    //  - this is a marker and we're asked to not dirty track, since a marker is a
                    //    clean zero page.
                    // SAFETY: `p` points to a live slot in `self.page_list` with no other
                    // reference to it (`slot` is not used below).
                    let slot_mut = unsafe { p.as_mut() };
                    if slot_mut.is_marker() && !dirty_track {
                        // Release the marker so that it can be replaced by a gap by the traversal
                        // loop first, where the new zero interval will then be added.
                        *slot_mut = VmPageOrMarker::empty();
                    }
                    if slot_mut.is_empty()
                        || (slot_mut.is_interval_slot()
                            && slot_mut.zero_interval_dirty_state() != required_state)
                    {
                        state.set(ZeroIntervalState {
                            add_zero_interval: true,
                            start: off,
                            end: off,
                            replace_page: false,
                            overwrite_interval: slot_mut.is_interval_slot(),
                        });
                        return Status::STOP;
                    }
                    processed_len += ::page::SIZE as u64;
                }
                next_start_offset = off + (::page::SIZE as u64);
                Status::NEXT
            };
            let per_gap = |gap_start: u64, gap_end: u64| {
                // This gap will be replaced with a zero interval. Invalidate any read requests in
                // this range. Since we have just validated that this is a gap in the page list we
                // can directly call `on_pages_supplied`, instead of iterating through the gaps
                // using `invalidate_read_requests_locked`.
                page_source.on_pages_supplied(gap_start, gap_end - gap_start);
                // We have found a new zero interval to insert. Break out of the traversal.
                state.set(ZeroIntervalState {
                    add_zero_interval: true,
                    start: gap_start,
                    end: gap_end - (::page::SIZE as u64),
                    replace_page: false,
                    overwrite_interval: false,
                });
                Status::STOP
            };
            // SAFETY: Per `# Safety`, `token` is for `self`'s lock and `page_list_ptr` carries raw
            // `KCell`/`UnsafeCell` provenance (not derived from `&mut VmPageList`), with no
            // reference into `self.page_list` live across the call. When a pinned page is
            // encountered, `zero_pinned_user_pager_page_locked` calls
            // `LookupCursor::require_owned_page` with the slot of `self` at that offset holding
            // the pinned page, which is not loaned (a loaned page cannot be pinned, see
            // `VmPage::is_loaned`). Per the `# Safety-usable invariant` of `require_owned_page`
            // that call inserts no node into `self.page_list`, removes none from it, and creates
            // no `&mut VmPageList` or `&mut VmPageListNode` into it. Interval additions and
            // overwrites happen only after the traversal stops, and no slot pointer is used after
            // `per_page` returns. No reference into the list made during a call of a callback is
            // kept after that call returns.
            let status = unsafe {
                VmPageList::remove_pages_and_iterate_gaps_ptr(
                    page_list_ptr,
                    prev_start_offset,
                    end,
                    per_page,
                    per_gap,
                )
            };
            // Bubble up any errors from LookupCursor.
            if let Err(err) = status {
                core::hint::cold_path();
                return (Err(err), processed_len);
            }

            let mut state = state.get();
            // Add any new zero interval.
            if state.add_zero_interval {
                let status = if state.replace_page {
                    debug_assert_eq!(state.start, state.end);
                    let page = self
                        .page_list_locked_mut(token)
                        .replace_page_with_zero_interval(state.start, required_state);
                    // SAFETY: `page` was just released from `self.page_list` under `self`'s lock.
                    debug_assert_eq!(unsafe { page.get_pin_count() }, 0);
                    // SAFETY: Per `# Safety` `token` is for `self`'s lock. `page` was just
                    // released from `self.page_list` (in the `OBJECT` state and still in the page
                    // queues), and `deferred` was constructed for `self`.
                    unsafe { self.remove_page_locked(token, page, deferred.as_mut()) };
                    self.continuous_attribution_tracker_locked_mut(token).decrement(1);
                    Ok(())
                } else if state.overwrite_interval {
                    let old_start = (state.start != u64::MAX).then_some(state.start);
                    let old_end = (state.end != u64::MAX).then_some(state.end);
                    if state.start == u64::MAX {
                        state.start = next_start_offset;
                    }
                    if state.end == u64::MAX {
                        state.end = end - (::page::SIZE as u64);
                    }
                    self.page_list_locked_mut(token).overwrite_zero_interval(
                        old_start,
                        old_end,
                        state.start,
                        state.end,
                        required_state,
                    )
                } else {
                    self.page_list_locked_mut(token).add_zero_interval(
                        state.start,
                        state.end + (::page::SIZE as u64),
                        required_state,
                    )
                };
                if let Err(err) = status {
                    core::hint::cold_path();
                    debug_assert_eq!(err, Status::NO_MEMORY);
                    return (Err(err), processed_len);
                }
                processed_len += state.end - state.start + (::page::SIZE as u64);
                next_start_offset = state.end + (::page::SIZE as u64);
            } else {
                // Handle the last partial interval. Or the case where we did not advance
                // `next_start_offset` at all, which can only happen if the range fell entirely
                // inside an interval.
                if in_interval || next_start_offset == prev_start_offset {
                    // If the range fell entirely inside an interval, verify that it was indeed a
                    // zero interval.
                    debug_assert!(
                        next_start_offset != prev_start_offset
                            || self
                                .page_list_locked(token)
                                .is_offset_in_zero_interval(next_start_offset)
                    );
                    // If entirely inside an interval, we have one of two possibilities:
                    //  (1) The interval is already in `required_state` in which case we don't need
                    //      to do anything.
                    //  (2) The interval is not in `required_state`. We do not expect this case in
                    //      practice, so instead of splitting up a zero interval in the middle just
                    //      to change its dirty state, claim that we processed the range.
                    processed_len += end - interval_start;
                    next_start_offset = end;
                }
            }
            // Ensure we're making progress.
            debug_assert!(next_start_offset > prev_start_offset);
            if next_start_offset >= end {
                break;
            }
        }

        self.continuous_attribution_validation_assert(token);
        (Ok(()), processed_len)
    }

    /// Specialized internal version of [`Self::zero_pages_locked`] that only operates for
    /// pager-backed VMOs backed by non-user pagers.
    ///
    /// `range` must be page-aligned and within the size of `self`. Both are only `debug_assert!`ed.
    ///
    /// # Safety
    ///
    /// * `token` must be for the lock of `self`.
    /// * `self` must be contiguous (`PageSourceType::Contiguous`). This relies on a contiguous VMO
    ///   holding nothing but pages: every populated slot in `range` is zeroed as a page, and both
    ///   that `self` is contiguous and that a slot holds a page are only `debug_assert!`ed.
    #[inline(never)]
    unsafe fn zero_pages_contiguous(
        &self,
        token: &LockToken<'_, VmCowPagesLockClass>,
        range: VmCowRange,
    ) {
        debug_assert!(range.is_bounded_by(self.size_locked(token)));
        debug_assert!(range.is_page_aligned());
        debug_assert!(!self.is_root_source_user_pager_backed());
        debug_assert!(self.page_source_type() == PageSourceType::Contiguous);

        // The presence of a `page_source` is inferred from `PageSourceType::Contiguous`.
        debug_assert!(self.page_source().is_some());
        // If there is a direct page source, there is no parent.
        debug_assert!(!self.has_parent_locked(token));

        // There is no need to call `range_change_update_locked` since we do not add or
        // remove any pages.

        // Gaps already represent zero, so we do not need to handle them.
        let status = self.page_list_locked(token).for_every_page_in_range(
            range.offset,
            range.end(),
            #[inline(always)]
            |p, _off| {
                // Contiguous VMOs only contain pages.
                debug_assert!(p.is_page());
                // SAFETY: Per `# Safety`, `self` is contiguous, so the slot holds a valid
                // `VmPage` in `self.page_list` while `self`'s lock is held, with a valid writable
                // physical page in the physmap.
                unsafe { zero_page_paddr(p.page().paddr()) };
                Status::NEXT
            },
        );

        debug_assert!(status.is_ok());
    }

    /// Decrements the CoW share count on the hidden ancestor owning the content (page, compressed
    /// reference, or zero marker) at `offset`, removing it if its share count is zero. If there is
    /// no content, or if the owner is not a hidden node, this function does nothing.
    ///
    /// May acquire ancestor `VmCowPages` locks via [`Self::get_lookup_cursor_locked`], so callers
    /// must uphold its locking rules.
    ///
    /// # Safety
    ///
    /// * `token` must be for the lock of `self`.
    /// * `offset` must be page-aligned and within `self`'s size, and the walk to find content at
    ///   `offset` must pass `self` (the slot in `self` is empty in a pager-backed hierarchy, or a
    ///   parent content marker in an anonymous hierarchy), so `self` holds a counted CoW share on
    ///   any page, reference, or zero marker owned by a hidden ancestor at `offset`.
    /// * `deferred` must have been constructed for `self`.
    /// * `self` must be `LifeCycle::Alive` and must not be a hidden node.
    #[inline(never)]
    unsafe fn decrement_potential_ancestor_locked(
        &self,
        token: &mut LockToken<'_, VmCowPagesLockClass>,
        mut deferred: Pin<&mut DeferredOps<'_>>,
        offset: u64,
    ) -> Result<(), Status> {
        stack_try_pin_init!(
            // SAFETY: Per `# Safety`, `token` is for `self`'s lock, `offset` is page-aligned and
            // within `self`'s size (so the 1-page range is valid), and `self` is alive and not
            // hidden.
            let cursor = unsafe {
                self.get_lookup_cursor_locked(token, VmCowRange::new(offset, ::page::SIZE as u64))
            }
        );
        let mut cursor = match cursor {
            Ok(cursor) => cursor,
            Err(status) => {
                core::hint::cold_path();
                return Err(status);
            }
        };
        cursor.as_mut().establish_cursor();

        // Caller promises that `offset` references content in a parent or ancestor of the current
        // node, so the following assertion is valid.
        debug_assert!(cursor.is_cursor_valid() && !cursor.target_is_owner());
        let Some(owner_cursor) = cursor.owner_cursor else {
            return Ok(());
        };
        let has_ref_count =
            cursor.cursor_is_page() || cursor.cursor_is_reference() || cursor.cursor_is_marker();
        if !has_ref_count {
            return Ok(());
        }
        let this_cursor = cursor.as_mut().project();
        let owner_info = this_cursor.owner_info.project();
        let owner_offset = *owner_info.owner_offset;
        let (owner, owner_token) = owner_info.owner.locked_mut();
        if !owner.is_hidden() {
            return Ok(());
        }
        // SAFETY: `owner_token` comes from the `LockedPtr` that holds `owner`'s lock.
        // `owner_cursor` carries mutable provenance from `VmPageListCursor::current_ptr()` and
        // points to the page, reference, or zero marker slot (checked by `has_ref_count`) at
        // `owner_offset` in `owner`'s page list; no reference into that page list is live, and
        // `cursor` is dropped immediately after this call without reusing the slot. A page in a
        // locked node's page list is in the `OBJECT` state and in the page queues, and a reference
        // belongs to `pmm::node()`'s `VmCompression`. `owner.is_hidden()` was checked above, and
        // loaned pages are restricted by `can_borrow` to direct user-pager root VMOs, so a page in
        // a hidden node is never loaned. Per `# Safety`, `self` holds a counted CoW share on
        // `owner`'s content at `offset`, and `deferred` was constructed for `self` in the same
        // hierarchy as `owner`.
        unsafe {
            owner.decrement_cow_content_share_count(
                owner_token,
                owner_cursor,
                owner_offset,
                deferred.as_mut().freed_list(self),
                pmm::node().get_page_compression(),
            );
        }
        Ok(())
    }

    /// Specialized internal version of [`Self::zero_pages_locked`] that only operates for a
    /// VMO where there is no direct `page_source`.
    ///
    /// May acquire ancestor `VmCowPages` locks via [`Self::decrement_potential_ancestor_locked`],
    /// so callers must uphold [`Self::get_lookup_cursor_locked`]'s locking rules.
    ///
    /// # Safety
    ///
    /// * `token` must be for the lock of `self`.
    /// * `range` must be page-aligned.
    /// * `deferred` must have been constructed for `self`.
    /// * `self` must be `LifeCycle::Alive` and must not be a hidden node.
    /// * No reference into `self.page_list` may be live across the call, and this must not be
    ///   called from a callback of a raw traversal of `self.page_list`: it runs such a traversal
    ///   itself, which erases empty nodes, and inserts nodes for gaps (see
    ///   [`Self::begin_add_page_locked`]).
    #[inline(never)]
    unsafe fn zero_pages_no_direct_page_source_locked(
        &self,
        token: &mut LockToken<'_, VmCowPagesLockClass>,
        range: VmCowRange,
        mut deferred: Pin<&mut DeferredOps<'_>>,
        _page_request: Pin<&MultiPageRequest>,
    ) -> (Result<(), Status>, u64) {
        debug_assert!(range.is_bounded_by(self.size_locked(token)));
        debug_assert!(range.is_page_aligned());

        // If the VMO is directly backed by a page source, it should be zeroed by
        // `zero_pages_contiguous` or `zero_pages_direct_user_pager_locked`.
        debug_assert!(self.page_source().is_none());

        // Since there is no direct `page_source`, it is always safe to decommit zero
        // pages.
        debug_assert!(self.can_decommit_zero_pages());

        // This function tries to zero pages as optimally as possible for most cases, so we attempt
        // increasingly expensive actions only if certain preconditions do not allow us to perform
        // the cheaper action. Broadly speaking, the sequence of actions that are attempted are as
        // follows.
        //  1) Try to decommit each page if the VMO allows it and doing so doesn't expose content in
        //     the parent (if any) that shouldn't be visible.
        //  2) Otherwise, if this is a child VMO and there is no committed page yet, allocate a zero
        //     page.
        //  3) Otherwise, look up the page, faulting it in if necessary, and zero the page. If the
        //     page source needs to supply or dirty track the page, a page request is initialized
        //     and we return early with `Status::SHOULD_WAIT`. The caller is expected to wait on the
        //     page request, and then retry. On the retry, we should be able to look up the page
        //     successfully and zero it.

        // Give us easier names for our range.
        let start = range.offset;
        let end = range.end();

        // Read once here and not at each use: the gap callback of the traversal below runs while
        // `per_page` holds the token mutably, so it cannot read them itself. Nothing this function
        // calls changes the parent link or the parent limit of `self` while its lock is held.
        let has_parent = self.has_parent_locked(token);
        let parent_limit = self.parent_limit_locked(token);
        // Helper closure to determine if this VMO can see parent contents at offset, or if a
        // length is specified as well in the range [offset, offset + length).
        let can_see_parent = |offset: u64, length: u64| -> bool {
            if !has_parent {
                return false;
            }
            offset < parent_limit && offset + length <= parent_limit
        };

        // Replace the page or reference in `slot_ptr` at `offset` with a zero marker in place.
        // If there is parent content, it must not be from a hidden owner.
        let replace_with_marker =
            |token: &mut LockToken<'_, VmCowPagesLockClass>,
             deferred: &mut Pin<&mut DeferredOps<'_>>,
             offset: u64,
             slot_ptr: NonNull<VmPageOrMarker>| {
                debug_assert!(has_parent && !self.node_has_parent_content_markers());
                // Remove any page that could be hanging around in the slot and replace it with a
                // marker in place, avoiding a redundant B-tree lookup or `&mut VmPageList` borrow.
                // SAFETY: `slot_ptr` is the live page/reference slot at `offset` in
                // `self.page_list`, with no other reference to the slot live.
                let mut transaction = unsafe {
                    self.begin_add_page_with_slot_locked(
                        token,
                        offset,
                        slot_ptr,
                        CanOverwriteSlot::PageOrRef,
                    )
                }
                // Absent bugs, `begin_add_page_with_slot_locked` on an existing page/ref slot with
                // `CanOverwriteSlot::PageOrRef` cannot fail.
                .expect("begin_add_page_with_slot_locked on existing page/ref slot");
                // SAFETY: `transaction` was begun on `self` just above with no intervening
                // page-list operation, `VmPageOrMarker::marker()` is neither a page nor a
                // reference, and `deferred` is `None`. No reference to the slot, to its node or to
                // the list is live: per `# Safety` none is live across this function, this closure
                // holds none, and `per_page`, which calls it, does not use its reference to the
                // slot again once it has called this closure.
                let mut released_page = unsafe {
                    self.complete_add_page_locked(
                        token,
                        &mut transaction,
                        VmPageOrMarker::marker(),
                        None,
                    )
                };
                // Free the old page.
                if released_page.is_page() {
                    let page = released_page.release_page();
                    // SAFETY: Per `# Safety` `token` is for `self`'s lock. `page` was just
                    // released from `self.page_list` (so it is in the `OBJECT` state and still in
                    // the page queues), and `deferred` was constructed for `self`.
                    unsafe { self.remove_page_locked(token, page, deferred.as_mut()) };
                } else if released_page.is_reference() {
                    // SAFETY: `released_page` was just released from `self.page_list` under
                    // `self`'s lock.
                    unsafe { free_reference(released_page.release_reference()) };
                }
            };

        let zeroed_len = Cell::new(0u64);

        let mut already_unmapped = false;
        let do_unmap = |token: &LockToken<'_, VmCowPagesLockClass>,
                        already_unmapped: &mut bool,
                        deferred: &mut Pin<&mut DeferredOps<'_>>,
                        zeroed_len: u64| {
            if !*already_unmapped {
                *already_unmapped = true;
                // Let's apply the range change to the entire remaining range, which may be more
                // efficient than repeatedly unmapping smaller ranges (and doing the associated
                // mapping walk).
                // SAFETY: Per `# Safety`, `token` witnesses ownership of `self`'s own lock, and
                // `deferred` was constructed for `self`.
                unsafe {
                    self.range_change_update_locked(
                        token,
                        range.trimmed_from_start(zeroed_len),
                        RangeChangeOp::Unmap,
                        Some(deferred.as_mut()),
                    );
                }
            }
        };

        // Main page list traversal loop to remove any existing pages / markers, zero existing
        // pages, and also insert any new markers / zero pages in gaps as applicable. We use the
        // `VmPageList` traversal helper here instead of iterating over each offset in the range so
        // we can efficiently skip over gaps if possible.
        let mut status = Ok(());
        let mut current_start = start;
        struct GapState {
            found_gap: bool,
            gap_start: u64,
            gap_end: u64,
        }
        while status.is_ok() && current_start < end {
            let mut state = GapState { found_gap: false, gap_start: 0, gap_end: 0 };
            let page_list_ptr = self.page_list_locked_ptr(token);
            let per_page = |mut slot_ptr: NonNull<VmPageOrMarker>, offset: u64| {
                // SAFETY: `slot_ptr` points to a live slot in the current node of
                // `self.page_list`, and no other reference to the slot is live.
                let slot = unsafe { slot_ptr.as_ref() };

                // We don't expect intervals in non pager-backed VMOs.
                debug_assert!(!slot.is_interval());

                if slot.is_marker() {
                    // The slot is already zero.
                    zeroed_len.set(zeroed_len.get() + (::page::SIZE as u64));
                    return Status::NEXT;
                }

                // SAFETY: Any page in `slot` is in `self.page_list` in the `OBJECT` state under
                // `self`'s lock.
                if slot.is_page() && unsafe { slot.page().get_pin_count() } > 0 {
                    core::hint::cold_path();
                    let page = slot.page();
                    // Loaned pages cannot be pinned.
                    // SAFETY: `page` is in `self.page_list` under `self`'s lock.
                    debug_assert!(!unsafe { page.is_loaned() });
                    // SAFETY: `page` is a valid allocated physical page in `self.page_list` with a
                    // valid writable physical page in the physmap.
                    unsafe { zero_page_paddr(page.paddr()) };
                    zeroed_len.set(zeroed_len.get() + (::page::SIZE as u64));
                    return Status::NEXT;
                }

                if slot.is_reference() && !self.is_root_source_user_pager_backed() {
                    // We have a reference in an anonymous hierarchy, so we can just free it. Since
                    // a compressed reference wasn't mapped in the first place, we don't have to do
                    // an unmap here.
                    debug_assert!(self.node_has_parent_content_markers());
                    self.continuous_attribution_tracker_locked_mut(token).decrement(1);
                    // SAFETY: `slot_ptr` is a live slot in `self.page_list` with no other
                    // reference (`slot` is not used below), and the released reference belongs to
                    // the global compressor under `self`'s lock.
                    unsafe { free_reference(slot_ptr.as_mut().release_reference()) };
                    zeroed_len.set(zeroed_len.get() + (::page::SIZE as u64));
                    return Status::NEXT;
                }

                // All of the below cases require us to invalidate the mappings of the affected
                // pages.
                do_unmap(token, &mut already_unmapped, &mut deferred, zeroed_len.get());

                if slot.is_page() && !self.is_root_source_user_pager_backed() {
                    // We have a page in an anonymous hierarchy, so we can just remove the content.
                    debug_assert!(self.node_has_parent_content_markers());
                    self.continuous_attribution_tracker_locked_mut(token).decrement(1);
                    // SAFETY: `slot_ptr` is a live slot in `self.page_list` with no other
                    // reference (`slot` is not used below).
                    let page = unsafe { slot_ptr.as_mut().release_page() };
                    // SAFETY: Per `# Safety` `token` is for `self`'s lock. `page` was just
                    // released from `self.page_list` (in the `OBJECT` state and still in the page
                    // queues), and `deferred` was constructed for `self`.
                    unsafe { self.remove_page_locked(token, page, deferred.as_mut()) };
                    zeroed_len.set(zeroed_len.get() + (::page::SIZE as u64));
                    return Status::NEXT;
                }

                if slot.is_page_or_ref() {
                    // We have a page in a pager-backed hierarchy, so markers are needed to
                    // indicate zero.
                    debug_assert!(
                        self.is_root_source_user_pager_backed()
                            && !self.node_has_parent_content_markers()
                    );
                    replace_with_marker(token, &mut deferred, offset, slot_ptr);
                    zeroed_len.set(zeroed_len.get() + (::page::SIZE as u64));
                    return Status::NEXT;
                }

                // We handled all of the other node types, so this must be a parent content marker.
                // These only appear in non- user pager hierarchies.
                debug_assert!(
                    slot.is_parent_content()
                        && !self.is_root_source_user_pager_backed()
                        && self.node_has_parent_content_markers()
                );
                // We will no longer be referencing potential content in the parent or ancestor
                // node after we remove the parent content marker. We must decrement any share
                // count we have on that content.
                // SAFETY: Per `# Safety`, `token` is for `self`'s lock, `deferred` was constructed
                // for `self`, and `self` is alive and not hidden. `offset` is a slot offset within
                // `self`'s size, and the slot in `self` is a parent content marker in an anonymous
                // hierarchy, so the walk passes `self` and `self` holds a counted CoW share on any
                // hidden ancestor content.
                if let Err(err) = unsafe {
                    self.decrement_potential_ancestor_locked(token, deferred.as_mut(), offset)
                } {
                    return err;
                }
                // An empty slot is safe to represent zero in non- user pager hierarchies.
                self.continuous_attribution_tracker_locked_mut(token).decrement(1);
                // SAFETY: `slot_ptr` points to the live slot at `offset` in `self.page_list` with
                // no other reference (`slot` is not used after `debug_assert!` above, and
                // `decrement_potential_ancestor_locked`'s `LookupCursor` has been dropped).
                unsafe { *slot_ptr.as_mut() = VmPageOrMarker::empty() };
                zeroed_len.set(zeroed_len.get() + (::page::SIZE as u64));
                Status::NEXT
            };
            // SAFETY: Per `# Safety`, `token` is for `self`'s lock and `page_list_ptr` carries raw
            // `KCell`/`UnsafeCell` provenance (not derived from `&mut VmPageList`), with no
            // reference into `self.page_list` live across the call. `do_unmap` only performs
            // read-only `for_every_page_in_range` reads of `self.page_list` if `self` has pinned
            // pages; `replace_with_marker` modifies only the passed `slot_ptr` in place via
            // `begin_add_page_with_slot_locked` + `complete_add_page_locked`;
            // `decrement_potential_ancestor_locked` performs only a read-only lookup in
            // `self.page_list` before mutating an ancestor's page list; and gap insertion runs
            // after the traversal stops. Neither callback inserts/erases B-tree nodes,
            // materializes `&mut VmPageList` or `&mut VmPageListNode`, or uses a slot pointer
            // after `per_page` returns. No reference into the list made during a call of a
            // callback is kept after that call returns.
            status = unsafe {
                VmPageList::remove_pages_and_iterate_gaps_ptr(
                    page_list_ptr,
                    current_start,
                    end,
                    per_page,
                    #[inline(always)]
                    |gap_start: u64, gap_end: u64| {
                        if self.node_has_parent_content_markers() {
                            // Gaps are already zero when using parent content markers.
                            zeroed_len.set(zeroed_len.get() + (gap_end - gap_start));
                            return Status::NEXT;
                        }

                        // Since the node doesn't have parent content markers, and the current node
                        // isn't hidden, we must be in a user pager hierarchy.
                        debug_assert!(self.is_root_source_user_pager_backed());

                        // If empty slots imply zeroes, and the gap does not see parent contents, we
                        // already have zeroes.
                        if !can_see_parent(gap_start, gap_end - gap_start) {
                            zeroed_len.set(zeroed_len.get() + (gap_end - gap_start));
                            return Status::NEXT;
                        }

                        // `can_see_parent` implies that there is a `parent`.
                        debug_assert!(has_parent);

                        // Need to examine each offset in the gap to determine the action to
                        // perform. As this might modify the page list exit out of this iteration to
                        // ensure we do not corrupt the iterators.
                        state.found_gap = true;
                        state.gap_start = gap_start;
                        state.gap_end = gap_end;
                        Status::STOP
                    },
                )
            };
            if status.is_err() || !state.found_gap {
                break;
            }
            // Assuming gap processing goes well resume processing from the end of the gap next time
            // around.
            current_start = state.gap_end;

            // Process the gap found in the previous iteration.
            for offset in (state.gap_start..state.gap_end).step_by(::page::SIZE) {
                // First see if we can simply get done with an empty slot in the page list.
                if can_see_parent(offset, ::page::SIZE as u64) {
                    // Inform potential mappings of the marker we are inserting.
                    do_unmap(token, &mut already_unmapped, &mut deferred, zeroed_len.get());

                    // Begin the page list addition transaction. This is fallible and will
                    // allocate the slot/node.
                    // SAFETY: Per `# Safety`, `token` is for the lock of `self`, no reference into
                    // `self.page_list` is live across this function, and it is not called from a
                    // callback of a raw traversal of `self.page_list`. Its own raw traversal above
                    // has returned, and it holds no reference into the list here.
                    let begun = unsafe {
                        self.begin_add_page_locked(token, offset, CanOverwriteSlot::PageOrRef)
                    };
                    let mut page_transaction = match begun {
                        Ok(tx) => tx,
                        Err(err) => {
                            core::hint::cold_path();
                            status = Err(err);
                            break;
                        }
                    };

                    // Decrement the share count on the potential ancestor page, reference, or
                    // marker.
                    // SAFETY: Per `# Safety`, `token` is for `self`'s lock, `deferred` was
                    // constructed for `self`, and `self` is alive and not hidden. `offset` is a
                    // page-aligned gap offset within `self`'s size in a user-pager hierarchy
                    // without parent content markers, and `begin_add_page_locked` left the slot
                    // empty until completion, so the walk passes `self` and `self` holds a counted
                    // CoW share on any hidden ancestor content.
                    status = unsafe {
                        self.decrement_potential_ancestor_locked(token, deferred.as_mut(), offset)
                    };
                    if status.is_ok() {
                        // Infallibly complete the transaction by inserting the zero marker.
                        // SAFETY: `page_transaction` was begun on `self` above and
                        // `decrement_potential_ancestor_locked` only mutates an ancestor's page
                        // list (not `self`'s), so `page_transaction` remains active and valid.
                        // Per `# Safety` no reference to the slot, to its node or to the list is
                        // live across this function, and it holds none here.
                        let old = unsafe {
                            self.complete_add_page_locked(
                                token,
                                &mut page_transaction,
                                VmPageOrMarker::marker(),
                                None,
                            )
                        };
                        debug_assert!(old.is_empty());
                    } else {
                        core::hint::cold_path();
                        // SAFETY: `page_transaction` was begun on `self` above with no mutating
                        // page-list operation on `self` since. The slot may be empty, in which
                        // case its node can be erased: per `# Safety` no reference into
                        // `self.page_list` is live across this function and it is not called from
                        // a callback of a raw traversal of `self.page_list`; its own raw traversal
                        // above has returned, and it holds no reference into the list here.
                        unsafe { self.cancel_add_page_locked(token, &mut page_transaction) };
                        break;
                    }
                }

                zeroed_len.set(zeroed_len.get() + (::page::SIZE as u64));
            }
        }

        self.continuous_attribution_validation_assert(token);
        (status, zeroed_len.get())
    }

    /// Zeroes `range` so that after successful completion all pages in the range read as zeros.
    ///
    /// The mechanism used to achieve this is not guaranteed to decommit, but it will try to.
    /// `range` must be page aligned offsets within the range of the object. `dirty_track`
    /// specifies whether the range being zeroed subscribes to dirty tracking, if `true` the range
    /// will start out as dirty. `dirty_track` only has meaning if the VMO supports dirty tracking,
    /// otherwise it is ignored.
    ///
    /// Returns a status code, and the number of bytes that were actually zeroed.
    /// This may be nonzero even if the returned status is an error.
    ///
    /// The returned status is one of the following:
    ///  * `Ok(())` => The whole range was successfully zeroed.
    ///  * `Err(Status::SHOULD_WAIT)` => The caller needs to wait on the `page_request` and then
    ///    retry the operation. The caller may advance the start offset by the number of zeroed
    ///    bytes before retrying.
    ///  * Any other error code indicates a failure to zero a part of the range or the whole
    ///    range.
    ///
    /// May acquire ancestor `VmCowPages` locks via [`Self::get_lookup_cursor_locked`], so callers
    /// must uphold its locking rules (holding `self`'s lock with
    /// `CriticalMutexOrderedPolicy(self.lock_order())` and holding no ancestor locks).
    ///
    /// # Safety
    ///
    /// * `token` must be for the lock of `self`.
    /// * `range` must be page-aligned.
    /// * `deferred` must have been constructed for `self`.
    /// * `page_request` must not hold an active request.
    /// * `self` must be `LifeCycle::Alive` and must not be a hidden node.
    /// * No reference into `self.page_list` may be live across the call, and this must not be
    ///   called from a callback of a raw traversal of `self.page_list` (see
    ///   [`Self::begin_add_page_locked`]).
    pub unsafe fn zero_pages_locked(
        &self,
        token: &mut LockToken<'_, VmCowPagesLockClass>,
        range: VmCowRange,
        dirty_track: bool,
        deferred: Pin<&mut DeferredOps<'_>>,
        page_request: Pin<&MultiPageRequest>,
    ) -> (Result<(), Status>, u64) {
        self.assert_canary();
        debug_assert!(self.lock_is_held());

        debug_assert!(range.is_bounded_by(self.size_locked(token)));
        debug_assert!(range.is_page_aligned());
        // This function is only valid on a visible node as it will not handle zeroing children.
        debug_assert!(!self.is_hidden());

        // If the VMO is directly backed by a user pager, it should be the root
        // VMO of the hierarchy.
        debug_assert!(
            self.page_source_type() == PageSourceType::Anonymous
                || self.page_source_type() == PageSourceType::Contiguous
                || !self.has_parent_locked(token)
        );

        // The methods we call below will call `range_change_update_locked` themselves if
        // needed.

        if self.page_source_type() == PageSourceType::Contiguous {
            // `zero_pages_contiguous` always succeeds.
            // SAFETY: Per `# Safety` `token` is for the lock of `self`, and `self` is contiguous:
            // its `page_source_type()` was checked just above.
            unsafe { self.zero_pages_contiguous(token, range) };
            return (Ok(()), range.len);
        }

        if self.page_source_type() == PageSourceType::UserPager {
            // We can perform efficient zeroing by inserting dirty zero intervals.
            // Handle this case separately.
            // SAFETY: `token`, `range`, `deferred` and `page_request` are passed on as they are,
            // and the callee's clauses for them, for `self` (`LifeCycle::Alive` and not hidden),
            // and for `self.page_list` match this function's `# Safety`.
            return unsafe {
                self.zero_pages_direct_user_pager_locked(
                    token,
                    range,
                    dirty_track,
                    deferred,
                    page_request,
                )
            };
        }

        // We already handled the non-user-pager and user-pager backed cases, so
        // there must be no pager.
        debug_assert!(
            self.page_source().is_none() && self.page_source_type() == PageSourceType::Anonymous
        );
        // SAFETY: Per `# Safety`, `token` is for the lock of `self`, `range` is page-aligned,
        // `deferred` was constructed for `self`, and the callee's clauses on `self`
        // (`LifeCycle::Alive` and not hidden) and `self.page_list` match this function's
        // `# Safety`.
        unsafe {
            self.zero_pages_no_direct_page_source_locked(token, range, deferred, page_request)
        }
    }

    /// Takes pages in `range` from `self` into `pages` starting at `splice_offset`, returning the
    /// status and the number of bytes processed; see `VmObject::take_pages`.
    ///
    /// May return `Err(Status::SHOULD_WAIT)` if `page_request` is filled out and needs waiting on.
    /// In this case the returned length might be less than `range.len`.
    ///
    /// The returned length is always the amount of `range.len` that has been processed to allow for
    /// gradual progress of calls, and will always equal `range.len` if `Ok(())` is returned.
    /// Similarly `splice_offset` indicates the base offset in `pages` where the content should be
    /// inserted.
    ///
    /// `page_request` must not hold an active request.
    ///
    /// # Safety
    ///
    /// * `range` must be page-aligned.
    /// * `self` must remain `LifeCycle::Alive` for the duration of the call and must not be a
    ///   hidden node.
    /// * This acquires `DeferredOps::new(self)` (which may acquire the root page source's
    ///   `paged_vmo_lock`), `self.lock()`, and the lock of each ancestor of `self` in turn, and
    ///   dropping its `DeferredOps` can acquire the lock of `self` again and the locks of other
    ///   nodes in `self`'s hierarchy (the children that the range update walks). The caller must
    ///   be in a blockable thread context with no spinlocks held and no active
    ///   `ChainLockTransaction`, and must not hold `self.lock()`, the lock of any other
    ///   `VmCowPages`, or (if `self.root_has_page_source()`) the root page source's
    ///   `paged_vmo_lock`.
    /// * `pages` must be initialized and not yet finalized, and its length must be
    ///   `splice_offset + range.len`. The pages taken are bounded by the length of `pages`, while
    ///   the bounds check, the pin check and the unmap here cover only `range`.
    ///
    /// # Safety-usable invariant
    ///
    /// The returned length is page-aligned and at most `range.len`. On `Err(Status::SHOULD_WAIT)`,
    /// `pages` is left initialized and not finalized.
    #[inline(never)]
    pub(in crate::vm) unsafe fn take_pages(
        &self,
        range: VmCowRange,
        splice_offset: u64,
        mut pages: Pin<&mut VmPageSpliceList>,
        page_request: Pin<&MultiPageRequest>,
    ) -> (Result<(), Status>, u64) {
        self.assert_canary();

        debug_assert!(range.is_page_aligned());

        stack_pin_init!(let deferred = DeferredOps::new(self));
        #[rustfmt::skip]
        ksync::lock!(let mut guard = self
            .lock_ref()
            .lock_policy_with::<CriticalMutexOrderedPolicy>(self.lock_order() as usize));
        let token = guard.as_mut().token_mut();

        if !range.is_bounded_by(self.size_locked(token)) {
            core::hint::cold_path();
            pages.finalize();
            return (Err(Status::OUT_OF_RANGE), 0);
        }

        if self.page_source().is_some() {
            core::hint::cold_path();
            pages.finalize();
            return (Err(Status::NOT_SUPPORTED), 0);
        }

        if self.any_pages_pinned_locked(token, range.offset, range.len as usize) {
            core::hint::cold_path();
            pages.finalize();
            return (Err(Status::BAD_STATE), 0);
        }

        // SAFETY: `guard` holds `self`'s own lock (witnessed by `token`), and we only read the
        // mapping cache policy without calling `RefPtr::from_ref` or `RefPtr::add_ref`.
        if let Some(paged) = unsafe { self.get_paged_backlink_locked(token) }
            // SAFETY: `paged` is `self`'s paged backlink so it shares `self`'s object lock, which
            // `token` witnesses.
            && unsafe { paged.vmo().get_mapping_cache_policy_locked(token) } != ARCH_MMU_FLAG_CACHED
        {
            core::hint::cold_path();
            pages.finalize();
            return (Err(Status::BAD_STATE), 0);
        }

        // On the assumption of success, unmap the entire range we are going to process. This
        // ensures that in the unlikely event of a failure midway through the unmap of the portion
        // that was modified is not lost.
        // SAFETY: `guard` holds `self`'s own lock (witnessed by `token`), `range` is page-aligned
        // per `# Safety`, and `any_pages_pinned_locked` above returned false so no kernel-mapped
        // pages exist in `range`. `deferred` was constructed for `self`.
        unsafe {
            self.range_change_update_locked(
                token,
                range,
                RangeChangeOp::Unmap,
                Some(deferred.as_mut()),
            );
        }

        let compression = pmm::node().get_page_compression();

        // If we do not have a parent, and the page splice list is empty, then we can use
        // `add_pages_from` to directly move the page list nodes into the splice list. It is
        // possible to both have no parent and not have an empty splice list if the parent was
        // concurrently closed while performing this operation, in which case as it is an
        // infrequent race condition we fall through to the less efficient code below.
        if !self.has_parent_locked(token) && pages.is_empty() && splice_offset == 0 {
            let mut found_page = false;
            let mut populated_slots_removed = 0u32;
            let status = pages.add_pages_from(
                #[inline(always)]
                |src, dst, _| {
                    found_page = true;
                    // Splice lists do not support page intervals.
                    assert!(!src.is_interval());
                    // Despite there being no `parent`, we must check for parent content markers
                    // here. See the comment on `tree_has_parent_content_markers` for more about
                    // spurious parent content markers.
                    if src.is_page_or_ref() || src.is_parent_content() {
                        populated_slots_removed += 1;
                    }
                    if src.is_parent_content() {
                        *src = VmPageOrMarker::empty();
                        return;
                    }
                    if src.is_page() {
                        let page = src.page();
                        // SAFETY: `page` is in `self.page_list` in the `OBJECT` state under
                        // `self`'s lock.
                        debug_assert!(unsafe { page.get_pin_count() } == 0);
                        // Cannot be taking pages from a pager backed VMO, hence cannot be taking a
                        // loaned page.
                        // SAFETY: `page` is in `self.page_list` under `self`'s lock.
                        debug_assert!(!unsafe { page.is_loaned() });
                        // SAFETY: `page` is in `self.page_list` under `self`'s lock and in the
                        // page queues.
                        unsafe { pmm_page_queues().remove(page) };
                    } else if src.is_reference() {
                        // A regular reference we can move is permitted in the `VmPageSpliceList`,
                        // it is up to the receiver of the pages to reject or otherwise deal with
                        // them. A temporary reference we need to turn back into its page so we can
                        // move it.
                        let compression =
                            compression.expect("reference cannot exist without page compression");
                        // SAFETY: `guard` holds the lock of `self`, and `src.reference()` is in
                        // `self`'s page list, so it is a valid reference of `pmm::node()`'s
                        // `VmCompression`, which `compression` is, and `self` is the VMO that owns
                        // it. If it is the temporary reference then it is in use: the compressor
                        // only has it in a page list while it is (see `VmCompressor`).
                        if let Some(maybe_page) =
                            unsafe { maybe_decompress_reference(compression, src.reference()) }
                        {
                            core::hint::cold_path();
                            // Don't insert the page in the page queues, since we're trying to
                            // remove the pages, just update the page list reader for `take_pages`
                            // below.
                            let ref_ = src.swap_reference_for_page(maybe_page);
                            assert!(compression.is_temp_reference(ref_));
                        }
                    }
                    *dst = mem::replace(src, VmPageOrMarker::empty());
                },
                self.page_list_locked_mut(token),
                range.offset,
            );

            // If we did not find any pages, we could either be entirely inside a gap or an
            // interval. Make sure we're not inside an interval; checking a single offset for
            // membership should suffice.
            assert!(
                found_page
                    || !self.page_list_locked(token).is_offset_in_zero_interval(range.offset)
            );

            if populated_slots_removed > 0 {
                self.continuous_attribution_tracker_locked_mut(token)
                    .decrement(populated_slots_removed);
            }
            self.continuous_attribution_validation_assert(token);
            if let Err(status) = status {
                core::hint::cold_path();
                debug_assert!(status == Status::NO_MEMORY);
                return (Err(status), 0);
            }

            return (Ok(()), range.len);
        }

        // Removing pages is performed in a loop to more easily handle a couple of potential edge
        // cases. If the VMO has a pager backed parent then any gaps in our page list may presently
        // be seen as non zero content, but need to be zero after taking. To achieve this we can
        // perform copy-on-write on the gap, giving us both pages we can take, and page list node
        // slots we can insert markers into. However, we need to perform a new iteration in order
        // to rewalk these offsets that are now committed. Having a loop therefore allows us to
        // populate the gap, and then restart the operation, potentially repeatedly if there are
        // multiple gaps in the overall range.
        //
        // `taken_len` is a `Cell` because `remove_page_callback` sets it on error while the loop
        // body also sets and reads it.
        let taken_len = Cell::new(0u64);
        let mut processed = 0u64;
        loop {
            let mut populated_slots_removed = 0u32;
            // The token is borrowed from `guard` for the body of the iteration only, so that it can
            // be borrowed again below to record the removed slots, on every way out of the body.
            // The body evaluates to the result to return if it ends the operation early.
            let early_result: Option<(Result<(), Status>, u64)> = 'iter: {
                let token = guard.as_mut().token_mut();
                // Helper method that is compatible with being given to
                // `VmPageList::remove_pages_ptr` that moves contents into the splice list, and
                // replaces it with zero content. On error sets `taken_len` with the current offset.
                let mut remove_page_callback = |token: &mut LockToken<'_, VmCowPagesLockClass>,
                                                deferred: Pin<&mut DeferredOps<'_>>,
                                                pages: Pin<&mut VmPageSpliceList>,
                                                mut slot_ptr: NonNull<VmPageOrMarker>,
                                                offset: u64|
                 -> Status {
                    // SAFETY: `slot_ptr` points to the live slot at `offset` in `self.page_list`,
                    // and no `&mut` to the slot or `self.page_list` is live.
                    let slot_ref = unsafe { slot_ptr.as_ref() };
                    if slot_ref.is_marker() {
                        // Already zero. Can leave a gap, which is implied zero, in the splice list.
                        return Status::NEXT;
                    }
                    if slot_ref.is_parent_content() {
                        stack_try_pin_init!(
                            // SAFETY: The callers of this closure pass the token of `guard`, which
                            // holds the lock of `self`. `offset` is a slot offset, so the range is
                            // page-aligned and one page long. Per `# Safety` `self` is alive and
                            // not hidden, and the conditions for acquiring the locks of its
                            // ancestors hold for this call, within which the cursor is used and
                            // dropped.
                            let cursor = unsafe {
                                self.get_lookup_cursor_locked(
                                    token,
                                    VmCowRange::new(offset, ::page::SIZE as u64),
                                )
                            }
                        );
                        let cursor = match cursor {
                            Ok(cursor) => cursor,
                            Err(status) => {
                                core::hint::cold_path();
                                taken_len.set(offset - range.offset);
                                return status;
                            }
                        };
                        // SAFETY: The callers of this closure pass this function's `deferred`,
                        // which was constructed for `self`, the VMO `cursor` was made for. No
                        // reference into `self.page_list` is live: this function acquired the lock
                        // of `self` itself, so nothing above it holds one, it holds none, and
                        // `slot_ref` is not used after the check above. This closure is a callback
                        // of a raw traversal of `self.page_list`, which `require_owned_page`
                        // permits here: the slot at `offset`, where `cursor` is, holds a parent
                        // content marker (checked above) and `self` has no page source (checked at
                        // the top of this function). The remaining preconditions of
                        // `require_owned_page` are not safety matters: `1` is non-zero and fits in
                        // the 1-page window of `cursor`, and `page_request` has no active request
                        // (iteration stops on `Status::SHOULD_WAIT`, and the recovery
                        // `remove_pages_ptr` below only visits slots already populated with owned
                        // pages).
                        let result = unsafe {
                            cursor.require_owned_page(true, 1, deferred, page_request, None)
                        };
                        let result = match result {
                            Ok(result) => result,
                            Err(status) => {
                                core::hint::cold_path();
                                taken_len.set(offset - range.offset);
                                return status;
                            }
                        };
                        // SAFETY: The `# Safety-usable invariant` of `require_owned_page` applies:
                        // `self`, the target of `cursor`, has no page source (checked at the top
                        // of this function) and its slot at `offset`, where `cursor` was, held a
                        // parent content marker. So no node of `self.page_list` was removed, the
                        // slot at `slot_ptr` is still live, and its content was replaced in place
                        // with the returned page. `cursor` is still in scope, but it holds no
                        // reference to the slot, only raw pointers that its drop does not
                        // dereference.
                        debug_assert!(unsafe { slot_ptr.as_ref() }.page() == result.page);
                    }
                    // Allocate the splice-list slot before preparing or removing the slot's
                    // content, so an OOM leaves `self`'s slot untouched (avoiding both data loss
                    // and re-exposing ancestor or page-source content).
                    let insert_result =
                        pages.insert_with(offset - range.offset + splice_offset, || {
                            // SAFETY: `slot_ptr` points to the live slot at `offset` in
                            // `self.page_list`, and no other reference to the slot is live during
                            // this block.
                            let slot = unsafe { slot_ptr.as_mut() };
                            if slot.is_reference() {
                                // A regular reference we can move is permitted in the
                                // `VmPageSpliceList`, it is up to the receiver of the pages to
                                // reject or otherwise deal with them. A temporary reference we
                                // need to turn back into its page so we can move it.
                                let compression = compression
                                    .expect("reference cannot exist without page compression");
                                // SAFETY: `guard` holds the lock of `self`, and `slot.reference()`
                                // is in `self`'s page list, so it is a valid reference of
                                // `pmm::node()`'s `VmCompression`, which `compression` is, and
                                // `self` is the VMO that owns it. If it is the temporary reference
                                // then it is in use: the compressor only has it in a page list
                                // while it is (see `VmCompressor`).
                                if let Some(maybe_page) = unsafe {
                                    maybe_decompress_reference(compression, slot.reference())
                                } {
                                    core::hint::cold_path();
                                    // Don't insert the page in the page queues, since we're trying
                                    // to remove the pages, just update the page list reader for
                                    // `take_pages` below.
                                    let ref_ = slot.swap_reference_for_page(maybe_page);
                                    assert!(compression.is_temp_reference(ref_));
                                }
                            } else if slot.is_page() {
                                let page = slot.page();
                                // SAFETY: `page` is in `self.page_list` in the `OBJECT` state under
                                // `self`'s lock.
                                debug_assert!(unsafe { page.get_pin_count() } == 0);
                                // Cannot be taking pages from a pager backed VMO, hence cannot be
                                // taking a loaned page.
                                // SAFETY: `page` is in `self.page_list` under `self`'s lock.
                                debug_assert!(!unsafe { page.is_loaned() });
                                // SAFETY: `page` is in `self.page_list` under `self`'s lock and in
                                // the page queues.
                                unsafe { pmm_page_queues().remove(page) };
                            }
                            // Take the content and place it in the splice list.
                            debug_assert!(slot.is_page_or_ref());
                            populated_slots_removed += 1;
                            mem::replace(slot, VmPageOrMarker::empty())
                        });
                    if let Err(status) = insert_result {
                        core::hint::cold_path();
                        assert!(status == Status::NO_MEMORY);
                        taken_len.set(offset - range.offset);
                        return status;
                    }
                    // Check if we need to insert a marker to zero the current location.
                    if !self.node_has_parent_content_markers()
                        && (self.root_has_page_source() || {
                            // SAFETY: `content.current()` is read once and dropped immediately
                            // without mutating any ancestor's page list, and per `# Safety` the
                            // ancestor lock-acquisition preconditions hold.
                            let content_init =
                                unsafe { self.find_initial_page_content_locked(token, offset) };
                            ksync::lock!(let content = content_init);
                            content.current().is_some()
                        })
                    {
                        // SAFETY: `slot_ptr` points to the live slot at `offset` in
                        // `self.page_list`, and any `PageLookup` above has been dropped.
                        unsafe { *slot_ptr.as_mut() = VmPageOrMarker::marker() };
                    }
                    Status::NEXT
                };

                // Process any pages and record any gap we find that needs processing. Start with
                // the assumption that there is a gap at the end of the range to process in order to
                // simplify termination logic later on.
                let mut found_gap_start = range.end();
                let mut found_gap_end = found_gap_start;
                // SAFETY: `guard` holds `self`'s lock and `page_list_locked_ptr` carries raw
                // `KCell`/`UnsafeCell` provenance (not derived from `&mut VmPageList`), with no
                // reference into `self.page_list` live across the call. `remove_page_callback`
                // only performs read-only lookups on `self.page_list` (via
                // `find_page_content_into_locked` and `range_change_update_mappings_locked`) and
                // in-place writes to the already-allocated slot at `slot_ptr`. It calls
                // `require_owned_page` only for a slot that holds a parent content marker, and
                // `self` has no page source (checked at the top of this function), so per the
                // `# Safety-usable invariant` of `require_owned_page` that call inserts no node
                // into `self.page_list`, removes none from it, and creates no `&mut VmPageList` or
                // `&mut VmPageListNode` into it. The gap callback does not touch `self.page_list`,
                // and `remove_page_callback` does not use `slot_ptr` after it returns, nor keep a
                // reference into the list that was made during the call.
                let status = unsafe {
                    VmPageList::remove_pages_and_iterate_gaps_ptr(
                        self.page_list_locked_ptr(token),
                        range.offset + processed,
                        range.end(),
                        #[inline(always)]
                        |slot_ptr, offset| {
                            remove_page_callback(
                                token,
                                deferred.as_mut(),
                                pages.as_mut(),
                                slot_ptr,
                                offset,
                            )
                        },
                        #[inline(always)]
                        |gap_start, gap_end| {
                            if self.node_has_parent_content_markers() {
                                // Gaps imply zero content so we can just leave a gap in the splice
                                // list and continue.
                                return Status::NEXT;
                            }
                            found_gap_start = gap_start;
                            found_gap_end = gap_end;
                            Status::STOP
                        },
                    )
                };
                if let Err(status) = status {
                    core::hint::cold_path();
                    break 'iter Some((Err(status), taken_len.get()));
                }

                if found_gap_start < found_gap_end {
                    // Most likely this range is pager backed, since `take_pages` is impossible to
                    // be called on a hidden node, and if we do not have parent content markers,
                    // then we are pager backed. As such this entire gap has non-zero content as
                    // determined by the page source or one of our intermediate parents and so just
                    // perform copy-on-write on the whole range so we can then take those pages.
                    let gap_len = found_gap_end - found_gap_start;
                    let commit_err = {
                        stack_try_pin_init!(
                            // SAFETY: `token` is the token of `guard`, which holds the lock of
                            // `self`. `found_gap_start` and `gap_len` are page-aligned, and
                            // `gap_len` is not zero. Per `# Safety` `self` is alive and not hidden,
                            // and the conditions for acquiring the locks of its ancestors hold for
                            // this call, within which the cursor is used and dropped.
                            let cursor = unsafe {
                                self.get_lookup_cursor_locked(
                                    token,
                                    VmCowRange::new(found_gap_start, gap_len),
                                )
                            }
                        );
                        let mut cursor = match cursor {
                            Ok(cursor) => cursor,
                            Err(status) => {
                                core::hint::cold_path();
                                break 'iter Some((Err(status), found_gap_start - range.offset));
                            }
                        };
                        let mut commit_err = None;
                        for offset in (0..gap_len).step_by(::page::SIZE) {
                            // SAFETY: `deferred` was constructed for `self`, the VMO `cursor` was
                            // made for. No reference into `self.page_list` is live and this is not
                            // called from a callback of a raw traversal of it: this function
                            // acquired the lock of `self` itself, so nothing above it is in such
                            // a traversal or holds such a reference, its own traversal above has
                            // returned, and it holds no reference into the list here. The
                            // remaining preconditions of `require_owned_page` are not safety
                            // matters: `(gap_len - offset) / ::page::SIZE` is non-zero and equals
                            // the remaining pages in `cursor`, and `page_request` has no active
                            // request.
                            let result = unsafe {
                                cursor.as_mut().require_owned_page(
                                    true,
                                    (gap_len - offset) / (::page::SIZE as u64),
                                    deferred.as_mut(),
                                    page_request,
                                    None,
                                )
                            };
                            if let Err(err) = result {
                                core::hint::cold_path();
                                commit_err = Some((err, offset));
                                break;
                            }
                        }
                        commit_err
                    };
                    // In the case of an error we want to take any pages we may have successfully
                    // committed in this loop in order to ensure forward progress.
                    if let Some((err, offset)) = commit_err {
                        taken_len.set(found_gap_start + offset - range.offset);
                        // The only error we need to handle forward progress for is
                        // `Status::SHOULD_WAIT`, anything else doesn't matter as it will not
                        // retry.
                        if err != Status::SHOULD_WAIT || offset == 0 {
                            break 'iter Some((Err(err), taken_len.get()));
                        }
                        // SAFETY: `guard` holds `self`'s lock and `page_list_locked_ptr` carries
                        // raw `KCell`/`UnsafeCell` provenance (not derived from
                        // `&mut VmPageList`), with no reference into `self.page_list` live across
                        // the call. As for the traversal above, `remove_page_callback` never
                        // inserts/erases B-tree nodes or materializes `&mut VmPageList` or
                        // `&mut VmPageListNode`: it only performs read-only lookups and in-place
                        // updates of the slot it is given, and its call of `require_owned_page` is
                        // covered by the `# Safety-usable invariant` of that function. It does not
                        // use `slot_ptr` after it returns, nor keep a reference into the list that
                        // was made during the call.
                        let status = unsafe {
                            VmPageList::remove_pages_ptr(
                                self.page_list_locked_ptr(token),
                                found_gap_start,
                                found_gap_start + offset,
                                #[inline(always)]
                                |slot_ptr, off| {
                                    remove_page_callback(
                                        token,
                                        deferred.as_mut(),
                                        pages.as_mut(),
                                        slot_ptr,
                                        off,
                                    )
                                },
                            )
                        };
                        let status = match status {
                            Ok(()) => {
                                // If `remove_pages_ptr` completed successfully then we can return
                                // our original error.
                                Status::SHOULD_WAIT
                            }
                            Err(Status::SHOULD_WAIT) => {
                                // The `remove_page_callback` will have updated `taken_len` to
                                // reflect exactly how much progress it made before encountering an
                                // allocation failure, ensuring we make forward progress.
                                Status::SHOULD_WAIT
                            }
                            Err(other) => {
                                // We received a different error, most likely `Status::NO_MEMORY`.
                                // This takes precedence over the previous `Status::SHOULD_WAIT`,
                                // so we need to cancel any page requests.
                                page_request.cancel_requests();
                                other
                            }
                        };
                        break 'iter Some((Err(status), taken_len.get()));
                    }
                }
                // Set the amount we have processed such that we retry from the start of the gap we
                // potentially just committed. If no gap is found then due to the way
                // `found_gap_start` was initialized we will terminate the loop.
                processed = found_gap_start - range.offset;
                None
            };
            let token = guard.as_mut().token_mut();
            if populated_slots_removed > 0 {
                self.continuous_attribution_tracker_locked_mut(token)
                    .decrement(populated_slots_removed);
            }
            self.continuous_attribution_validation_assert(token);
            if let Some(result) = early_result {
                return result;
            }
            // Keep going as long as we have something to process.
            if processed >= range.len {
                break;
            }
        }

        pages.finalize();

        self.continuous_attribution_validation_assert(guard.token());

        (Ok(()), range.len)
    }
}
