// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::*;

/// Similar to [`LockedPtr`], but holds a `RefPtr` instead of a raw pointer, so that it keeps the
/// object whose lock it holds alive by itself.
///
/// Pinned for the same reason as [`LockedPtr`]: construct it in place with [`ksync::lock!`], and
/// transfer the reference and the held lock between slots with
/// [`LockedRefPtr::move_into_empty`].
#[pin_data]
struct LockedRefPtr {
    /// Underlying object reference and lock.
    ///
    /// `guard` is declared before `ptr` as fields are dropped in declaration order: the lock has
    /// to be released before the reference is, as the reference may be the last one to the object
    /// that the lock is part of (when an error path gives up on a newly created node, for example).
    // Safety invariant: if `ptr` is `None`, then `guard` is empty, otherwise if `ptr` is `Some`
    // then `guard` holds the adoptable lock acquisition of that object, which `ptr` keeps alive
    // for as long as the lock is held. The lifetime of `guard` is `'static` as nothing but `ptr`
    // bounds the lifetime of that object. No reference or `LockToken` with that lifetime escapes
    // this struct: the ones it hands out are bounded by the borrow of the `LockedRefPtr` itself,
    // so they cannot outlive the lock hold.
    #[pin]
    guard: CowLockGuard<'static>,
    ptr: Option<RefPtr<VmCowPages>>,
}

/// [`PinInit`] for [`LockedRefPtr::with_order`].
///
/// Using a custom `PinInit` with `#[inline(always)]` on `__pinned_init` keeps the lock acquisition
/// inlined at all optimization and debug levels (see [`LockedPtr::acquire_raw`]).
struct AcquireLockedRefPtrInit {
    // Safety invariant: `object` is a live `VmCowPages` and `lock` points to `object.lock_ref()`.
    object: RefPtr<VmCowPages>,
    lock: *const VmCowPagesLock,
    lock_order: u64,
}

// SAFETY: `__pinned_init` initializes both `guard` and `ptr` of `LockedRefPtr` in place and cannot
// fail, establishing `LockedRefPtr`'s safety invariant from `AcquireLockedRefPtrInit`'s invariant.
unsafe impl PinInit<LockedRefPtr, Infallible> for AcquireLockedRefPtrInit {
    #[inline(always)]
    unsafe fn __pinned_init(self, slot: *mut LockedRefPtr) -> Result<(), Infallible> {
        // Compile-time check that every field of `LockedRefPtr` is initialized below.
        let _ = |LockedRefPtr { guard: _, ptr: _ }| {};
        // SAFETY: `slot` points to valid, pinned, uninitialized storage for `LockedRefPtr`, so
        // `guard_slot` is valid, pinned, uninitialized storage for its `guard` field.
        let guard_slot = unsafe { &raw mut (*slot).guard };
        // SAFETY: `guard_slot` is valid per above. `self.lock` is a subobject of `*self.object`,
        // which `ptr`, initialized from `self.object` below, keeps alive until after `guard` has
        // released the lock: `guard` is dropped before `ptr`, and `move_into_empty` moves the two
        // together. Until then `self` owns `self.object`, and so keeps `self.lock` valid. No
        // reference or `LockToken` with the `'static` lifetime of `guard` escapes `LockedRefPtr`.
        // `CriticalMutexOrderedPolicy` implements `AdoptableLockPolicy` (no IRQ-save LIFO drop
        // requirement), and its acquisition preconditions are the same ambient kernel-context
        // invariants that safe `KMutex::lock_policy_with` / `KMutexGuard::new_with_args` assume of
        // their callers.
        let Ok(()) = unsafe {
            CowLockGuard::from_raw_with_args(self.lock, self.lock_order as usize)
                .__pinned_init(guard_slot)
        };
        // SAFETY: `slot` is valid for writing its `ptr` field.
        unsafe { (&raw mut (*slot).ptr).write(Some(self.object)) };
        Ok(())
    }
}

impl LockedRefPtr {
    /// Creates an empty `LockedRefPtr` that holds no reference and no lock.
    #[inline]
    fn empty() -> impl PinInit<Self> {
        pin_init!(Self { guard <- CowLockGuard::empty(), ptr: None })
    }

    /// Acquires the lock of `object` with an explicit `lock_order`, and keeps `object` alive for
    /// as long as the lock is held. The lock of `object` must not already be held.
    ///
    /// The lock is acquired when the initializer runs; see [`LockedPtr::acquire_raw`] for what
    /// that requires of the calling thread.
    #[inline]
    fn with_order(object: RefPtr<VmCowPages>, lock_order: u64) -> impl PinInit<Self> {
        let lock = ptr::from_ref(object.lock_ref());
        AcquireLockedRefPtrInit { object, lock, lock_order }
    }

    /// Acquires the lock of `object` with an explicit `lock_order` directly into an empty
    /// `LockedRefPtr`, keeping `object` alive for as long as the lock is held.
    ///
    /// The lock of `object` must not already be held. See [`LockedPtr::acquire_raw`] for the
    /// ambient locking rules.
    ///
    /// # Panics
    ///
    /// Panics if `self` is not empty.
    #[inline]
    fn acquire_into_empty(
        mut self: Pin<&mut Self>,
        object: RefPtr<VmCowPages>,
        lock_order: u64,
    ) -> (&VmCowPages, &mut LockToken<'_, VmCowPagesLockClass>) {
        ksync::lock!(let mut new_clone = Self::with_order(object, lock_order));
        self.as_mut().move_into_empty(new_clone.as_mut());
        self.locked_mut()
    }

    /// Moves the reference and the lock held by `other` (if any) into `self`, which holds none,
    /// leaving `other` empty.
    ///
    /// # Panics
    ///
    /// Panics if `self` is not empty.
    #[inline]
    fn move_into_empty(self: Pin<&mut Self>, other: Pin<&mut Self>) {
        let this = self.project();
        let other = other.project();
        assert!(this.ptr.is_none());
        // SAFETY: `ptr` is `None`, so by the safety invariant of the struct `guard` holds no lock.
        unsafe { core::hint::assert_unchecked(this.guard.is_none()) };
        // The lock moves before the reference does, so that the lock is held whenever `self.ptr`
        // is `Some`. The object stays alive throughout: `other.ptr` refers to it until `self.ptr`
        // does.
        this.guard.move_from(other.guard);
        *this.ptr = other.ptr.take();
    }

    /// Provides locked access to the underlying `VmCowPages` and an exclusive `LockToken`.
    ///
    /// Must not be empty.
    #[inline]
    fn locked_mut<'s>(
        self: Pin<&'s mut Self>,
    ) -> (&'s VmCowPages, &'s mut LockToken<'s, VmCowPagesLockClass>) {
        let this = self.project();
        let ptr: &'s Option<RefPtr<VmCowPages>> = this.ptr;
        let cow = ptr.as_deref().expect("LockedRefPtr::locked_mut called on empty LockedRefPtr");
        // SAFETY: `ptr` is `Some`, so per the struct invariant `guard` holds the lock of `*cow`,
        // which is what `token_mut_unchecked` requires. The token is reborrowed for the borrow
        // `'s` of `self`, during which `self` keeps holding that lock.
        (cow, unsafe { this.guard.token_mut_unchecked() }.reborrow())
    }

    /// Returns a new reference to the underlying `VmCowPages`, cloned from the one held here, and
    /// an exclusive `LockToken` for its lock.
    ///
    /// Must not be empty.
    #[inline]
    fn clone_ptr_locked_mut<'s>(
        self: Pin<&'s mut Self>,
    ) -> (RefPtr<VmCowPages>, &'s mut LockToken<'s, VmCowPagesLockClass>) {
        let this = self.project();
        let cow = this
            .ptr
            .as_ref()
            .expect("LockedRefPtr::clone_ptr_locked_mut called on empty LockedRefPtr")
            .clone();
        // SAFETY: `ptr` is `Some`, so per the struct invariant `guard` holds the lock of `*cow`,
        // which is what `token_mut_unchecked` requires. The token is reborrowed for the borrow
        // `'s` of `self`, during which `self` keeps holding that lock.
        (cow, unsafe { this.guard.token_mut_unchecked() }.reborrow())
    }
}

/// Batch size is selected to balance performance and size of the object that gets allocated on the
/// stack.
pub(super) const BATCH_PQ_UPDATE_BACKLINK_MAX_PAGES: usize = 64;

/// Helper class for collecting pages to perform batched calls of `change_object_offset` on the page
/// queue in order to avoid incurring its `list_lock` overhead for every single page. Note that
/// pages are not modified until *after* `flush` has been called and `flush` must be called prior to
/// object destruction.
///
/// This struct has large internal arrays; `pages` and `offsets` are left uninitialized and only
/// the slots in use are ever written.
// `repr(C)` keeps `object` and `count`, which every `push` uses, ahead of the large arrays.
#[repr(C)]
struct BatchPQUpdateBacklink<'a> {
    object: &'a VmCowPages,
    // Safety invariant: `count < BATCH_PQ_UPDATE_BACKLINK_MAX_PAGES`, and `pages[..count]` and
    // `offsets[..count]` are initialized. Every page in `pages[..count]` is a valid
    // `OBJECT`-state page in the page queues that is in the page list of a `VmCowPages` whose
    // lock is held, and the lock of `object` is held whenever the batch is flushed.
    count: usize,
    pages: [MaybeUninit<VmPagePtr>; BATCH_PQ_UPDATE_BACKLINK_MAX_PAGES],
    offsets: [MaybeUninit<u64>; BATCH_PQ_UPDATE_BACKLINK_MAX_PAGES],
}

impl<'a> BatchPQUpdateBacklink<'a> {
    #[inline]
    fn new(object: &'a VmCowPages) -> Self {
        // `count` is 0, so no slot of `pages` or `offsets` has to be initialized.
        Self {
            object,
            count: 0,
            pages: [const { MaybeUninit::uninit() }; BATCH_PQ_UPDATE_BACKLINK_MAX_PAGES],
            offsets: [const { MaybeUninit::uninit() }; BATCH_PQ_UPDATE_BACKLINK_MAX_PAGES],
        }
    }

    /// Adds a page to the batch set. Automatically calls `flush` if the limit is reached.
    ///
    /// # Safety
    ///
    /// * `page` must be a valid `VmPage` in the `OBJECT` state in the page queues that is in the
    ///   page list of a `VmCowPages` whose lock the caller holds, and that lock must remain held
    ///   until `flush` is called.
    /// * Before that lock is released, the caller must move `page` to `offset` in the page list of
    ///   `object`, as the backlink of the page says from the next `flush` on.
    /// * The caller must hold the lock of `object` from the first `flush` that covers `page`,
    ///   which this call runs itself if it fills the batch, until `page` is at `offset` in the
    ///   page list of `object`.
    #[inline]
    unsafe fn push(&mut self, page: VmPagePtr, offset: u64) {
        let count = self.count;
        // SAFETY: By the safety invariant of `count`, it is less than
        // `BATCH_PQ_UPDATE_BACKLINK_MAX_PAGES`.
        unsafe { core::hint::assert_unchecked(count < BATCH_PQ_UPDATE_BACKLINK_MAX_PAGES) };

        self.pages[count].write(page);
        self.offsets[count].write(offset);
        // `pages[..=count]` and `offsets[..=count]` are initialized. The caller guarantees `page`
        // is a valid `OBJECT`-state page in the page queues that is in the page list of a
        // `VmCowPages` whose lock stays held until `flush`, and that the lock of `object` is held
        // when `page` is flushed. The `flush` below empties the batch if it is full, which
        // restores `count < BATCH_PQ_UPDATE_BACKLINK_MAX_PAGES`.
        self.count = count + 1;

        if self.count == BATCH_PQ_UPDATE_BACKLINK_MAX_PAGES {
            core::hint::cold_path();
            self.flush();
        }
    }

    /// Performs `change_object_offset` on any pending pages.
    // Kept out of line: this processes up to a full batch per call, so the call is amortized.
    #[inline(never)]
    fn flush(&mut self) {
        let count = self.count;
        if count != 0 {
            // SAFETY: By the safety invariant of `count`, `..count` is in bounds of `pages` and
            // `pages[..count]` is initialized.
            let pages: &[VmPagePtr] =
                unsafe { self.pages.get_unchecked(..count).assume_init_ref() };
            // SAFETY: By the safety invariant of `count`, `..count` is in bounds of `offsets` and
            // `offsets[..count]` is initialized.
            let offsets: &[u64] = unsafe { self.offsets.get_unchecked(..count).assume_init_ref() };
            // SAFETY: `pages` and `offsets` both have `count` elements, so they have matching
            // lengths. All `pages` are valid `OBJECT`-state pages in the page queues, each in the
            // page list of a `VmCowPages` whose lock is held. The lock of `self.object` is held
            // as well, from here until the pages are in its page list at `offsets`, so the new
            // backlinks are never observed under that lock before they hold.
            unsafe { pmm_page_queues().change_object_offset_array(pages, self.object, offsets) };
            // The batch is empty.
            self.count = 0;
        }
    }
}

impl Drop for BatchPQUpdateBacklink<'_> {
    #[inline]
    fn drop(&mut self) {
        debug_assert!(self.count == 0);
    }
}

/// Helper struct which encapsulates a parent node along with a range and limit relative to it.
///
/// Pinned, as it holds [`LockedPtr`]s; construct it in place with [`ksync::lock!`] via
/// [`ParentAndRange::empty`] and fill it in with
/// `VmCowPages::find_parent_and_range_for_clone_into_locked`.
#[pin_data]
struct ParentAndRange<'a> {
    /// Declared before `parent` so that it is dropped first: the lock of the grandparent is
    /// acquired after that of the parent, and the locks are released in the reverse order.
    #[pin]
    grandparent: LockedPtr<'a>,
    #[pin]
    parent: LockedPtr<'a>,
    parent_offset: u64,
    parent_limit: u64,
}

impl ParentAndRange<'_> {
    /// Creates a `ParentAndRange` that holds no lock, with no offset and no limit, for
    /// `VmCowPages::find_parent_and_range_for_clone_into_locked` to fill in.
    #[inline]
    fn empty() -> impl PinInit<Self> {
        pin_init!(Self {
            grandparent <- LockedPtr::empty(),
            parent <- LockedPtr::empty(),
            parent_offset: 0,
            parent_limit: 0,
        })
    }
}

/// The result of a single attempt at the dead transition of a node that has a parent (see
/// `VmCowPages::maybe_dead_transition_with_parent_single`).
#[must_use]
enum DeadTransitionStep {
    /// The node does not need a dead transition any more, and there is nothing left to do.
    Done,
    /// The attempt lost a race over the locks that it needs, and has to be made again from the
    /// top on the same node.
    Retry,
    /// The node made its dead transition. This is the reference that it held to its parent,
    /// which may need a dead transition in turn, and must then be released.
    Next(RefPtr<VmCowPages>),
}

impl VmCowPages {
    /// Helper function for CowPage cloning methods. Returns any options that should be passed down
    /// to the child.
    #[inline]
    fn inheritable_options(&self) -> VmCowPagesOptions {
        self.options()
            & (VmCowPagesOptions::USER_PAGER_BACKED_ROOT | VmCowPagesOptions::PAGE_SOURCE_ROOT)
    }

    /// Returns whether or not performing a bidirectional clone would result in a valid tree
    /// structure. This does not perform checks on whether there are pinned pages, or if a
    /// bidirectional clone would semantically make sense. Additionally the target `parent` for the
    /// new node should be passed in, with the token for its lock, which may or may not be the same
    /// as `parent_locked()`.
    #[inline]
    fn can_bidirectional_clone_locked(
        &self,
        token: &LockToken<'_, VmCowPagesLockClass>,
        parent: Option<(&VmCowPages, &LockToken<'_, VmCowPagesLockClass>)>,
    ) -> bool {
        // If the immediate node has a page source of any kind then bidirectional cloning is not
        // possible. A page source is otherwise permitted in the tree.
        if self.page_source().is_some() {
            return false;
        }

        // Children may not exist on the current node, as the bidirectional clone path cannot
        // presently fix them up.
        if self.children_list_len_locked(token) != 0 {
            return false;
        }

        // If there is a parent then either that parent is hidden, or the parent is the root of the
        // tree. This forbids creating a bi-directional clone at the end of chain of unidirectional
        // clones.
        if let Some((parent, parent_token)) = parent
            && parent.has_parent_locked(parent_token)
            && !parent.is_hidden()
        {
            return false;
        }

        true
    }

    /// Returns whether or not performing a unidirectional clone would result in a valid tree
    /// structure. This does not mean that a unidirectional clone would semantically make sense.
    #[inline]
    fn can_unidirectional_clone_locked(&self, token: &LockToken<'_, VmCowPagesLockClass>) -> bool {
        // Root must be pager-backed, otherwise we must always be doing a bidirectional clone.
        if !self.is_root_source_user_pager_backed() {
            return false;
        }

        // Any parent must not be hidden. This transitively ensures that there is never a
        // unidirectional clone anywhere below a hidden parent.
        if self.is_parent_hidden_locked(token) {
            return false;
        }

        true
    }

    /// Helper function for `create_clone_locked`.
    ///
    /// Walks the hierarchy from the `self` node to the root and finds the most distant node which
    /// could correctly be the parent for a new clone of this node.
    ///
    /// Computes a range and limit for the clone, relative to the final parent, such that the clone
    /// can't see any more of that parent than it could if it was a direct clone of `self`.
    ///
    /// For correctness the parent is either:
    ///
    ///  * The last node encountered which satisfies `parent_must_be_hidden` if it's true. The
    ///    initial `parent` node satisfies `parent_must_be_hidden` even though it's visible,
    ///    because it may be converted to a hidden node by the caller.
    ///  * The first node encountered that has pages in the clone's range for it to snapshot.
    ///  * The root.
    ///
    /// The caller provides:
    ///
    ///  * `self`: Initial candidate parent node to begin the search from. It must be a visible
    ///    node. The new clone is logically a clone of it.
    ///  * `offset`: Offset of the clone relative to the initial parent.
    ///  * `size`: Size of the clone.
    ///  * `parent_must_be_hidden`: true iff the final parent must satisfy this constraint.
    ///
    /// Fills in `range` with the actual node that should be used as the parent of the clone (an
    /// empty `parent` stands for `self`), and if that node has a parent also locks that node in
    /// `range.grandparent`. By locking the parent of the target parent the caller ensures that any
    /// reasoning that made the target valid remains valid until the clone can be created. As a
    /// result it is only valid to create the clone if done so whilst continuously holding the lock
    /// of `self` and the returned locks.
    ///
    /// This acquires the lock of each ancestor of `self` it walks into, under the locking rules
    /// of [`LockedPtr::acquire_raw`]: the calling thread must be in a blockable context with no
    /// spinlocks held and no active `ChainLockTransaction`, must hold none of those locks, and
    /// under lockdep every `VmCowPages` lock it holds must have a lock order below that of each
    /// ancestor. As there, these are locking rules rather than `# Safety` obligations.
    ///
    /// # Safety
    ///
    /// * `_token` must be for the lock of `self`.
    /// * `range` must be empty: its `parent` and `grandparent` must hold no lock, as when
    ///   `ParentAndRange::empty` has initialized it.
    #[inline(always)]
    unsafe fn find_parent_and_range_for_clone_into_locked(
        &self,
        _token: &LockToken<'_, VmCowPagesLockClass>,
        range: Pin<&mut ParentAndRange<'_>>,
        offset: u64,
        size: u64,
        parent_must_be_hidden: bool,
    ) {
        // SAFETY: Forwarded from `# Safety`; `_token` witnesses a shared hold on `self.lock()`.
        unsafe {
            self.find_parent_and_range_for_clone_into_locked_impl(
                range,
                offset,
                size,
                parent_must_be_hidden,
            );
        }
    }

    /// Outlined body of [`Self::find_parent_and_range_for_clone_into_locked`], with the same
    /// locking rules.
    ///
    /// # Safety
    ///
    /// Same as [`Self::find_parent_and_range_for_clone_into_locked`], with the calling thread
    /// holding the lock of `self` with no conflicting mutable borrow of its locked state live.
    // Kept out of line: the walk, and the lock releases it needs, are shared by the callers.
    #[inline(never)]
    unsafe fn find_parent_and_range_for_clone_into_locked_impl(
        &self,
        range: Pin<&mut ParentAndRange<'_>>,
        mut offset: u64,
        size: u64,
        parent_must_be_hidden: bool,
    ) {
        debug_assert!(!self.is_hidden());
        // SAFETY: Per `# Safety`, the calling thread holds the lock of `self`.
        let token = unsafe { LockToken::<VmCowPagesLockClass>::new() };

        let range = range.project();
        let mut parent = range.parent;
        let mut grandparent = range.grandparent;
        debug_assert!(parent.is_none() && grandparent.is_none());

        // The clone's parent limit starts out equal to its size, but it can't exceed the parent's
        // size. This ensures that any clone pages beyond the parent's range get initialized from
        // zeroes.
        let mut parent_limit = clamped_limit(offset, size, self.size_locked(&token));

        // Walk up the hierarchy until we find the last node which can correctly be the clone's
        // parent.
        loop {
            let (cur, cur_token) = parent.locked_or(self, &token);
            // SAFETY: Nothing here releases a reference to `cur`'s parent, and holding the
            // `LockedPtr`s of `range` gives no safe way to do so afterwards (see
            // `LockedPtr::step_to_parent`).
            let Some(next_parent_init) = (unsafe { cur.parent_lock_init_locked(cur_token) }) else {
                break;
            };
            {
                // `cur`'s lock is still held by `parent` (or `token`) while `next_parent` acquires
                // the parent's lock, as `parent_lock_init_locked` requires.
                ksync::lock!(let next_parent = next_parent_init);
                // SAFETY: `grandparent` is empty: per `# Safety` it starts out empty, and every
                // iteration that reaches the next one has moved its lock into `parent`.
                unsafe { grandparent.as_mut().move_into_empty(next_parent) };
            }
            let (next_parent, next_parent_token) = grandparent.locked();

            // `parent` will always satisfy `parent_must_be_hidden` at this point.
            //
            // If `next_parent` doesn't satisfy `parent_must_be_hidden` then we must use `parent` as
            // the clone's parent, even if it doesn't have any pages for the clone to snapshot.
            if parent_must_be_hidden && !next_parent.is_hidden() {
                break;
            }

            // If `parent` owns any pages in the clone's range then we must use it as the clone's
            // parent. If we continued iterating, the clone couldn't snapshot all ancestor pages
            // that it would be able to if `self` had been the parent.
            // This will specifically walk through any parent content markers, since they indicate
            // the presence of content *above* this node, not held specifically by this node.
            if parent_limit > 0
                && cur.page_list_locked(cur_token).any_owned_pages_or_intervals_in_range(
                    offset,
                    debug_checked_add(offset, parent_limit),
                )
            {
                break;
            }

            // Before the loop the caller validated that the clone's offsets cannot overflow when
            // projected onto the root. Verify this will remain true.
            //
            // Each iteration of this loop must leave the clone's ultimate `root_parent_offset`
            // unchanged. We will increase the clone's `offset` by the current parent's
            // `parent_offset` but the new parent's `root_parent_offset` is smaller by the same
            // amount.
            debug_assert!(
                debug_checked_add(
                    next_parent.root_parent_offset_locked(next_parent_token),
                    cur.parent_offset_locked(cur_token)
                ) == cur.root_parent_offset_locked(cur_token)
            );

            // To move to `next_parent` we need to translate the clone's window to be relative to
            // it.
            //
            // The clone's last visible offset into `next_parent` cannot exceed `parent`'s parent
            // limit, as it shouldn't be able to see more pages than it could see if `parent` had
            // been the parent.
            parent_limit = clamped_limit(offset, parent_limit, cur.parent_limit_locked(cur_token));
            offset = debug_checked_add(cur.parent_offset_locked(cur_token), offset);

            parent.as_mut().move_from(grandparent.as_mut());
        }

        *range.parent_offset = offset;
        *range.parent_limit = parent_limit;
    }

    /// Helper function for `create_clone_locked`.
    ///
    /// Performs a clone by creating a new hidden parent, under which both the clone and this node
    /// will hang. The range [`offset`,`offset` + `limit`) in this node become read-only and are
    /// copy-on-write with the child. Anything in the `parent` above `self` in that range are also
    /// copy-on-write with the child.
    ///
    /// If `self` has a parent then the passed in `parent` is that parent, whose lock is held.
    /// `initial_page_list` supplies the clone's initial page list (populated with any parent
    /// content markers if needed) and the tracker of its populated slots; it is only moved from on
    /// success, leaving it intact for caller rollback on error.
    ///
    /// On success the new clone, with its lock held, is moved into `cow_clone`, which must be
    /// empty.
    ///
    /// # Safety
    ///
    /// * `_token` must be for the lock of `self`, with no conflicting borrow of its page list live.
    /// * `self` must be a visible node that is alive, has no children and has no pinned pages
    ///   (`pinned_page_count_locked` is 0): all of its pages move to the new hidden parent.
    /// * If `self` has a parent, `parent` must be `Some((p, p_token))` where `p` is that parent
    ///   and `p_token` is for `p`'s lock. Otherwise `parent` must be `None`.
    /// * `initial_page_list.0` must hold no content other than parent content markers.
    #[inline(always)]
    #[expect(clippy::too_many_arguments)]
    unsafe fn clone_new_hidden_parent_locked(
        &self,
        _token: &mut LockToken<'_, VmCowPagesLockClass>,
        offset: u64,
        limit: u64,
        size: u64,
        initial_page_list: (&mut VmPageList, &mut AttributionTracker),
        parent: Option<(&VmCowPages, &mut LockToken<'_, VmCowPagesLockClass>)>,
        cow_clone: Pin<&mut LockedRefPtr>,
    ) -> Result<(), Status> {
        // SAFETY: Forwarded from `# Safety`; `_token` and `parent`'s token witness exclusive holds
        // on the locks of `self` and `parent` (if any).
        unsafe {
            self.clone_new_hidden_parent_locked_impl(
                offset,
                limit,
                size,
                initial_page_list,
                parent.map(|(p, _)| p),
                cow_clone,
            )
        }
    }

    /// Outlined body of [`Self::clone_new_hidden_parent_locked`].
    ///
    /// # Safety
    ///
    /// Same as [`Self::clone_new_hidden_parent_locked`], with the calling thread holding the locks
    /// of `self` and `parent` (if any) exclusively with no conflicting borrow live.
    // Kept out of line: this keeps the large `BatchPQUpdateBacklink` buffer, and the lock releases
    // of the two new nodes, out of `create_clone_locked`.
    #[inline(never)]
    unsafe fn clone_new_hidden_parent_locked_impl(
        &self,
        offset: u64,
        limit: u64,
        size: u64,
        initial_page_list: (&mut VmPageList, &mut AttributionTracker),
        parent: Option<&VmCowPages>,
        cow_clone: Pin<&mut LockedRefPtr>,
    ) -> Result<(), Status> {
        self.assert_canary();
        let (initial_page_list, initial_page_list_tracker) = initial_page_list;
        // SAFETY: Per `# Safety`, the calling thread holds the lock of `self` exclusively.
        let mut token = unsafe { LockToken::<VmCowPagesLockClass>::new() };

        let options = self.inheritable_options();

        let new_clone_ref = Self::create_internal(
            options,
            self.pmm_alloc_flags(),
            size,
            Self::LOCK_ORDER_FIRST_ANON,
        )?;
        // As this node was just constructed we know the lock is free, use one of the lock order gap
        // values to acquire without a lockdep violation. If we have a parent, and hence hold its
        // lock, then we must set the lock order after it.
        debug_assert!(self.parent_locked(&token).map(ptr::from_ref) == parent.map(ptr::from_ref));
        let parent_lock_order = parent.map(VmCowPages::lock_order);
        // `lock_order()` returns 0 when lockdep is disabled, so arithmetic on lock orders wraps.
        let order = parent_lock_order.unwrap_or_else(|| self.lock_order()).wrapping_add(1);
        // If an error returns from here on, `new_clone` releases its lock and then its reference,
        // which destroys the new node.
        ksync::lock!(let mut new_clone = LockedRefPtr::with_order(new_clone_ref, order));

        debug_assert!(!self.is_hidden());
        // If `parent` is to be the new child's parent then it must become hidden first.
        // That requires creating a new hidden node and rotating `parent` to be its child.
        debug_assert!(self.life_cycle_locked(&token) == LifeCycle::Alive);
        debug_assert!(self.children_list_len_locked(&token) == 0);

        let self_size = self.size_locked(&token);

        // Invalidate everything, both the pages the clone will and will not be able to see. As
        // hidden nodes are immutable, even for pages that the clone cannot see we want the
        // parent_clone to move them back out before modifying them.
        // Note: We could eagerly move these pages into the parent_clone instead.
        // Bi-directional clones may not themselves already have children, so we are able to assume
        // an absence here when performing the range update.
        // SAFETY: `token` is for the lock of `self`. The range is the whole of `self`, whose size
        // is page aligned, so it has no overflow, and by the pinning invariants on `VmCowPages` no
        // unpinned subrange contains a kernel-mapped non-dynamic page. No `DeferredOps` is passed.
        unsafe {
            self.range_change_update_locked(
                &token,
                VmCowRange::new(0, self_size),
                RangeChangeOp::RemoveWrite,
                None,
            );
        }

        // The scope of the lock of the new hidden parent, which is released before the clone is
        // returned. Single-exit avoids duplicating `new_clone` cleanup on OOM paths.
        let hidden_res: Result<(), Status> = 'hidden: {
            // Lock order for a new hidden parent is either derived from its parent, or if no
            // parent starts `LOCK_ORDER_ROOT`. Cow creation rules state that our parent is either
            // hidden, or a page root node ensuring that our derived lock order will still be in
            // the hidden range.
            debug_assert!(
                parent.is_none_or(|parent| parent.is_hidden() || parent.page_source().is_some())
            );
            let hidden_lock_order = parent_lock_order
                .map_or(Self::LOCK_ORDER_ROOT, |order| order.wrapping_sub(Self::LOCK_ORDER_DELTA));
            let hidden_parent_ref = match Self::create_internal(
                options | VmCowPagesOptions::HIDDEN,
                self.pmm_alloc_flags(),
                self_size,
                hidden_lock_order,
            ) {
                Ok(parent_ref) => parent_ref,
                Err(status) => break 'hidden Err(status),
            };
            // If we have a parent (which will become the parent of the new hidden node) then since
            // its lock is already acquired we cannot acquire the new hidden parent using its normal
            // lock order. As we just created this node we know that no one else can be acquiring
            // it, so we use the gap in the regular lock orders, taking into account that the new
            // leaf node was already acquired into the same gap.
            let order = parent_lock_order
                .map_or_else(|| hidden_parent_ref.lock_order(), |order| order.wrapping_add(2));
            ksync::lock!(
                let mut hidden_parent = LockedRefPtr::with_order(hidden_parent_ref, order)
            );
            let (hidden_parent, hidden_parent_token) = hidden_parent.as_mut().locked_mut();

            // Create a temporary page list to collect the parent content markers we might need to
            // make. This will eventually become our page_list, but not until we've updated the
            // backlinks and moved it into the hidden parent.
            let mut temp_list = VmPageList::new();
            let mut temp_list_tracker = AttributionTracker::new();
            let has_parent_content_markers = self.tree_has_parent_content_markers();
            if has_parent_content_markers {
                // How many parent content markers are in the new page list
                let mut temp_list_populated_slots_count: u32 = 0;
                let mut inserter = BatchInserter::new(&mut temp_list);
                let status = self.page_list_locked(&token).for_every_page(|p, offset| {
                    // If a tree is using parent content markers then, since we are a leaf node, we
                    // know that there can be no markers and no intervals, hence this is either
                    // content, or a parent marker. In either case we need to retain a
                    // ParentContent marker in `self`, and since the page list being iterated will
                    // be moved into `hidden_parent`, add a slot to the `temp_list`.
                    debug_assert!(self.node_has_parent_content_markers());
                    debug_assert!(p.is_parent_content() || p.is_page_or_ref());
                    let slot = match inserter.lookup_or_allocate(offset) {
                        Ok(slot) => slot,
                        Err(status) => {
                            core::hint::cold_path();
                            return status;
                        }
                    };
                    if cfg!(feature = "experimental_continuous_per_vmo_attribution_enabled") {
                        temp_list_populated_slots_count += 1;
                    }
                    *slot = VmPageOrMarker::parent_content();

                    Status::NEXT
                });
                // If allocating the parent content slots failed we can abort now before we've
                // changed anything.
                if let Err(status) = status {
                    core::hint::cold_path();
                    // Only reason for failure should be out of memory.
                    assert!(status == Status::NO_MEMORY);
                    break 'hidden Err(status);
                }
                if cfg!(feature = "experimental_continuous_per_vmo_attribution_enabled")
                    && temp_list_populated_slots_count > 0
                {
                    temp_list_tracker.increment(temp_list_populated_slots_count);
                }
            }

            {
                let compression = pmm::get_page_compression();
                let mut page_backlink_updater = BatchPQUpdateBacklink::new(hidden_parent);
                let mut populated_slots_removed_from_this: u32 = 0;
                // The traversal goes through the raw page list pointer, so that no
                // `&mut VmPageList` is live while the callback uses `token`.
                let page_list = self.page_list_locked_ptr(&mut token);
                let status = {
                    let token = &token;
                    let page_backlink_updater = &mut page_backlink_updater;
                    let populated_slots_removed_from_this = &mut populated_slots_removed_from_this;
                    let per_page = move |mut slot: NonNull<VmPageOrMarker>, offset: u64| {
                        // SAFETY: By the `# Safety-usable invariant` of
                        // `VmPageList::remove_pages_ptr`, `slot` is non-null, aligned and points
                        // to a live, initialized slot of the page list of `self`, and the
                        // traversal holds no reference to it. Nothing else accesses the slot while
                        // `p` is in use, which is until this closure returns:
                        // `set_not_pinned_locked` does not access the page list, and
                        // `BatchPQUpdateBacklink::push` only works on its own buffers and the page
                        // queues.
                        let p = unsafe { slot.as_mut() };
                        if p.is_page() {
                            // SAFETY: `p.page()` is in the page list of `self`, so it is a valid
                            // page in the `OBJECT` state that is in the page queues, and the lock
                            // of `self` is held until after the `flush` below. The page list of
                            // `self` then becomes that of `hidden_parent`, which
                            // `page_backlink_updater` was made for, with the locks of `self` and
                            // of `hidden_parent` still held, so the page ends up at `offset` in
                            // it.
                            unsafe { page_backlink_updater.push(p.page(), offset) };
                            return Status::NEXT;
                        }
                        if has_parent_content_markers && p.is_parent_content() {
                            // The parent content marker was already allocated in `temp_list`
                            // previously. Hidden nodes do not themselves have parent content
                            // markers, as we have effectively moved this to ourselves and can
                            // clear this slot and continue.
                            if cfg!(feature = "experimental_continuous_per_vmo_attribution_enabled")
                            {
                                *populated_slots_removed_from_this += 1;
                            }
                            *p = VmPageOrMarker::empty();
                            return Status::NEXT;
                        }
                        if p.is_reference() {
                            let compression =
                                compression.expect("reference requires page compression");
                            // A regular reference we can move, a temporary reference we need to
                            // turn back into its page so we can move it. To determine if we have a
                            // temporary reference we can just attempt to move it, and if it was a
                            // temporary reference we will get a page returned.
                            // SAFETY: `p.reference()` is a reference in the page list of `self`,
                            // so it is a valid reference of the global compressor, and if it is
                            // the temporary reference it is in use and owned by `self`, whose
                            // lock, which `token` is for, is held.
                            if let Some(page) =
                                unsafe { maybe_decompress_reference(compression, p.reference()) }
                            {
                                core::hint::cold_path();
                                // For simplicity, since this is a very uncommon edge case, just
                                // update the page in place in this page list, then move it as a
                                // regular page.
                                // SAFETY: `token` is for the lock of `self`. By the
                                // `# Safety-usable invariant` of `maybe_decompress_reference`,
                                // `page` is a valid page in the `OBJECT` state that is in no page
                                // queue. It takes the place of the reference in the page list of
                                // `self` below, so it is owned by `self`.
                                unsafe { self.set_not_pinned_locked(token, page, offset) };
                                let reference = p.swap_reference_for_page(page);
                                assert!(compression.is_temp_reference(reference));
                                // SAFETY: `page` is now in the page list of `self` in the `OBJECT`
                                // state and in the page queues (via `set_not_pinned_locked` above),
                                // and the locks of `self` and `hidden_parent` remain held until
                                // after `flush` and the page list move below.
                                unsafe { page_backlink_updater.push(page, offset) };
                            }
                        }
                        Status::NEXT
                    };
                    // SAFETY: Contract of `VmPageList::remove_pages_ptr`. `page_list` points to
                    // the page list in the state of `self`, which is live, and the lock of `self`
                    // is held (`# Safety`), so no other thread accesses it. Per `# Safety` no
                    // reference or cursor into it is live across the call. `per_page` only
                    // accesses the slot it is passed, and not after it returns, makes no
                    // `&mut VmPageList` or `&mut VmPageListNode`, and inserts or erases no node.
                    unsafe { VmPageList::remove_pages_ptr(page_list, 0, self_size, per_page) }
                };

                assert!(status.is_ok());
                page_backlink_updater.flush();
                if cfg!(feature = "experimental_continuous_per_vmo_attribution_enabled")
                    && populated_slots_removed_from_this > 0
                {
                    self.continuous_attribution_tracker_locked_mut(&mut token)
                        .decrement(populated_slots_removed_from_this);
                }
            }

            // Move our pagelist before adding ourselves as its child, because we cannot be added
            // as a child unless we have no pages. The page list of the new hidden parent is empty,
            // so the two are swapped, which leaves no page list to destroy.
            let self_tracker =
                mem::take(self.continuous_attribution_tracker_locked_mut(&mut token));
            hidden_parent.install_page_list_locked(
                hidden_parent_token,
                self.page_list_locked_mut(&mut token),
                self_tracker,
            );

            hidden_parent.transition_to_alive_locked(hidden_parent_token);

            // If the current object is not the root of the tree, then we need to replace ourselves
            // in our parent's child list with the new hidden node before we can become its child.
            if let Some(parent) = parent {
                // SAFETY: Per `# Safety`, the calling thread holds the lock of `parent`
                // exclusively.
                let mut parent_token = unsafe { LockToken::<VmCowPagesLockClass>::new() };
                // Copy the offsets and limits from the current node to the newly created parent.
                // This logic is similar to `add_child_locked`, except that we don't need to
                // recompute these values.
                hidden_parent.set_root_parent_offset_locked(
                    hidden_parent_token,
                    self.root_parent_offset_locked(&token),
                );
                hidden_parent.set_parent_offset_locked(
                    hidden_parent_token,
                    self.parent_offset_locked(&token),
                );
                hidden_parent
                    .set_parent_limit_locked(hidden_parent_token, self.parent_limit_locked(&token));

                // We do not need to set high_priority_count because the call to `add_child_locked`
                // below will initialize high_priority_count for hidden_parent.

                // SAFETY: `parent_token` is for the lock of `parent`, which is the parent of
                // `self`, so `self` is in its child list. `hidden_parent` is a new node that is
                // not `parent` and is in no child list, and its lock is held by this function. It
                // holds a reference to `parent` from the `init_parent_locked` below on, and is
                // removed from the child list of `parent` before it releases that reference.
                unsafe { parent.replace_child_locked(&mut parent_token, self, hidden_parent) };
                // SAFETY: Per `# Safety`, the caller holds the lock of the parent of `self`, and
                // the reference returned is not released: it is handed to `hidden_parent` below.
                let parent_ref = unsafe { self.take_parent_locked(&mut token) };
                // SAFETY: `hidden_parent_token` is for the lock of `hidden_parent`. It is a new
                // node, which has no previous parent, so this does not panic.
                unsafe { hidden_parent.init_parent_locked(parent_ref, hidden_parent_token) };

                // We have lost our parent, which means we could now be violating the invariant
                // that parent_limit being non-zero implies we have a parent. In practice this
                // assignment shouldn't matter because we are about to add ourselves as a child of
                // `hidden_parent`.
                self.set_parent_offset_locked(&mut token, 0);
                self.set_parent_limit_locked(&mut token, 0);
            }

            // Add the children and then populate their initial page lists.
            // SAFETY: `hidden_parent_token` is for the lock of `hidden_parent`, which this
            // function holds, and `token` is for the lock of `self`. `self` is not
            // `hidden_parent`, no longer has a parent (if it had one, it was taken above), and is
            // in no child list: `hidden_parent` took its place in the one it was in. `self` holds
            // a reference to `hidden_parent` from here on, and is removed from its child list
            // before releasing it. No reference or cursor into the page list of `hidden_parent` is
            // live.
            unsafe {
                hidden_parent.add_child_locked(hidden_parent_token, self, &mut token, 0, self_size);
            }
            let (new_clone, new_clone_token) = new_clone.as_mut().locked_mut();
            // SAFETY: As above, for `new_clone`, a new node whose lock this function holds: it has
            // no parent and is in no child list.
            unsafe {
                hidden_parent.add_child_locked(
                    hidden_parent_token,
                    new_clone,
                    new_clone_token,
                    offset,
                    limit,
                );
            }
            // Both destinations are empty, as above: `self` holds the page list that the hidden
            // parent was created with, and `new_clone` the one it was created with.
            self.install_page_list_locked(&mut token, &mut temp_list, temp_list_tracker);
            new_clone.install_page_list_locked(
                new_clone_token,
                initial_page_list,
                mem::take(initial_page_list_tracker),
            );

            // Hidden parent immediately inherits the once-pinned pages, so it must carry the
            // ever_pinned flag. Propagation to the sibling clone is delayed until the once-pinned
            // pages are actually migrated into it (or merged during parent collapse). As all pages
            // have been moved to the hidden parent, we also clear the flag on the current node.
            if self.ever_pinned_locked(&token) {
                hidden_parent.set_ever_pinned_locked(hidden_parent_token, true);
                self.set_ever_pinned_locked(&mut token, false);
            }

            // Checking this node's hierarchy will also check the parent's hierarchy.
            self.continuous_attribution_validation_assert(&token);
            Ok(())
        };

        hidden_res?;
        cow_clone.move_into_empty(new_clone);
        Ok(())
    }

    /// Inserts a newly created `VmCowPages` into this hierarchy as a child of this `VmCowPages`.
    /// Initializes child members based on the passed in values that only have meaning when an
    /// object is a child. This updates the `parent` field in `child` to hold a refptr to `self`.
    ///
    /// # Safety
    ///
    /// * `token` must be for the lock of `self`, and `child_token` for the lock of `child`.
    /// * `child` must not be `self`, must have no parent and must be in no child list. It must
    ///   stay live until it is removed from the child list of `self`, which must happen before
    ///   `self` is destroyed.
    /// * No reference or cursor into the page list of `self` may be live across the call.
    unsafe fn add_child_locked(
        &self,
        token: &mut LockToken<'_, VmCowPagesLockClass>,
        child: &VmCowPages,
        child_token: &mut LockToken<'_, VmCowPagesLockClass>,
        offset: u64,
        parent_limit: u64,
    ) {
        self.assert_canary();

        // This function must succeed, as failure here requires the caller to roll back
        // allocations.

        // The child should definitely stop seeing into the parent at the limit of its size.
        debug_assert!(parent_limit <= child.size_locked(child_token));
        // The child's offsets must not overflow when projected onto the root.
        // Callers should validate this externally and report errors as appropriate.
        let root_parent_offset = debug_checked_add(offset, self.root_parent_offset_locked(token));
        let _ = debug_checked_add(root_parent_offset, child.size_locked(child_token));

        // Write in the parent view values.
        child.set_root_parent_offset_locked(child_token, root_parent_offset);
        child.set_parent_offset_locked(child_token, offset);
        child.set_parent_limit_locked(child_token, parent_limit);

        // If the child has a non-zero high priority count, then it is counting as an incoming edge
        // to our count.
        if child.high_priority_count_locked(child_token) > 0 {
            stack_pin_init!(let pc = PriorityChanger::new(self, 1));
            // Why can we be sure there are no loaned pages in `self`? The only callers of
            // `add_child_locked` are:
            // * `clone_new_hidden_parent_locked`, which calls `add_child_locked` on
            // `hidden_parent`, which it constructs for the first time. It also calls
            // `add_child_locked` on `cow_clone`, which it constructs for the first time.
            // * `clone_child_locked`, which calls `add_child_locked` with a `child` that it newly
            // constructs and isn't already high priority.
            pc.as_mut().prepare_has_no_loaned_pages_locked(token);
            // SAFETY: `pc` was made for `self`, and per `# Safety` `token` is for the lock of
            // `self` and no reference or cursor into its page list is live across the call.
            unsafe { pc.as_mut().change_single_high_priority_count_locked(token) };
        }

        // SAFETY: Per `# Safety`, `child_token` is for the lock of `child`, and `child` has no
        // parent.
        unsafe { child.init_parent_locked(Some(RefPtr::from_ref(self)), child_token) };
        // SAFETY: Per `# Safety`, `child` stays live for as long as it is in the child list of
        // `self`, which is as long as the list entry made from this pointer is used.
        let child_ptr = unsafe { UnmanagedCowPtr::from_cow(child) };
        // SAFETY: Per `# Safety`, `token` is for the lock of `self`.
        let list = unsafe { self.children_list_locked_mut(token) };
        // SAFETY: Per `# Safety`, `child` is not `self`, is in no list, and is live for as long
        // as it is in this list. Its links are not in use: the lock of `child`, which
        // `child_token` shows is held, keeps other threads from adding it to a list. From here on
        // the lock of `self` guards them. The list has no mutable element accessors
        // (`UnmanagedCowPtr`).
        unsafe { list.push_front_raw(child_ptr) };
        let len = self.children_list_len_locked(token);
        self.set_children_list_len_locked(token, len + 1);
    }

    /// Swaps `page_list` into `self`'s empty page list (leaving an empty list behind so no page
    /// list is destroyed) and installs `tracker` as `self`'s continuous attribution tracker.
    #[inline]
    fn install_page_list_locked(
        &self,
        token: &mut LockToken<'_, VmCowPagesLockClass>,
        page_list: &mut VmPageList,
        tracker: AttributionTracker,
    ) {
        let dst = self.page_list_locked_mut(token);
        debug_assert!(dst.is_empty());
        mem::swap(dst, page_list);
        *self.continuous_attribution_tracker_locked_mut(token) = tracker;
    }

    /// Helper function for `create_clone_locked`.
    ///
    /// Performs a clone operation by hanging a new child under `self`.
    /// Unlike `clone_new_hidden_parent_locked`, items in the range [`offset`,`offset` + `limit`)
    /// do not become read-only, rather they remain writable by `self` and are copy-on-write in the
    /// child. Anything in the `parent` above `self` in that range are also copy-on-write with the
    /// child.
    ///
    /// If `self` has a parent then the passed in `parent` is that parent, whose lock is held.
    /// An `initial_page_list` may be passed in, together with the tracker of the number of
    /// populated slots in it, to populate the clone's page list with any parent content markers if
    /// needed. It is only moved from on success, leaving it intact for caller rollback on error.
    ///
    /// On success the new clone, with its lock held, is moved into `cow_clone`, which must be
    /// empty.
    ///
    /// # Safety
    ///
    /// * `_token` must be for the lock of `self`, with no conflicting borrow of its page list live.
    /// * If `self` has a parent, `parent` must be `Some((p, p_token))` where `p` is that parent
    ///   and `p_token` is for `p`'s lock. Otherwise `parent` must be `None`.
    /// * The page list in `initial_page_list`, if any, must hold no content other than parent
    ///   content markers.
    #[inline(always)]
    #[expect(clippy::too_many_arguments)]
    unsafe fn clone_child_locked(
        &self,
        _token: &mut LockToken<'_, VmCowPagesLockClass>,
        offset: u64,
        limit: u64,
        size: u64,
        initial_page_list: Option<(&mut VmPageList, &mut AttributionTracker)>,
        parent: Option<(&VmCowPages, &LockToken<'_, VmCowPagesLockClass>)>,
        cow_clone: Pin<&mut LockedRefPtr>,
    ) -> Result<(), Status> {
        // SAFETY: Forwarded from `# Safety`; `_token` witnesses an exclusive hold on `self.lock()`
        // and `parent`'s token witnesses a hold on `parent`'s lock (if any).
        unsafe {
            self.clone_child_locked_impl(
                offset,
                limit,
                size,
                initial_page_list,
                parent.map(|(p, _)| p),
                cow_clone,
            )
        }
    }

    /// Outlined body of [`Self::clone_child_locked`].
    ///
    /// # Safety
    ///
    /// Same as [`Self::clone_child_locked`], with the calling thread holding the lock of `self`
    /// exclusively (with no conflicting borrow live) and the lock of `parent` (if any).
    // Kept out of line: the lock release of the new node is shared by the callers.
    #[inline(never)]
    unsafe fn clone_child_locked_impl(
        &self,
        offset: u64,
        limit: u64,
        size: u64,
        initial_page_list: Option<(&mut VmPageList, &mut AttributionTracker)>,
        parent: Option<&VmCowPages>,
        cow_clone: Pin<&mut LockedRefPtr>,
    ) -> Result<(), Status> {
        self.assert_canary();
        // SAFETY: Per `# Safety`, the calling thread holds the lock of `self` exclusively.
        let mut token = unsafe { LockToken::<VmCowPagesLockClass>::new() };

        let options = self.inheritable_options();

        // We are either constructing the first visible anonymous node in a chain, which gets
        // `LOCK_ORDER_FIRST_ANON`, or this is part of a unidirectional clone chain and takes a
        // lock order derived from ourselves. In full these possibilities are:
        //  * This is userpager root (we have no parent and are not hidden), we are creating first
        //    visible anonymous node
        //  * This is a hidden node, we are creating first visible anonymous node
        //  * Unidirectional clone chain (we have parent and are not hidden), creating derived
        //    visible anonymous node.
        // See comment above `LOCK_ORDER_DELTA` definition for more details.
        // `lock_order()` returns 0 when lockdep is disabled, so arithmetic on lock orders wraps.
        let clone_order = if self.has_parent_locked(&token) && !self.is_hidden() {
            self.lock_order().wrapping_sub(Self::LOCK_ORDER_DELTA)
        } else {
            Self::LOCK_ORDER_FIRST_ANON
        };
        let new_clone_ref =
            Self::create_internal(options, self.pmm_alloc_flags(), size, clone_order)?;
        // As this node was just constructed we know the lock is free, use one of the lock order gap
        // values to acquire without a lockdep violation. If we have a parent, and hence hold its
        // lock, then we must set the lock order after it.
        debug_assert!(self.parent_locked(&token).map(ptr::from_ref) == parent.map(ptr::from_ref));
        let order =
            parent.map_or_else(|| self.lock_order(), VmCowPages::lock_order).wrapping_add(1);
        let (new_clone, new_clone_token) = cow_clone.acquire_into_empty(new_clone_ref, order);
        // SAFETY: `token` is for the lock of `self`, and per `# Safety` no reference or cursor
        // into the page list of `self` is live. `new_clone_token` is for the lock of
        // `new_clone`, which `cow_clone` holds. `new_clone` is a new node: it is not `self`,
        // has no parent and is in no child list. It holds a reference to `self` from here on,
        // and is removed from the child list of `self` before releasing it.
        unsafe { self.add_child_locked(&mut token, new_clone, new_clone_token, offset, limit) };
        // If given a non-empty initial_page_list then place it in the clone.
        if let Some((initial_page_list, initial_page_list_tracker)) = initial_page_list
            && !initial_page_list.is_empty()
        {
            new_clone.install_page_list_locked(
                new_clone_token,
                initial_page_list,
                mem::take(initial_page_list_tracker),
            );
        }

        // Checking this node's hierarchy will also check the parent's hierarchy.
        // It will not check the child's page sharing however, so check that independently.
        self.continuous_attribution_validation_assert(&token);

        Ok(())
    }

    /// Creates a copy-on-write clone with the desired parameters. This can fail due to various
    /// internal states not being correct.
    ///
    /// This may acquire the lock of each ancestor of `self` in turn, under the locking rules of
    /// [`LockedPtr::acquire_raw`]: the calling thread must be in a blockable context with no
    /// spinlocks held and no active `ChainLockTransaction`, must hold none of those locks, and
    /// under lockdep every `VmCowPages` lock it holds must have a lock order below that of each
    /// ancestor. As there, these are locking rules rather than `# Safety` obligations.
    ///
    /// Invokes `on_created` with `&*token` (`self`'s lock token), the new clone, and an
    /// exclusive `LockToken` for the clone's lock while both locks are held, releasing the clone's
    /// lock when `on_created` returns.
    ///
    /// # Safety
    ///
    /// * `token` must be for the lock of `self`, with no conflicting borrow of its page list live.
    /// * `self` must be a visible node that is alive.
    /// * `range` must be page aligned.
    /// * `ops` must have been constructed for `self`.
    /// * `on_created` must transition the clone to `Alive` before it returns, which is while the
    ///   lock of the clone is still held, and must pass the `RefPtr` it is given on to an owner
    ///   that unlinks the clone via `dead_transition` / `maybe_dead_transition` before the final
    ///   reference to it is dropped.
    #[inline]
    pub(in crate::vm) unsafe fn create_clone_locked<R, F>(
        &self,
        token: &mut LockToken<'_, VmCowPagesLockClass>,
        snapshot_type: SnapshotType,
        require_unidirectional: bool,
        range: VmCowRange,
        ops: &DeferredOps<'_>,
        on_created: F,
    ) -> Result<R, Status>
    where
        F: FnOnce(
            &LockToken<'_, VmCowPagesLockClass>,
            RefPtr<VmCowPages>,
            &mut LockToken<'_, VmCowPagesLockClass>,
        ) -> R,
    {
        ksync::lock!(let mut cow_clone = LockedRefPtr::empty());
        // SAFETY: Forwarded from `# Safety`; `token` witnesses an exclusive hold on `self.lock()`.
        unsafe {
            self.create_clone_locked_impl(
                snapshot_type,
                require_unidirectional,
                range,
                ops,
                cow_clone.as_mut(),
            )?;
        }
        let (child_cow, child_token) = cow_clone.as_mut().clone_ptr_locked_mut();
        Ok(on_created(token, child_cow, child_token))
    }

    /// Outlined body of [`Self::create_clone_locked`], with the same locking and panic rules.
    ///
    /// # Safety
    ///
    /// Same as [`Self::create_clone_locked`], with the calling thread holding the lock of `self`
    /// exclusively with no conflicting borrow of its locked state or page list live.
    // Kept out of line: keeps clone creation out of the generic `create_clone_locked` wrapper.
    #[inline(never)]
    unsafe fn create_clone_locked_impl(
        &self,
        snapshot_type: SnapshotType,
        require_unidirectional: bool,
        range: VmCowRange,
        ops: &DeferredOps<'_>,
        mut cow_clone: Pin<&mut LockedRefPtr>,
    ) -> Result<(), Status> {
        self.assert_canary();
        // Clones of discardable VMOs are not supported (also ensuring a discardable node never
        // becomes a parent, which `VmCowPages::recycle` relies on).
        if self.is_discardable() {
            return Err(Status::NOT_SUPPORTED);
        }
        // SAFETY: Per `# Safety`, the calling thread holds the lock of `self` exclusively.
        let mut token = unsafe { LockToken::<VmCowPagesLockClass>::new() };

        // When creating a clone the DeferredOps is not used beyond acting to serialize operations
        // on pager backed hierarchies via the page_source_lock that it holds. For why this is
        // important see the comments in `resize`.
        debug_assert!(ptr::eq(ops.cow, self));

        ltracef!("vmo {:p} offset {:#x} size {:#x}\n", self.as_raw(), range.offset, range.len);

        debug_assert!(range.is_page_aligned());
        debug_assert!(!self.is_hidden());
        self.continuous_attribution_validation_assert(&token);

        // A full snapshot is not compatible with there being a root page source. More specifically
        // a full snapshot requires that there be no unidirectional clones in the tree, and this
        // invariant is maintained by limiting unidirectional clones to only existing if there *is*
        // a root page source. Any unidirectional clones in the tree would be able to introduce /
        // modify content, which is not compatible with the notion of a full snapshot.
        if matches!(snapshot_type, SnapshotType::Full) && self.can_root_source_evict() {
            core::hint::cold_path();
            return Err(Status::NOT_SUPPORTED);
        }

        // Determine whether the snapshot type is requiring a bidirectional clone or not.
        let require_bidirectional = match snapshot_type {
            // As per the above check, a full snapshot is incompatible with unidirectional clones,
            // and so this type insists on bidirectional.
            SnapshotType::Full => true,
            // If there is a parent then a bidirectional clone is required in order to produce a
            // snapshot of any of the pages we have modified with respect to our parent. In the
            // absence of a parent there is no restriction.
            SnapshotType::Modified => self.has_parent_locked(&token),
            // Any kind of clone implements copy-on-write, so no restriction.
            SnapshotType::OnWrite => false,
        };

        // Offsets within the new clone must not overflow when projected onto the root.
        {
            let Some(child_root_parent_offset) =
                self.root_parent_offset_locked(&token).checked_add(range.offset)
            else {
                core::hint::cold_path();
                return Err(Status::INVALID_ARGS);
            };
            if child_root_parent_offset.checked_add(range.len).is_none() {
                core::hint::cold_path();
                return Err(Status::INVALID_ARGS);
            }
        }

        if require_bidirectional && require_unidirectional {
            core::hint::cold_path();
            return Err(Status::NOT_SUPPORTED);
        }
        let unidirectional = !require_bidirectional && self.can_unidirectional_clone_locked(&token);

        // Only contiguous VMOs have a source that handles free, and those may not have cow clones
        // made of them. Once there is a cow hierarchy tracking exactly what node a page was from
        // to free it is not performed, and it is assumed that therefore that we do not need to
        // free owned pages to their 'correct' object.
        assert!(
            self.page_source_type() == PageSourceType::Anonymous
                || self.page_source_type() == PageSourceType::UserPager
        );

        if unidirectional {
            // The locks that `child_range` holds are released once, at the `return` below.
            ksync::lock!(let mut child_range = ParentAndRange::empty());
            // SAFETY: `token` is for the lock of `self`, and `child_range` was just initialized
            // empty. Per the locking rules of this function, this thread may acquire the locks of
            // the ancestors of `self`.
            unsafe {
                self.find_parent_and_range_for_clone_into_locked(
                    &token,
                    child_range.as_mut(),
                    range.offset,
                    range.len,
                    false,
                );
            }
            let child_range = child_range.as_mut().project();
            let grandparent = child_range.grandparent.try_locked();
            let (target, target_token) = child_range.parent.locked_or_mut(self, &mut token);
            // SAFETY: `target_token` is for the lock of `target` (either the node that
            // `child_range.parent` holds the lock of, or `self`). `grandparent` is as
            // `find_parent_and_range_for_clone_into_locked` returns it: the locked parent of
            // `target` with its token, or `None` if `target` has no parent. No page list is
            // passed. No reference or cursor into the page list of `target` is live: for `self`
            // that is this function's `# Safety`, and this function made none into that of an
            // ancestor.
            return unsafe {
                target.clone_child_locked(
                    target_token,
                    *child_range.parent_offset,
                    *child_range.parent_limit,
                    range.len,
                    None,
                    grandparent,
                    cow_clone,
                )
            };
        }

        if require_unidirectional {
            core::hint::cold_path();
            return Err(Status::NOT_SUPPORTED);
        }

        // If this is non-zero, that means that there are pages which hardware can
        // touch, so the vmo can't be safely cloned.
        // TODO: consider immediately forking these pages.
        if self.pinned_page_count_locked(&token) != 0 {
            core::hint::cold_path();
            return Err(Status::BAD_STATE);
        }

        let compression = pmm::get_page_compression();

        // For any content that we have part or full ownership of in the range to be cloned, then
        // the child, regardless of what actual node it ends up hanging off, will gain part
        // ownership of said content. Therefore we first want to find all such content,
        // incrementing the share counts, and populating a new page list with parent content
        // markers if needed.
        // We explicitly need to do this *before* walking up because, if using parent content
        // markers, the content we are able to see is possibly determined by content markers in
        // *this* node, even if we will be able to mechanically hang the new node higher up.
        let mut page_list = VmPageList::new();

        // To account for any errors that result in needing to roll back we remember the range we
        // have processed the share counts for.
        let mut shared_end = range.offset;

        // Tracks parent content markers in the new page list
        let mut page_list_tracker = AttributionTracker::new();
        let has_parent_content_markers = self.tree_has_parent_content_markers();
        let mut result = {
            let mut page_list_populated_slots_count: u32 = 0;
            // Update any share counts for content the clone will be able to see, and populate a
            // temporary page list with any parent content markers if needed.
            let mut inserter = BatchInserter::new(&mut page_list);
            let update_share_count = |mut p: VmPageOrMarkerRef<'_>,
                                      _owner: &VmCowPages,
                                      _owner_token: &LockToken<'_, VmCowPagesLockClass>,
                                      cow_clone_offset: u64,
                                      _owner_offset: u64| {
                #[inline(always)]
                fn insert_parent_content(
                    inserter: &mut BatchInserter<'_>,
                    has_parent_content_markers: bool,
                    off: u64,
                    populated_slots_count: &mut u32,
                ) -> Result<(), Status> {
                    if has_parent_content_markers {
                        let slot = inserter.lookup_or_allocate(off)?;
                        if cfg!(feature = "experimental_continuous_per_vmo_attribution_enabled") {
                            *populated_slots_count += 1;
                        }
                        *slot = VmPageOrMarker::parent_content();
                    }
                    Ok(())
                }
                if p.is_page() {
                    let page = p.page();
                    if let Err(status) = insert_parent_content(
                        &mut inserter,
                        has_parent_content_markers,
                        cow_clone_offset - range.offset,
                        &mut page_list_populated_slots_count,
                    ) {
                        core::hint::cold_path();
                        return status;
                    }
                    // SAFETY: `page` is in the page list of `owner`, so it is in the `OBJECT`
                    // state, and the walk holds the lock of `owner`.
                    let share_count = unsafe { page.get_share_count() };
                    assert!(share_count < VmPageOrMarker::MAX_MARKER_SHARE_COUNT);
                    // SAFETY: As above.
                    unsafe { page.set_share_count(share_count + 1) };
                } else if p.is_reference() {
                    let reference = p.reference();
                    if let Err(status) = insert_parent_content(
                        &mut inserter,
                        has_parent_content_markers,
                        cow_clone_offset - range.offset,
                        &mut page_list_populated_slots_count,
                    ) {
                        core::hint::cold_path();
                        return status;
                    }
                    let compression = compression.expect("reference requires page compression");
                    // SAFETY: `reference` is a valid compressed reference in the page list of
                    // `owner`, and the walk holds the lock of `owner`.
                    let share_count = unsafe { compression.get_metadata(reference) };
                    assert!(share_count < VmPageOrMarker::MAX_MARKER_SHARE_COUNT);
                    // SAFETY: As above.
                    unsafe { compression.set_metadata(reference, share_count + 1) };
                } else if p.is_marker() && !has_parent_content_markers {
                    // Only increment marker share counts when the clone will actually see the
                    // marker. When `tree_has_parent_content_markers()` is true, we did not insert
                    // a ParentContent marker in the clone's page list above, so the clone's empty
                    // slot already represents zero and does not reference this hidden ancestor's
                    // marker.
                    p.increment_marker_share_count();
                }
                shared_end = cow_clone_offset + ::page::SIZE as u64;

                Status::NEXT
            };
            // SAFETY: `token` is for the lock of `self`, no reference or cursor into the page list
            // of `self` is live, and the ancestor lock-acquisition preconditions hold, per the
            // locking rules of this function. `update_share_count` only touches the page list of
            // `owner` through `p`: the page list it inserts into is the local `page_list`.
            let status = unsafe {
                self.for_every_owned_mutable_hierarchy_page_in_range_locked(
                    &mut token,
                    update_share_count,
                    range.offset,
                    range.len,
                )
            };
            if cfg!(feature = "experimental_continuous_per_vmo_attribution_enabled")
                && status.is_ok()
                && page_list_populated_slots_count > 0
            {
                page_list_tracker.increment(page_list_populated_slots_count);
            }
            status
        };

        if result.is_ok() {
            // The locks that `child_range` holds are released once, at the end of this block, and
            // before the rollback below, which walks up the hierarchy again.
            result = {
                ksync::lock!(let mut child_range = ParentAndRange::empty());
                // SAFETY: `token` is for the lock of `self`, and `child_range` was just
                // initialized empty. Per the locking rules of this function, this thread may
                // acquire the locks of the ancestors of `self`.
                unsafe {
                    self.find_parent_and_range_for_clone_into_locked(
                        &token,
                        child_range.as_mut(),
                        range.offset,
                        range.len,
                        true,
                    );
                }
                let child_range = child_range.as_mut().project();
                let parent_offset = *child_range.parent_offset;
                let parent_limit = *child_range.parent_limit;

                // The bidirectional clone check requires looking at the parent of where we want to
                // hang the node, which is represented by `child_range.grandparent`.
                let can_bidirectional_clone = self
                    .can_bidirectional_clone_locked(&token, child_range.grandparent.try_locked());
                if !can_bidirectional_clone {
                    core::hint::cold_path();
                    Err(Status::NOT_SUPPORTED)
                } else {
                    let (target, target_token) = child_range.parent.locked_or_mut(self, &mut token);
                    // If we found a hidden node to be our parent, then we can just hang a new node
                    // under that, otherwise we need to also create a new hidden node to place this
                    // and the new child under.
                    if target.is_hidden() {
                        let grandparent = child_range.grandparent.try_locked();
                        // SAFETY: `target_token` is for the lock of `target`, and `grandparent` is
                        // as `find_parent_and_range_for_clone_into_locked` returns it: the locked
                        // parent of `target` with its token, or `None` if `target` has no parent.
                        // `page_list` holds nothing but the parent content markers inserted above.
                        // This function made no reference or cursor into the page list of `target`,
                        // an ancestor of `self`.
                        unsafe {
                            target.clone_child_locked(
                                target_token,
                                parent_offset,
                                parent_limit,
                                range.len,
                                Some((&mut page_list, &mut page_list_tracker)),
                                grandparent,
                                cow_clone.as_mut(),
                            )
                        }
                    } else {
                        let grandparent = child_range.grandparent.try_locked_mut();
                        // SAFETY: `target` is `self`: it is visible, and the search only walks up
                        // into hidden nodes. So `target_token` is for `self.lock()`, `target` is
                        // alive, and no reference or cursor into its page list is live. It has no
                        // children (`can_bidirectional_clone_locked`) and no pinned pages (checked
                        // above), and its lock has been held throughout. `grandparent` (with its
                        // exclusive token if `Some`) and `page_list` are as for
                        // `clone_child_locked` above.
                        unsafe {
                            target.clone_new_hidden_parent_locked(
                                target_token,
                                parent_offset,
                                parent_limit,
                                range.len,
                                (&mut page_list, &mut page_list_tracker),
                                grandparent,
                                cow_clone.as_mut(),
                            )
                        }
                    }
                }
            };
        }

        // If everything went well then the clone owns the content we added the share counts for,
        // otherwise they have to be rolled back.
        if result.is_err() {
            core::hint::cold_path();
            // SAFETY: `token` is for the lock of `self` (held throughout), no reference or cursor
            // into the page list of `self` is live, and the ancestor lock-acquisition preconditions
            // hold: the locks of `child_range` have been released. However far we got is recorded
            // in `shared_end`: the share counts of the content that `self` owns in
            // `[range.offset, shared_end)` were incremented above, and `page_list`, which a failed
            // clone leaves intact, still records the content that was given a parent content
            // marker.
            unsafe {
                self.rollback_clone_share_counts(
                    &mut token,
                    range,
                    shared_end,
                    &page_list,
                    compression,
                );
            }
        }
        result
    }

    /// Undoes the share count increments of a failed `create_clone_locked` for the content that
    /// `self` owns in `[range.offset, shared_end)`. `page_list` is the page list that was being
    /// built for the clone.
    ///
    /// This may acquire the lock of each ancestor of `self` in turn, under the locking rules of
    /// [`Self::create_clone_locked`].
    ///
    /// # Safety
    ///
    /// * `_token` must be for the lock of `self`, with no conflicting borrow of its page list live,
    ///   and the lock must have been held continuously since the share counts were incremented.
    /// * The share count of all the content that `self` owns in `[range.offset, shared_end)` must
    ///   have been incremented by `create_clone_locked`, which recorded the pages and references
    ///   among it as parent content markers in `page_list` if the tree uses them.
    #[inline(always)]
    unsafe fn rollback_clone_share_counts(
        &self,
        _token: &mut LockToken<'_, VmCowPagesLockClass>,
        range: VmCowRange,
        shared_end: u64,
        page_list: &VmPageList,
        compression: Option<&VmCompression>,
    ) {
        // SAFETY: Forwarded from `# Safety`; `_token` witnesses an exclusive hold on `self.lock()`.
        unsafe {
            self.rollback_clone_share_counts_impl(range, shared_end, page_list, compression);
        }
    }

    /// Outlined body of [`Self::rollback_clone_share_counts`], with the same locking rules.
    ///
    /// # Safety
    ///
    /// Same as [`Self::rollback_clone_share_counts`], with the calling thread holding the lock of
    /// `self` exclusively with no conflicting borrow of its locked state or page list live.
    #[cold]
    #[inline(never)]
    unsafe fn rollback_clone_share_counts_impl(
        &self,
        range: VmCowRange,
        shared_end: u64,
        page_list: &VmPageList,
        compression: Option<&VmCompression>,
    ) {
        // SAFETY: Per `# Safety`, the calling thread holds the lock of `self` exclusively.
        let mut token = unsafe { LockToken::<VmCowPagesLockClass>::new() };
        let mut ctx = ();
        // Decrement the share count on all pages. As every page we can see is also owned by this,
        // and we have continuously held our lock, no page should need to be freed as a result.
        let rollback_share_count = |_ctx: &mut (),
                                    p: &mut VmPageOrMarker,
                                    _owner: &VmCowPages,
                                    this_offset: u64,
                                    _owner_offset: u64| {
            if p.is_page() {
                let page = p.page();
                // SAFETY: `page` is in the page list of `owner`, so it is in the `OBJECT` state,
                // and the walk holds the lock of `owner`.
                let share_count = unsafe { page.get_share_count() };
                debug_assert!(share_count > 0);
                // SAFETY: As above.
                unsafe { page.set_share_count(share_count.wrapping_sub(1)) };
            } else if p.is_reference() {
                let reference = p.reference();
                let compression = compression.expect("reference requires page compression");
                // SAFETY: `reference` is a valid compressed reference in the page list of
                // `owner`, and the walk holds the lock of `owner`.
                let share_count = unsafe { compression.get_metadata(reference) };
                debug_assert!(share_count > 0);
                // SAFETY: As above.
                unsafe { compression.set_metadata(reference, share_count.wrapping_sub(1)) };
            } else if p.is_marker() {
                // In non-PCM trees, all visible markers had their share count incremented by
                // `create_clone_locked`. In PCM trees, a slot that was already a marker was not
                // incremented, but a Page or Reference that we incremented (and recorded as
                // ParentContent in `page_list`) may have been concurrently converted into a Marker
                // by zero-page dedup or compression while the ancestor's lock was dropped. Note
                // that `lookup()` returns an empty slot whenever another offset in the same page
                // list node was populated, so we must explicitly check `is_parent_content()`.
                if !self.tree_has_parent_content_markers()
                    || page_list
                        .lookup(this_offset - range.offset)
                        .is_some_and(VmPageOrMarker::is_parent_content)
                {
                    p.decrement_marker_share_count();
                }
            }
            Status::NEXT
        };
        // SAFETY: `token` is for the lock of `self`, no reference or cursor into the page list of
        // `self` is live, and the ancestor lock-acquisition preconditions hold, per the locking
        // rules of this function. No pre-locked parent is passed. `rollback_share_count` only
        // touches the page list of `owner` through `p`: the page list it looks up is `page_list`,
        // which belongs to no node.
        let status = unsafe {
            self.remove_owned_hierarchy_pages_in_range_locked(
                &mut token,
                &mut ctx,
                rollback_share_count,
                |_ctx: &mut (), _owner: &VmCowPages| {},
                range.offset,
                shared_end - range.offset,
                None,
            )
        };
        debug_assert!(status.is_ok());
    }

    /// Helper for determining whether the current node should perform a dead transition or not.
    ///
    /// # Safety
    ///
    /// `token` must be for the lock of `self`.
    #[inline]
    unsafe fn should_dead_transition_locked(
        &self,
        token: &LockToken<'_, VmCowPagesLockClass>,
    ) -> bool {
        // SAFETY: Per `# Safety`, `token` is for the lock of `self`.
        !unsafe { self.has_paged_backlink_locked(token) }
            && self.children_list_len_locked(token) == 0
            && self.life_cycle_locked(token) == LifeCycle::Alive
    }

    /// Potentially transitions from Alive->Dead if the cow pages is unreachable (i.e. has no paged
    /// backlink and no children), iteratively transitioning any newly unreachable ancestors. Used
    /// by `VmObjectPaged` when it unlinks the paged backlink, prior to dropping the `RefPtr`.
    ///
    /// This acquires the lock of `self` and, if `self` has a parent, the locks of that parent and
    /// of a sibling of `self`, and then those of each ancestor that becomes unreachable in turn.
    /// The caller must hold none of the locks of the hierarchy of `self`.
    pub(in crate::vm) fn maybe_dead_transition(&self) {
        ksync::lock!(let mut guard = self
            .lock_ref()
            .lock_policy_with::<CriticalMutexOrderedPolicy>(self.lock_order() as usize));
        // With the lock now held check if we even need to do a dead transition.
        // SAFETY: `guard` holds the lock of `self`.
        if unsafe { self.should_dead_transition_locked(guard.token()) } {
            // If no parent, then there can be no sibling, so we can transition directly without
            // allocating parent/sibling `LockedPtr`s or walking ancestors.
            if !self.has_parent_locked(guard.token()) {
                // SAFETY: `guard` holds the lock of `self`. It was acquired just above, so no
                // reference or cursor into the page list of `self` is live.
                // `should_dead_transition_locked` found `self` alive, with no children and with no
                // paged backlink, and `self` has no parent.
                unsafe { self.dead_transition_root_locked(guard.as_mut().token_mut()) };
            } else {
                // Keeps the transition of a node that has no parent, above, as the fall-through
                // path.
                core::hint::cold_path();
                // Move the lock into a branch-local `CowLockGuard` so `guard` itself never has its
                // address taken on the common no-parent or early-exit fast paths.
                ksync::lock!(let mut adopt = guard.as_mut().take());
                // SAFETY: `adopt` holds the lock of `self`. It was acquired just above, so no
                // reference or cursor into the page list of `self` is live.
                // `should_dead_transition_locked` holds for `self`, which has a parent.
                unsafe { self.maybe_dead_transition_with_parent(adopt.as_mut()) };
                // SAFETY: Per the `# Safety-usable invariant` of
                // `maybe_dead_transition_with_parent`, `adopt` is released before return.
                unsafe { core::hint::assert_unchecked(adopt.is_none()) };
            }
        }
    }

    /// Outlined slow path of `maybe_dead_transition` for when `self` has a parent.
    ///
    /// This acquires the locks that [`Self::maybe_dead_transition_with_parent_single`] does, for
    /// `self` and then for each ancestor that becomes unreachable in turn. As for
    /// [`LockedPtr::acquire_raw`], the calling thread must be in a blockable context and must hold
    /// no lock of the hierarchy of `self` other than the one that `guard` holds.
    ///
    /// # Safety
    ///
    /// * `guard` must hold the lock of `self`.
    /// * `should_dead_transition_locked` must hold for `self`, and `self` must have a parent.
    /// * No reference or cursor into the page list of `self` may be live across the call.
    ///
    /// # Safety-usable invariant
    ///
    /// `guard` holds no lock when this returns: the lock that it held has been released.
    #[inline(never)]
    unsafe fn maybe_dead_transition_with_parent(&self, guard: Pin<&mut CowLockGuard<'_>>) {
        // SAFETY: The contract of `maybe_dead_transition_with_parent_single` is this function's.
        let first = unsafe { self.maybe_dead_transition_with_parent_single(guard) };
        // By the `# Safety-usable invariant` of the call above `guard` holds no lock from here on,
        // which is the `# Safety-usable invariant` of this function.
        // The reference to the node that is worked on next lives outside of the scope of the locks
        // below. It may be the last reference to that node, and the destructor that then runs
        // must not run with a `VmCowPages` lock held: every lock taken in an iteration has been
        // released by the time `deferred` is replaced or dropped.
        let mut deferred = match first {
            DeadTransitionStep::Done => return,
            DeadTransitionStep::Retry => None,
            DeadTransitionStep::Next(next) => Some(next),
        };
        loop {
            // There is a single way out of the scope of `guard`, so that the code to release its
            // lock exists once.
            let step = {
                let cur = deferred.as_deref().unwrap_or(self);
                ksync::lock!(let mut guard = cur
                    .lock_ref()
                    .lock_policy_with::<CriticalMutexOrderedPolicy>(cur.lock_order() as usize));
                // SAFETY: `guard` holds the lock of `cur`.
                if !unsafe { cur.should_dead_transition_locked(guard.token()) } {
                    DeadTransitionStep::Done
                } else if !cur.has_parent_locked(guard.token()) {
                    // SAFETY: `guard` holds the lock of `cur`. It was acquired just above, so no
                    // reference or cursor into the page list of `cur` is live.
                    // `should_dead_transition_locked` found `cur` alive, with no children and with
                    // no paged backlink, and `cur` has no parent.
                    unsafe { cur.dead_transition_root_locked(guard.as_mut().token_mut()) };
                    DeadTransitionStep::Done
                } else {
                    ksync::lock!(let mut adopt = guard.as_mut().take());
                    // SAFETY: `adopt` holds the lock of `cur`. It was acquired just above, so no
                    // reference or cursor into the page list of `cur` is live.
                    // `should_dead_transition_locked` holds for `cur`, which has a parent.
                    let step =
                        unsafe { cur.maybe_dead_transition_with_parent_single(adopt.as_mut()) };
                    // SAFETY: Per the `# Safety-usable invariant` of
                    // `maybe_dead_transition_with_parent_single`, `adopt` is released before
                    // return.
                    unsafe { core::hint::assert_unchecked(adopt.is_none()) };
                    step
                }
            };
            match step {
                DeadTransitionStep::Done => return,
                DeadTransitionStep::Retry => {}
                DeadTransitionStep::Next(next) => deferred = Some(next),
            }
        }
    }

    /// Makes a single attempt at the dead transition of `self`, which has a parent.
    ///
    /// This acquires the locks of the parent of `self` and of a sibling of `self`, and may
    /// acquire the locks of the ancestors of the parent and of their right siblings. It may also
    /// release the lock of `self` and acquire it again. As for [`LockedPtr::acquire_raw`], the
    /// calling thread must be in a blockable context and must hold no lock of the hierarchy of
    /// `self` other than the one that `guard` holds.
    ///
    /// # Safety
    ///
    /// * `guard` must hold the lock of `self`.
    /// * `should_dead_transition_locked` must hold for `self`, and `self` must have a parent.
    /// * No reference or cursor into the page list of `self` may be live across the call.
    ///
    /// # Safety-usable invariant
    ///
    /// `guard` holds no lock when this returns: the lock that it held has been released.
    unsafe fn maybe_dead_transition_with_parent_single(
        &self,
        mut guard: Pin<&mut CowLockGuard<'_>>,
    ) -> DeadTransitionStep {
        // We perform a dead transition if `should_dead_transition_locked` is true, but in order to
        // do the transition we require holding multiple locks. Due to races with either other
        // attempts at dead transitions, or other creation and deletions modifying the tree, the
        // caller may need to retry the lock acquisitions until we can get a stable snapshot.
        // The purpose of acquiring all the locks here is to ensure that once we begin a dead
        // transition we can continuously hold all the locks that lead to that decision (namely our
        // own), otherwise we would need to reason about our state potentially changing mid way
        // through after dropping our lock.
        // The locks we need to be holding to do a dead transition are: our own, our parent (if we
        // have one) and our sibling (if we have one). The sibling is a bit nuanced as we generally
        // only want the right sibling (i.e. next in parents child list), and if no right sibling
        // can skip. The exception being when our parent is hidden and has exactly two children, in
        // which case the left sibling is required to perform the hidden parent merge step.

        // Declared before every lock scope below, so that it is dropped after all of the locks
        // have been released, those of `maybe_dead_transition_with_left_sibling` included: it may
        // hold the last reference to the sibling.
        let mut sibling_ref: Option<RefPtr<VmCowPages>> = None;
        // Use a subscope as we potentially need to drop and then reacquire the locks. There is a
        // single way out of it, so that the code to release each of its locks exists once.
        let first_phase = {
            // SAFETY: Per `# Safety`, `guard` holds the lock of `self`.
            let token = unsafe { guard.as_mut().token_mut_unchecked() };
            // Callers verify `should_dead_transition_locked()` and the parent under the lock and
            // transfer the held lock here without dropping it.
            // SAFETY: `token` is for the lock of `self`, which `guard` holds.
            debug_assert!(unsafe { self.should_dead_transition_locked(token) });
            debug_assert!(self.has_parent_locked(token));
            // SAFETY: The reference to the parent that `self` holds is only released as the
            // result of `dead_transition_locked`, which is returned to the caller once the lock
            // of the parent has been released.
            let parent = unsafe { self.parent_lock_init_locked(token) }
                .expect("a node whose dead transition needs its parent has one");
            ksync::lock!(let mut parent = parent);
            let (parent_cow, parent_token) = parent.as_mut().locked_mut();
            let parent_children = parent_cow.children_list_len_locked(parent_token);
            if parent_children == 1 {
                // If we are the only child, then no need to check for siblings.
                // SAFETY: `guard` holds the lock of `self` and `parent_token` is for the lock of
                // `parent_cow`, the parent of `self`. `self` is the only child, so there is no
                // sibling to give. The reference that is returned is not dropped before `parent`
                // has released its lock. The other clauses are those of `# Safety`.
                ControlFlow::Break(DeadTransitionStep::Next(unsafe {
                    self.dead_transition_locked(token, parent_cow, parent_token, None)
                }))
            } else {
                // First check if there is a sibling to our right.
                // SAFETY: `parent_token` is for the lock of `parent_cow`, the parent of `self`, so
                // `self` is in its child list.
                let next_sibling = unsafe { parent_cow.next_sibling_locked(parent_token, self) };
                if let Some(next_sibling) = next_sibling {
                    // We found a sibling to our right, and so we can acquire its lock without
                    // dropping our own. However, we do need to drop the parent lock to do so. To
                    // do this we take a RefPtr to the sibling to ensure it stays alive, before
                    // dropping the parent lock, acquiring the sibling lock and reacquiring the
                    // parent lock. A new LockedPtr is used for the parent acquisition simply to
                    // allow the default destruction order to correctly release the locks in order.
                    // SAFETY: `next_sibling` is in the child list of `parent_cow`, whose lock is
                    // held, so it is live for the duration of the call. It is a `VmCowPages`, a
                    // reference-counted object that `VmCowPages::recycle` frees.
                    let sibling =
                        unsafe { RefPtr::make_ref_ptr_upgrade_from_raw(next_sibling.as_ptr()) }
                            .expect("a child in the child list of its parent is live");
                    let sibling: &VmCowPages = sibling_ref.insert(sibling);
                    parent.as_mut().release();
                    // `lock_order()` returns 0 when lockdep is disabled, so arithmetic on lock
                    // orders wraps.
                    let order = self.lock_order().wrapping_add(1);
                    ksync::lock!(let sibling = LockedPtr::with_order(sibling, order));
                    // SAFETY: As for `parent` above.
                    let parent2 = unsafe { self.parent_lock_init_locked(token) }
                        .expect("a node whose lock is held keeps its parent");
                    ksync::lock!(let mut parent2 = parent2);
                    let (parent_cow, parent_token) = parent2.as_mut().locked_mut();
                    let (sibling_cow, sibling_token) = sibling.as_mut().locked_mut();
                    // We have continuously held our lock, so we know that our parent is unchanged
                    // for us, but check if this is still our sibling or not by recalculating and
                    // comparing.
                    // SAFETY: `parent_token` is for the lock of `parent_cow`, the parent of
                    // `self`, so `self` is in its child list.
                    let next_sibling =
                        unsafe { parent_cow.next_sibling_locked(parent_token, self) };
                    if next_sibling.is_none_or(|next| !ptr::eq(next.as_ptr(), sibling_cow)) {
                        // We raced and this sibling has gone away. Signal the caller to retry from
                        // the top.
                        core::hint::cold_path();
                        ControlFlow::Break(DeadTransitionStep::Retry)
                    } else {
                        // SAFETY: `guard` holds the lock of `self`, `parent_token` is for the lock
                        // of `parent_cow` (the parent of `self`), and `sibling_token` is for the
                        // lock of `sibling_cow` (the child following `self` in the child list of
                        // `parent_cow`). The locks of the parent and of the sibling were acquired
                        // just above, so no reference or cursor into their page lists is live. The
                        // reference that is returned is not dropped before `parent2` has released
                        // its lock. The other clauses are those of `# Safety`.
                        ControlFlow::Break(DeadTransitionStep::Next(unsafe {
                            self.dead_transition_locked(
                                token,
                                parent_cow,
                                parent_token,
                                Some((sibling_cow, sibling_token)),
                            )
                        }))
                    }
                } else if !parent_cow.is_hidden() || parent_children != 2 {
                    // There is no right sibling, so check if we need to get the left sibling. The
                    // left sibling is needed only if the parent is hidden and we are one of
                    // exactly two children.
                    // SAFETY: `guard` holds the lock of `self` and `parent_token` is for the lock
                    // of `parent_cow`, the parent of `self`. `self` has no right sibling, and
                    // `parent_cow` is not a hidden node with two children, so no sibling is to be
                    // given. The lock of the parent was acquired just above, so no reference or
                    // cursor into its page list is live. The reference that is returned is not
                    // dropped before `parent` has released its lock. The other clauses are those
                    // of `# Safety`.
                    ControlFlow::Break(DeadTransitionStep::Next(unsafe {
                        self.dead_transition_locked(token, parent_cow, parent_token, None)
                    }))
                } else {
                    // Create a RefPtr to hold the sibling alive and stash the current raw value of
                    // the parent (so we can detect any races later) then drop all the locks.
                    // SAFETY: `parent_token` is for the lock of `parent_cow`.
                    let first_child = unsafe { parent_cow.first_child_locked(parent_token) }
                        .expect("a node with two children has a first child");
                    debug_assert!(!ptr::eq(first_child, self));
                    // SAFETY: `first_child` is in the child list of `parent_cow`, whose lock is
                    // held, so it is live for the duration of the call. It is a `VmCowPages`, a
                    // reference-counted object that `VmCowPages::recycle` frees through any
                    // pointer to it.
                    let sibling =
                        unsafe { RefPtr::make_ref_ptr_upgrade_from_raw(first_child.as_raw()) };
                    let sibling: &VmCowPages = sibling_ref
                        .insert(sibling.expect("a child in the child list of its parent is live"));
                    ControlFlow::Continue((sibling, NonNull::from(parent_cow)))
                }
            }
        };
        guard.as_mut().release();
        match first_phase {
            ControlFlow::Break(step) => step,
            // Every lock has been released, and `sibling_ref` keeps the left sibling alive until
            // the locks that are acquired next have been released as well.
            ControlFlow::Continue((sibling, parent_raw)) => {
                self.maybe_dead_transition_with_left_sibling(sibling, parent_raw)
            }
        }
    }

    /// The left sibling path of `maybe_dead_transition_with_parent_single`, for after it has
    /// released every lock. `sibling` is the left sibling that `self` had while `parent_raw` was
    /// its parent. Acquires the locks of `sibling`, of `self` and of the parent of `self`, in that
    /// order, and makes the dead transition of `self` if it still needs one and neither the parent
    /// nor the sibling changed in the meantime. `parent_raw` is only compared with the parents
    /// that the two nodes then have, and is never dereferenced.
    ///
    /// As for [`LockedPtr::acquire_raw`], the calling thread must be in a blockable context and
    /// must hold no lock of the hierarchy of `self`.
    // Kept out of line: this keeps its three lock acquisitions, and the stack slots of their
    // guards, out of `maybe_dead_transition_with_parent_single`.
    #[inline(never)]
    fn maybe_dead_transition_with_left_sibling(
        &self,
        sibling: &VmCowPages,
        parent_raw: NonNull<VmCowPages>,
    ) -> DeadTransitionStep {
        // Reacquire the locks, sibling first as it is to the 'left' in list order.
        ksync::lock!(let sibling_locked = LockedPtr::new(sibling));
        // We could have the same lock order as our sibling, so we use the gap in the lock orders
        // to acquire. `lock_order()` returns 0 when lockdep is disabled, so arithmetic on lock
        // orders wraps.
        let order = sibling.lock_order().wrapping_add(1);
        ksync::lock!(let guard = self
            .lock_ref()
            .lock_policy_with::<CriticalMutexOrderedPolicy>(order as usize));
        let token = guard.as_mut().token_mut();
        let (sibling_cow, sibling_token) = sibling_locked.as_mut().locked_mut();
        // With our lock reacquired, check that this still needs a dead transition, as it could
        // already have been done by someone else.
        // SAFETY: `token` is for the lock of `self`, which `guard` holds.
        if !unsafe { self.should_dead_transition_locked(token) } {
            core::hint::cold_path();
            DeadTransitionStep::Done
        } else if self.parent_locked(token).map(NonNull::from) != Some(parent_raw)
            || sibling_cow.parent_locked(sibling_token).map(NonNull::from) != Some(parent_raw)
        {
            // With both us and our sibling locked check that they are indeed still our sibling by
            // ensuring we both have the same original parent. This check failing would imply that
            // our sibling got dead transitioned and we merged with the parent. We might still need
            // a dead transition, but the locks we need are now all different so we just retry from
            // the top.
            core::hint::cold_path();
            DeadTransitionStep::Retry
        } else {
            // SAFETY: The reference to the parent that `self` holds is only released as the
            // result of `dead_transition_locked`, which is returned to the caller once the lock
            // of the parent has been released.
            let parent = unsafe { self.parent_lock_init_locked(token) }
                .expect("a node whose dead transition needs its parent has one");
            ksync::lock!(let parent = parent);
            let (parent_cow, parent_token) = parent.as_mut().locked_mut();
            // Even if parent didn't change it could have gained new children and we might be
            // needing to acquire a right sibling instead. For simplicity just retry.
            if parent_cow.children_list_len_locked(parent_token) != 2 {
                core::hint::cold_path();
                DeadTransitionStep::Retry
            } else {
                // SAFETY: `token` is for `self.lock()`, `parent_token` is for the lock of
                // `parent_cow` (the parent of `self`), and `sibling_token` is for the lock of
                // `sibling_cow`. `parent_cow` is the parent of both and has exactly two children.
                // The two are different nodes, as the lock of each was acquired above, so
                // `sibling_cow` is the other child of `parent_cow`. `should_dead_transition_locked`
                // holds for `self`, so it is alive, with no children and with no paged backlink.
                // All three locks were acquired above, so no reference or cursor into the page
                // lists of the three nodes and no reference to the continuous attribution tracker
                // of the parent is live. The reference that is returned is not dropped before
                // `parent` has released its lock.
                DeadTransitionStep::Next(unsafe {
                    self.dead_transition_locked(
                        token,
                        parent_cow,
                        parent_token,
                        Some((sibling_cow, sibling_token)),
                    )
                })
            }
        }
    }

    /// Fast path for transitioning a root `VmCowPages` (with no parent) from Alive->Dead without
    /// allocating parent/sibling `LockedPtr`s or returning a deferred parent `RefPtr`.
    ///
    /// This acquires the `lock` of each cursor whose root is `self`. As for
    /// [`LockedPtr::acquire_raw`], the calling thread must be in a blockable context.
    ///
    /// # Safety
    ///
    /// * `_token` must be for the lock of `self`.
    /// * `self` must be alive and unreachable: it must have no paged backlink, no parent and no
    ///   children, so that nothing can use its content any more.
    /// * No reference or cursor into the page list of `self` may be live across the call.
    #[inline(always)]
    unsafe fn dead_transition_root_locked(&self, _token: &mut LockToken<'_, VmCowPagesLockClass>) {
        // SAFETY: Forwarded from `# Safety`; `_token` witnesses an exclusive hold on `self.lock()`.
        unsafe { self.dead_transition_root_locked_impl() };
    }

    /// Outlined body of [`Self::dead_transition_root_locked`].
    ///
    /// # Safety
    ///
    /// Same as [`Self::dead_transition_root_locked`], with the calling thread holding the lock of
    /// `self` exclusively with no conflicting borrow of its locked state live.
    // Kept out of line: this keeps the `ScopedPageFreedList` and the large `BatchPQRemove` buffer
    // out of the stack frames of its callers.
    #[inline(never)]
    unsafe fn dead_transition_root_locked_impl(&self) {
        // SAFETY: Per `# Safety`, the caller holds the lock of `self` exclusively.
        let mut token = unsafe { LockToken::<VmCowPagesLockClass>::new() };
        let token = &mut token;
        // Root-only fast path of `dead_transition_locked`; see `dead_transition_locked` for general
        // lifecycle and locking details.
        debug_assert!(!self.has_parent_locked(token));
        self.assert_canary();
        debug_assert!(self.life_cycle_locked(token) == LifeCycle::Alive);
        self.set_life_cycle_locked(token, LifeCycle::Dying);

        // Close any PageSource before removing pages (see `dead_transition_locked`).
        if let Some(ps) = self.page_source() {
            ps.close();
        }

        // With no mappings or children referencing us, our priority count must be zero.
        debug_assert!(self.high_priority_count_locked(token) == 0);
        self.continuous_attribution_validation_assert(token);

        if !self.is_hidden() {
            // Clear out all pages and references in our page list.
            stack_pin_init!(let freed_list = ScopedPageFreedList::new());
            // SAFETY: Per `# Safety`, `token` is for the lock of `self`, and no reference or
            // cursor into the page list of `self` is live. `self` is not a hidden node, and
            // `freed_list` is freed against `self` below.
            unsafe { self.release_all_owned_pages_root_locked(token, freed_list.as_mut()) };
            // SAFETY: Every page in `freed_list` was put there by
            // `release_all_owned_pages_root_locked`, which removed it from the page list of
            // `self` and from the page queues. If `self` is contiguous, its page source was
            // closed above, so by the `# Safety-usable invariant` of `PageSource::close` its
            // provider is detached. `dead_transition_locked` runs in initialized, blockable,
            // non-interrupt `ThreadState::Running` context with no spinlocks, thread lock, local
            // scheduler `queue_lock_`, or conflicting current `Thread`/`SchedulerState` ref held.
            unsafe { freed_list.as_mut().free_pages(self) };
            debug_assert!(self.page_list_locked(token).is_empty());
        } else {
            core::hint::cold_path();
            // All pages, references, and markers should have been cleaned up when this hidden
            // node's children went away (or merged into its remaining child).
            debug_assert!(self.page_list_locked(token).has_no_page_ref_or_marker());
            self.page_list_locked_mut(token).clear();
        }

        // Unlike `dead_transition_locked` where `remove_child_locked` cleans up any cursors, here
        // we have no parent and must erase from any cursor lists directly. As we have no parent
        // and cannot have children the root and current cursor lists must be equivalent, so we
        // only need to process one.
        // SAFETY: Per `# Safety`, `token` is for the lock of `self`, which has no children, so a
        // cursor whose root it is has not left it.
        unsafe { TreeWalkCursorNode::erase_all(self, token) };
        // SAFETY: Per `# Safety`, `token` is for the lock of `self`.
        unsafe { self.debug_assert_cursor_lists_empty_locked(token) };
        debug_assert!(self.life_cycle_locked(token) == LifeCycle::Dying);
        self.set_life_cycle_locked(token, LifeCycle::Dead);
    }

    /// Transitions a child `VmCowPages` (with a parent) from Alive->Dead, freeing pages and
    /// cleaning up state. Responsibility of the caller to validate that it is correct to be doing
    /// this transition. `parent` must be the parent of `self`, and `sibling` must be as documented
    /// in `remove_child_locked`. Returns its former parent `RefPtr`, which the caller must check
    /// if a dead transition is needed and then release the `RefPtr`.
    ///
    /// This may acquire the locks of the ancestors of `parent` and of their right siblings. As for
    /// [`LockedPtr::acquire_raw`], the calling thread must be in a blockable context and must hold
    /// no lock of the hierarchy other than those of `self`, of `parent` and of `sibling`.
    ///
    /// # Safety
    ///
    /// * `_token` must be for the lock of `self`, `_parent_token` for the lock of `parent`, and
    ///   `sibling`'s token (if any) for the lock of `sibling`.
    /// * `self` must be alive and unreachable: it must have no paged backlink and no children, so
    ///   that nothing can use its content any more.
    /// * `parent` must be the parent of `self`.
    /// * `sibling` must be as [`Self::remove_child_locked`] requires of it, with `self` as the
    ///   child that is removed from `parent`.
    /// * No reference or cursor into the page list of `self`, of `parent` or of `sibling`, and no
    ///   reference to the continuous attribution tracker of `parent`, may be live across the call.
    /// * The reference that is returned may be the last one to `parent`: the caller must not drop
    ///   it before it has released the lock of `parent`.
    #[inline(always)]
    unsafe fn dead_transition_locked(
        &self,
        _token: &mut LockToken<'_, VmCowPagesLockClass>,
        parent: &VmCowPages,
        _parent_token: &mut LockToken<'_, VmCowPagesLockClass>,
        sibling: Option<(&VmCowPages, &mut LockToken<'_, VmCowPagesLockClass>)>,
    ) -> RefPtr<VmCowPages> {
        // SAFETY: Forwarded from `# Safety`; `_token`, `_parent_token`, and `sibling`'s token
        // witness exclusive holds on the locks of `self`, `parent`, and `sibling` (if any).
        unsafe { self.dead_transition_locked_impl(parent, sibling.map(|(s, _)| s)) }
    }

    /// Outlined body of [`Self::dead_transition_locked`].
    ///
    /// # Safety
    ///
    /// Same as [`Self::dead_transition_locked`], with the calling thread holding the locks of
    /// `self`, `parent`, and `sibling` (if any) exclusively with no conflicting borrow live.
    // Kept out of line: this keeps the `ScopedPageFreedList` out of the stack frame of
    // `maybe_dead_transition_with_parent_single`, which calls this from several places.
    #[inline(never)]
    unsafe fn dead_transition_locked_impl(
        &self,
        parent: &VmCowPages,
        sibling: Option<&VmCowPages>,
    ) -> RefPtr<VmCowPages> {
        // SAFETY: Per `# Safety`, the caller holds the lock of `self` exclusively. `parent` is the
        // parent of `self`, so it is not `self`, and the token for its lock is made below.
        let mut token = unsafe { LockToken::<VmCowPagesLockClass>::new() };
        let token = &mut token;
        // SAFETY: Per `# Safety`, the caller holds the lock of `parent` exclusively.
        let mut parent_token = unsafe { LockToken::<VmCowPagesLockClass>::new() };

        self.assert_canary();
        debug_assert!(self.life_cycle_locked(token) == LifeCycle::Alive);
        // Change our life cycle to the dying state so that if we need to drop the lock no other
        // attempts are made at performing a dead transition.
        self.set_life_cycle_locked(token, LifeCycle::Dying);

        // Close any PageSource. It does not matter if we do this before or after removing the
        // pages, as we hold the lock continuously, but it makes more sense (and is slightly more
        // efficient for the PhysicalPageProvider) to notify the close before.
        if let Some(ps) = self.page_source() {
            ps.close();
        }

        // To prevent races with a hidden parent creation or merging, it is necessary to hold the
        // lock over the is_hidden and parent check and into the subsequent removal call.

        // At the point of destruction we should no longer have any mappings or children still
        // referencing us, and by extension our priority count must therefore be back to zero.
        debug_assert!(self.high_priority_count_locked(token) == 0);
        self.continuous_attribution_validation_assert(token);

        if !self.is_hidden() {
            // Clear out all content that we can see. This means dropping references to any pages
            // in our parents, as well as removing any pages in our own page list.
            stack_pin_init!(let freed_list = ScopedPageFreedList::new());
            // SAFETY: The whole of `self` is released, from offset 0. Per `# Safety`, `token` is
            // for the lock of `self` and `parent_token` for the lock of `parent`, which is the
            // parent of `self`, and no reference or cursor into the page list of either and no
            // reference to the continuous attribution tracker of `parent` is live. `self` is not
            // a hidden node, and `freed_list` is freed against `self` below.
            unsafe {
                self.release_owned_pages_locked(
                    token,
                    0,
                    Some((parent, &parent_token)),
                    freed_list.as_mut(),
                );
            }
            // SAFETY: Every page in `freed_list` was put there by `release_owned_pages_locked`,
            // which removed it from the page list of `self` or of one of its ancestors and from
            // the page queues. If `self` has a page source, it was closed above, so if `self` is
            // contiguous its provider is detached, by the `# Safety-usable invariant` of
            // `PageSource::close`. Teardown runs in initialized, blockable, non-interrupt
            // `ThreadState::Running` context with no spinlocks, thread lock, local scheduler
            // `queue_lock_`, or conflicting current `Thread`/`SchedulerState` reference held.
            unsafe { freed_list.as_mut().free_pages(self) };
            debug_assert!(self.page_list_locked(token).is_empty());
        } else {
            core::hint::cold_path();
            // All pages, references, and markers should have been cleaned up when this hidden
            // node's children went away (or merged into its remaining child).
            debug_assert!(self.page_list_locked(token).has_no_page_ref_or_marker());
            self.page_list_locked_mut(token).clear();
        }

        debug_assert!(self.has_parent_locked(token));
        debug_assert!(self.parent_locked(token).is_some_and(|p| ptr::eq(p, parent)));
        // The token for the lock of `sibling` is only made if there is a sibling.
        let mut sibling = sibling.map(|sibling| {
            // SAFETY: Per `# Safety`, the caller holds the lock of `sibling` exclusively.
            (sibling, unsafe { LockToken::<VmCowPagesLockClass>::new() })
        });
        // SAFETY: `parent_token`, `token`, and the token of `sibling` (if there is one) are for
        // the locks of `parent`, `self`, and `sibling`. Per `# Safety`, `self` is a child of
        // `parent`, which stays its parent until it is taken below, `sibling` is as
        // `remove_child_locked` requires, and no reference or cursor into the page list of
        // `parent` or of the sibling is live.
        unsafe {
            parent.remove_child_locked(
                &mut parent_token,
                self,
                token,
                sibling.as_mut().map(|(sibling, sibling_token)| (*sibling, sibling_token)),
            );
        }

        // We removed a child from the parent, and so it may also need to be cleaned.
        // Avoid recursing destructors and dead transitions when we delete our parent by using the
        // deferred deletion method, i.e. return the parent and have the caller call dead
        // transition on it.
        // SAFETY: Per `# Safety`, `token` is for the lock of `self`, and the caller holds the lock
        // of `parent` and does not drop the reference, which is returned to it, before it has
        // released that lock.
        let deferred = unsafe { self.take_parent_locked(token) };

        // SAFETY: Per `# Safety`, `token` is for the lock of `self`.
        unsafe { self.debug_assert_cursor_lists_empty_locked(token) };

        // Due to the potential lock dropping earlier double check our life cycle is what we
        // expect.
        debug_assert!(self.life_cycle_locked(token) == LifeCycle::Dying);
        self.set_life_cycle_locked(token, LifeCycle::Dead);
        deferred.expect("a node that is removed from its parent has one")
    }

    /// Fast path for releasing all owned pages of a root `VmCowPages` (with no parent).
    ///
    /// # Safety
    ///
    /// * `token` must be for the lock of `self`.
    /// * `self` must not be a hidden node: the content of its page list is released without
    ///   looking at a share count, so it must have no other owner.
    /// * `freed_list` must only later be freed against `self` or another `VmCowPages` in the same
    ///   hierarchy.
    /// * No reference or cursor into the page list of `self` may be live across the call.
    #[inline(always)]
    unsafe fn release_all_owned_pages_root_locked(
        &self,
        token: &mut LockToken<'_, VmCowPagesLockClass>,
        freed_list: Pin<&mut ScopedPageFreedList>,
    ) {
        debug_assert!(!self.is_hidden());
        debug_assert!(!self.has_parent_locked(token));
        debug_assert!(self.parent_limit_locked(token) == 0);

        #[cfg(feature = "experimental_continuous_per_vmo_attribution_enabled")]
        let mut populated_slots_removed_from_this: u32 = 0;

        let mut page_remover = BatchPQRemove::new(freed_list);
        self.page_list_locked_mut(token).remove_all_content(|mut p| {
            #[cfg(feature = "experimental_continuous_per_vmo_attribution_enabled")]
            if p.is_page_or_ref() || p.is_parent_content() {
                populated_slots_removed_from_this += 1;
            }
            // SAFETY: `p` was removed from a slot of the page list of `self`, whose lock is held
            // until after the `flush` below (`# Safety`). Per `# Safety` `self` is not a hidden
            // node, so a page or a reference in its page list has no other owner, and
            // `freed_list` is only freed against the hierarchy of `self`.
            unsafe { page_remover.push_content(&mut p) };
        });
        page_remover.flush();

        // Must record these to the `continuous_attribution_tracker` before returning.
        #[cfg(feature = "experimental_continuous_per_vmo_attribution_enabled")]
        if populated_slots_removed_from_this > 0 {
            self.continuous_attribution_tracker_locked_mut(token)
                .decrement(populated_slots_removed_from_this);
        }
    }

    /// Removes the specified child from this object's child list and performs any hierarchy
    /// updates that need to happen as a result. This does not modify the parent of the removed
    /// child and if this is not being called due to `removed` being destructed it is the caller's
    /// responsibility to correct its parent.
    /// If `removed` has a sibling to its right (i.e. next in the child list) then `sibling` must
    /// be that sibling. The exception being if this is a hidden node with two children, in which
    /// case if `removed` is the right child then `sibling` should be set to the left child.
    ///
    /// This may acquire the locks of the ancestors of `self` and of their right siblings. As for
    /// [`LockedPtr::acquire_raw`], the calling thread must be in a blockable context and must hold
    /// no lock of the hierarchy other than those of `self`, of `removed` and of `sibling`.
    ///
    /// # Safety
    ///
    /// * `_token` must be for the lock of `self`, `_removed_token` for the lock of `removed`, and
    ///   `sibling`'s token (if any) for the lock of `sibling`.
    /// * `removed` must be a child of `self`: it is in the child list of `self` and holds a
    ///   reference to `self` as its parent, which this does not release.
    /// * `sibling`, if any, must be a child of `self` other than `removed`. If `self` is a hidden
    ///   node with exactly two children, `sibling` must be given, and so be the other child of
    ///   `self`.
    /// * No reference or cursor into the page list of `self` or of `sibling` may be live across
    ///   the call.
    #[inline(always)]
    unsafe fn remove_child_locked(
        &self,
        _token: &mut LockToken<'_, VmCowPagesLockClass>,
        removed: &VmCowPages,
        _removed_token: &mut LockToken<'_, VmCowPagesLockClass>,
        sibling: Option<(&VmCowPages, &mut LockToken<'_, VmCowPagesLockClass>)>,
    ) {
        // SAFETY: Forwarded from `# Safety`; `_token`, `_removed_token`, and `sibling`'s token
        // witness exclusive holds on the locks of `self`, `removed`, and `sibling` (if any).
        unsafe { self.remove_child_locked_impl(removed, sibling.map(|(s, _)| s)) };
    }

    /// Outlined body of [`Self::remove_child_locked`].
    ///
    /// # Safety
    ///
    /// Same as [`Self::remove_child_locked`], with the calling thread holding the locks of `self`,
    /// `removed`, and `sibling` (if any) exclusively with no conflicting borrow live.
    #[inline(never)]
    unsafe fn remove_child_locked_impl(&self, removed: &VmCowPages, sibling: Option<&VmCowPages>) {
        // SAFETY: Per `# Safety`, the caller holds the lock of `self` exclusively.
        let mut token = unsafe { LockToken::<VmCowPagesLockClass>::new() };
        let token = &mut token;
        // SAFETY: Per `# Safety`, the caller holds the lock of `removed`, which is not `self`,
        // exclusively.
        let mut removed_token = unsafe { LockToken::<VmCowPagesLockClass>::new() };
        let removed_token = &mut removed_token;
        // The token for the lock of `sibling` is only made if there is a sibling.
        let mut sibling = sibling.map(|sibling| {
            // SAFETY: Per `# Safety`, the caller holds the lock of `sibling`, which is neither
            // `self` nor `removed`, exclusively.
            (sibling, unsafe { LockToken::<VmCowPagesLockClass>::new() })
        });

        self.assert_canary();

        self.continuous_attribution_validation_assert(token);

        // If we have a sibling to the right of the removed node then update any cursors to point
        // there, otherwise find the next valid sibling starting from our parent, which we already
        // hold the lock for.
        // We only want to move the cursors to the sibling if it is the sibling immediately to the
        // right of the removed node. If the sibling is to the left (which can happen when deleting
        // the right child of a hidden parent), we should instead move the cursors to the parent's
        // sibling.
        // SAFETY: Per `# Safety`, `token` is for the lock of `self`, and `removed` is in the child
        // list of `self`.
        let next_sibling = unsafe { self.next_sibling_locked(token, removed) };
        match &mut sibling {
            Some((sibling, sibling_token))
                if next_sibling.is_some_and(|next| ptr::eq(next.as_ptr(), *sibling)) =>
            {
                // SAFETY: Per `# Safety`, `removed_token` is for the lock of `removed` and
                // `sibling_token` for the lock of `sibling`, which is a child of `self` other
                // than `removed`. A child whose lock is held has not started its dead transition,
                // so it is alive.
                unsafe {
                    TreeWalkCursorNode::move_all_to_sibling(
                        removed,
                        removed_token,
                        sibling,
                        sibling_token,
                    );
                }
            }
            _ => {
                // For the locking rules of the walk to the next sibling: by the locking rules of
                // this function the thread holds none of the locks of the ancestors of `self` or
                // of their right siblings. The locks that it does hold are those of `self` and of
                // children of `self`, whose lock orders are below that of `self`.
                // SAFETY: Per `# Safety`, `removed_token` is for the lock of `removed` and `token`
                // for the lock of `self`, which is the parent of `removed`, and so is not
                // `removed`. `self` has a child, so it is alive.
                unsafe {
                    TreeWalkCursorNode::move_all_to_sibling_of_parent(
                        removed,
                        removed_token,
                        self,
                        token,
                    );
                }
            }
        }
        // Moving the cursors should have implicitly cleared any root references since cursors can
        // never be positioned outside their subtree.
        // SAFETY: Per `# Safety`, `removed_token` is for the lock of `removed`.
        unsafe { removed.debug_assert_cursor_lists_empty_locked(removed_token) };

        // SAFETY: Per `# Safety`, `token` is for the lock of `self`, and `removed` is in the
        // child list of `self`.
        unsafe { self.drop_child_locked(token, removed) };

        // Note that due to a previous failed merge a hidden vmo could have had a single child,
        // which leaves it with none. Only attempt to merge if exactly 1 child remains.
        //
        // Additionally the merge must be skipped if there are any pending child range updates on
        // this node. Such an update was recorded by an operation on this node (e.g. zero page
        // deduplication or compression) that has since dropped our lock, and will later walk our
        // children to remove any mappings to content it changed or freed. Merging would move our
        // content into the remaining child, without updating its mappings, and detach the child
        // from us, preventing the range update from finding it, leaving the child with a mapping
        // to a page that may be freed. Leaving the hidden node with a single child is valid, it
        // will just be an inefficient extra node in the tree until the remaining child goes away.
        if !self.is_hidden()
            || self.children_list_len_locked(token) != 1
            || self.pending_child_range_updates_locked(token) != 0
        {
            // Things should be consistent after dropping the child.
            self.continuous_attribution_validation_assert(token);
            return;
        }

        // `self` is a hidden node that had exactly two children, so the other one was given.
        let Some((sibling, sibling_token)) = &mut sibling else {
            unreachable!("a hidden node with two children must be given the remaining child");
        };
        let sibling = *sibling;
        // SAFETY: `token` and `sibling_token` are for the locks of `self` and `sibling`, and
        // `sibling` is the only child that `self`, a hidden node, has left. No reference or cursor
        // into the page list of either is live.
        if !unsafe { self.merge_content_with_child_locked(token, sibling, sibling_token) } {
            // Merge failed, leave the hidden parent. It will get cleaned up once the child goes
            // away, there will just be an inefficient extra node in the tree until then.
            return;
        }

        // SAFETY: Per `# Safety`, `token` is for the lock of `self`.
        debug_assert!(
            unsafe { self.first_child_locked(token) }.is_some_and(|c| ptr::eq(c, sibling))
        );

        // The child which removed itself and led to the invocation should have a reference
        // to us, in addition to child.parent which we are about to clear.
        debug_assert!(self.ref_count().ref_count_debug() >= 2);

        // We can have a priority count of at most 1, and only if the remaining child is the one
        // contributing to it.
        debug_assert!(
            self.high_priority_count_locked(token) == 0
                || (self.high_priority_count_locked(token) == 1
                    && sibling.high_priority_count_locked(sibling_token) > 0)
        );
        // Similarly if we have a priority count, and we have a parent, then our parent must have a
        // non-zero count.
        // SAFETY: The reference that `self` holds to its parent is not released while
        // `locked_parent` holds the lock of that parent: it is moved to `sibling` below.
        let parent_init = unsafe { self.parent_lock_init_locked(token) };
        ksync::lock!(let mut locked_parent = LockedPtr::init_or_empty(parent_init));
        debug_assert!(
            locked_parent.is_none() || self.high_priority_count_locked(token) == 0 || {
                let (parent, parent_token) = locked_parent.locked();
                parent.high_priority_count_locked(parent_token) != 0
            }
        );
        // If our child has a non-zero count, then it is propagating a +1 count to us, and we in
        // turn are propagating a +1 count to our parent. In the final arrangement after
        // `replace_child_locked` then the +1 count child was giving to us needs to go to parent,
        // but as we were already giving a +1 count to parent, everything is correct.
        // Although the final hierarchy has correct counts, there is still an assertion in our
        // destructor that our count is zero, so subtract of any count that we might have.

        if self.is_high_memory_priority_locked(token) {
            // SAFETY: Per `# Safety`, `token` is for the lock of `self` and no reference or
            // cursor into the page list of `self` is live.
            unsafe { self.clear_high_priority_count_locked(token) };
        }

        // Drop the child from our list, but don't recurse back into this function. Then
        // remove ourselves from the clone tree and dead transition ourselves.
        // SAFETY: Per `# Safety`, `token` is for the lock of `self`, and `sibling` is a child of
        // `self`, so it is in its child list.
        unsafe { self.drop_child_locked(token, sibling) };
        if locked_parent.is_some() {
            let (parent, parent_token) = locked_parent.as_mut().locked_mut();
            // SAFETY: `parent_token` is for the lock of `parent`, the parent of `self`, so `self`
            // is in its child list. `sibling` was a child of `self`, so it is not `parent`, and
            // it was just removed from the only child list that it was in. Its lock is held
            // (`# Safety`). It becomes a child of `parent` just below, and a child holds a
            // reference to its parent until it is removed from the child list of that parent, so
            // it is removed before `parent` is destroyed, and stays live until then.
            unsafe { parent.replace_child_locked(parent_token, self, sibling) };
        }
        // SAFETY: Per `# Safety`, `token` is for the lock of `self`. `locked_parent` holds the
        // lock of the parent of `self`, if there is one, and the reference to it is not dropped:
        // it is moved to `sibling` just below.
        let grandparent = unsafe { self.take_parent_locked(token) };
        // SAFETY: `sibling_token` is for the lock of `sibling`, whose previous parent is `self`.
        // Per `# Safety`, the lock of `self` is held, and `removed` holds a reference to `self`
        // as its parent, so the one that is dropped here is not the last.
        unsafe { sibling.set_parent_locked(grandparent, sibling_token) };
        // We just removed our parent, and so we have no parent and no sibling. Performing this
        // dead transition here ensures that we are not in an alive state, despite being detached
        // from the rest of the tree.
        // SAFETY: `token` is for the lock of `self` and no reference or cursor into the page list
        // of `self` is live. `self` is a hidden node, so it has no paged backlink, its parent was
        // just taken, and both of its children have been dropped. It had children until then, so
        // it has not started a dead transition and is alive.
        unsafe { self.dead_transition_root_locked(token) };

        // Things should be consistent after dropping one child and merging with the other.
        self.continuous_attribution_validation_assert(token);
        sibling.continuous_attribution_validation_assert(sibling_token);
    }

    /// Takes the whole high priority count of `self` off it, without propagating the change to
    /// its parent, for [`Self::remove_child_locked`], which calls this on a hidden node that it
    /// removes from the tree.
    ///
    /// # Safety
    ///
    /// * `_token` must be for the lock of `self`.
    /// * No reference or cursor into the page list of `self` may be live across the call.
    #[inline(always)]
    unsafe fn clear_high_priority_count_locked(
        &self,
        _token: &mut LockToken<'_, VmCowPagesLockClass>,
    ) {
        // SAFETY: Forwarded from `# Safety`; `_token` witnesses an exclusive hold on `self.lock()`.
        unsafe { self.clear_high_priority_count_locked_impl() };
    }

    /// Outlined body of [`Self::clear_high_priority_count_locked`].
    ///
    /// # Safety
    ///
    /// Same as [`Self::clear_high_priority_count_locked`], with the calling thread holding the
    /// lock of `self` exclusively with no conflicting borrow of its locked state live.
    // Kept out of line: this keeps the `PriorityChanger`, which has storage for a `DeferredOps`,
    // out of the stack frame of `remove_child_locked_impl`, which only needs one for a node that
    // has a high priority count.
    #[inline(never)]
    unsafe fn clear_high_priority_count_locked_impl(&self) {
        // SAFETY: Per `# Safety`, the caller holds the lock of `self` exclusively.
        let mut token = unsafe { LockToken::<VmCowPagesLockClass>::new() };
        let delta = -self.high_priority_count_locked(&token);
        stack_pin_init!(let pc = PriorityChanger::new(self, delta));
        // SAFETY: `pc` was made for `self`, `token` is for the lock of `self`, and per `# Safety`
        // no reference or cursor into the page list of `self` is live.
        unsafe { pc.as_mut().change_single_high_priority_count_locked(&mut token) };
    }

    /// When cleaning up a hidden vmo, merges the hidden vmo's content (e.g. page list, view of the
    /// parent) into the remaining child.
    /// This can fail (return false) indicating content may have been partially merged. If this
    /// happens the two vmos are in a valid state and can continue being used, but the parent must
    /// be retained and cannot be deleted.
    ///
    /// This acquires the `lock` of each cursor whose root is `self` or that is currently at
    /// `self`. As for [`LockedPtr::acquire_raw`], the calling thread must be in a blockable
    /// context.
    ///
    /// # Safety
    ///
    /// * `_token` must be for the lock of `self` and `_child_token` for the lock of `child`.
    /// * `self` must be a hidden node, and `child` must be its only child.
    /// * No reference or cursor into the page list of `self` or of `child` may be live across the
    ///   call.
    #[inline(always)]
    unsafe fn merge_content_with_child_locked(
        &self,
        _token: &mut LockToken<'_, VmCowPagesLockClass>,
        child: &VmCowPages,
        _child_token: &mut LockToken<'_, VmCowPagesLockClass>,
    ) -> bool {
        // SAFETY: Forwarded from `# Safety`; `_token` and `_child_token` witness exclusive holds
        // on the locks of `self` and `child`.
        unsafe { self.merge_content_with_child_locked_impl(child) }
    }

    /// Outlined body of [`Self::merge_content_with_child_locked`].
    ///
    /// # Safety
    ///
    /// Same as [`Self::merge_content_with_child_locked`], with the calling thread holding the
    /// locks of `self` and `child` exclusively with no conflicting borrow live.
    // Kept out of line: this keeps the large `BatchPQUpdateBacklink` buffer out of the stack frame
    // of `remove_child_locked`.
    #[inline(never)]
    unsafe fn merge_content_with_child_locked_impl(&self, child: &VmCowPages) -> bool {
        // SAFETY: Per `# Safety`, the caller holds the lock of `self` exclusively.
        let mut token = unsafe { LockToken::<VmCowPagesLockClass>::new() };
        let token = &mut token;
        // SAFETY: Per `# Safety`, the caller holds the lock of `child`, which is not `self`,
        // exclusively.
        let mut child_token = unsafe { LockToken::<VmCowPagesLockClass>::new() };
        let child_token = &mut child_token;

        debug_assert!(self.is_hidden());
        // There's no technical reason why this merging code cannot be run if there is a page
        // source, however a bi-directional clone will never have a page source and so in case
        // there are any consequences that have not been considered, ensure we are not in this case.
        debug_assert!(self.page_source_type() == PageSourceType::Anonymous);

        debug_assert!(self.children_list_len_locked(token) == 1);
        debug_assert!(self.pending_child_range_updates_locked(token) == 0);

        // SAFETY: Per `# Safety`, `token` is for the lock of `self`.
        debug_assert!(unsafe { self.first_child_locked(token) }.is_some_and(|c| ptr::eq(c, child)));
        // We don't check the hierarchy because it is inconsistent at this point.
        // It will be made consistent by the caller and checked then.

        let merge_start_offset = child.parent_offset_locked(child_token);
        let merge_end_offset =
            debug_checked_add(merge_start_offset, child.parent_limit_locked(child_token));
        let compression = pmm::get_page_compression();

        #[cfg(feature = "experimental_continuous_per_vmo_attribution_enabled")]
        let mut removed_from_src_page_list: u32 = 0;
        #[cfg(feature = "experimental_continuous_per_vmo_attribution_enabled")]
        let mut added_to_dst_page_list: u32 = 0;
        #[cfg(feature = "experimental_continuous_per_vmo_attribution_enabled")]
        let mut removed_from_dst_page_list: u32 = 0;

        let mut page_backlink_updater = BatchPQUpdateBacklink::new(child);
        let all_merged = {
            // SAFETY: Per `# Safety`, `token` is for the lock of `self`, and no reference or
            // cursor into the page list of `self` is live. The merge below is the only page list
            // access until it returns; the callback reaches `self`'s lock-guarded state only via
            // `set_not_pinned_locked`, which documents that it does not access the page list of
            // `self`.
            let page_list = unsafe { &mut *self.page_list_locked_ptr(token) };
            // The page list of `child` is that of another node, so the two do not alias.
            let child_page_list = child.page_list_locked_mut(child_token);
            page_list.merge_range_onto(
                #[inline(always)]
                |src, dst, off| {
                    // Never overwrite any actual content or zero marker in the destination.
                    if dst.is_page_or_ref() || dst.is_marker() {
                        return;
                    }

                    // Account for the edits we will make to the page list.
                    debug_assert!(
                        !src.is_parent_content() && !dst.is_page_or_ref() && !dst.is_marker()
                    );
                    #[cfg(feature = "experimental_continuous_per_vmo_attribution_enabled")]
                    {
                        let src_populated = src.is_page_or_ref();
                        let dst_populated = dst.is_parent_content();
                        if src_populated {
                            // Will empty the slot.
                            removed_from_src_page_list += 1;
                        }
                        if !dst_populated && src_populated {
                            added_to_dst_page_list += 1;
                        } else if dst_populated && !src_populated {
                            removed_from_dst_page_list += 1;
                        }
                    }

                    // If using parent content markers then any marker we are moving from src can
                    // become an empty slot in the destination. We already know that dst does not
                    // have any page, ref, or marker so clearing dst is guaranteed to not delete
                    // content.
                    if src.is_marker() && child.node_has_parent_content_markers() {
                        debug_assert!(dst.is_empty() || dst.is_parent_content());
                        debug_assert!(src.marker_share_count() == 0);
                        *dst = VmPageOrMarker::empty();
                        *src = VmPageOrMarker::empty();
                        return;
                    }

                    // Moving content that the child was referring to in the parent from the parent
                    // into the child.
                    debug_assert!(dst.is_empty() || dst.is_parent_content());
                    if src.is_reference() {
                        let compression = compression.expect("reference requires page compression");
                        // A regular reference we can move, a temporary reference we need to turn
                        // back into its page so we can move it. To determine if we have a
                        // temporary reference we can just attempt to move it, and if it was a
                        // temporary reference we will get a page returned.
                        // SAFETY: `src.reference()` is a reference in the page list of `self`, so
                        // it is a valid reference of the global compressor, and if it is the
                        // temporary reference it is in use and owned by `self`, whose lock is held.
                        if let Some(page) =
                            unsafe { maybe_decompress_reference(compression, src.reference()) }
                        {
                            core::hint::cold_path();
                            // For simplicity, since this is a very uncommon edge case, just update
                            // the page in place in this page list, then move it as a regular page.
                            // Mint a local token inside this cold branch so the closure does not
                            // capture a ZST `&LockToken` pointer across `merge_range_onto`.
                            // SAFETY: Per `# Safety` of `merge_content_with_child_locked`, the lock
                            // of `self` is held exclusively. The token is only used for the call
                            // just below, which does not access the page list of `self`, so it
                            // does not conflict with the borrow of that page list by this merge.
                            let self_token = unsafe { LockToken::<VmCowPagesLockClass>::new() };
                            let reference = src.swap_reference_for_page(page);
                            assert!(compression.is_temp_reference(reference));
                            // SAFETY: `self_token` is for the lock of `self`. `page` was just
                            // swapped into `src` (in `self`'s page list) and by the
                            // `# Safety-usable invariant` of `maybe_decompress_reference` is a
                            // valid `OBJECT` page in no page queue. Passing `off` (`child`'s
                            // offset) is safe because both `self` and `child` locks remain held
                            // until `page` is moved into `child` at `off` and
                            // `page_backlink_updater.flush()` updates its backlink to (child, off).
                            unsafe { self.set_not_pinned_locked(&self_token, page, off) };
                        }
                    }
                    // Not an else-if to intentionally perform this if the previous block turned a
                    // reference into a page.
                    if src.is_page() {
                        // Look up the page once. `page()` is an out-of-line call in some
                        // configurations, so calling it again for the share count assertion adds a
                        // per-page call to this hot loop.
                        let page = src.page();
                        // SAFETY: `page` is in the page list of `self`, so it is a valid page in
                        // the `OBJECT` state, and the lock of `self` is held.
                        debug_assert!(child.is_hidden() || unsafe { page.get_share_count() } == 0);
                        // SAFETY: `page` is in the page list of `self`, so it is a valid page in
                        // the `OBJECT` state that is in the page queues, and the lock of `self` is
                        // held until after the `flush` below. It is moved to `dst` just below,
                        // which is the slot at `off` in the page list of `child`, which
                        // `page_backlink_updater` was made for. The lock of `child` is held for
                        // the whole of this function (`# Safety`), and so from any `flush` until
                        // the page is in its page list.
                        unsafe { page_backlink_updater.push(page, off) };
                    } else {
                        // SAFETY: `src` is a slot of the page list of `self`, whose lock is held,
                        // and a reference in it is a valid reference of the global compressor.
                        debug_assert!(
                            child.is_hidden() || unsafe { share_count(src, compression) } == 0
                        );
                    }
                    *dst = src.swap(VmPageOrMarker::empty());
                },
                child_page_list,
                merge_start_offset,
                merge_end_offset,
            )
        };

        page_backlink_updater.flush();

        #[cfg(feature = "experimental_continuous_per_vmo_attribution_enabled")]
        {
            if removed_from_src_page_list > 0 {
                self.continuous_attribution_tracker_locked_mut(token)
                    .decrement(removed_from_src_page_list);
            }
            if added_to_dst_page_list > 0 {
                child
                    .continuous_attribution_tracker_locked_mut(child_token)
                    .increment(added_to_dst_page_list);
            }
            if removed_from_dst_page_list > 0 {
                child
                    .continuous_attribution_tracker_locked_mut(child_token)
                    .decrement(removed_from_dst_page_list);
            }
        }

        // During parent collapse/merge, any remaining once-pinned pages from the parent are
        // migrated to the child, so the child must inherit the `ever_pinned` flag. Propagate even
        // if the merge failed partway, as `merge_range_onto` does not roll back and some pages may
        // already have moved.
        if self.ever_pinned_locked(token) {
            child.set_ever_pinned_locked(child_token, true);
        }

        // If `merge_range_onto` failed then there is still relevant content in our page list and
        // we cannot proceed with the rest of the merge. Both page lists are in a consistent state,
        // so we can just inform our caller that the hidden node should be retained for the time
        // being.
        if !all_merged {
            return false;
        }

        if cfg!(debug_assertions)
            && cfg!(feature = "experimental_continuous_per_vmo_attribution_enabled")
        {
            // Ensure the `clear` below won't change the populated slots count.
            let status = self.page_list_locked(token).for_every_page(|p, _| {
                // The `clear` won't leak content.
                debug_assert!(!p.is_page_or_ref());
                // This is a hidden VMO. There are no parent content markers.
                debug_assert!(!p.is_parent_content());
                Status::NEXT
            });
            debug_assert!(status.is_ok());
        }

        // All pages, references, and markers should have been merged into the child or already
        // removed; clear any remaining empty page list nodes.
        debug_assert!(self.page_list_locked(token).has_no_page_ref_or_marker());
        self.page_list_locked_mut(token).clear();

        // Merge any cursors into the remaining child only after the merge is guaranteed to
        // succeed, and before updating the parent offset of the child (which the merge reads to
        // adjust the cumulative parent offset of each cursor).
        // SAFETY: Per `# Safety`, `token` is for the lock of `self` and `child_token` for the lock
        // of `child`, which is a child of `self`, and so is not `self`. A child whose lock is held
        // has not started its dead transition, so it is alive.
        unsafe { TreeWalkCursorNode::merge_all_to_child(self, token, child, child_token) };

        // Adjust the child's offset and limit so it will still see the correct range after it
        // replaces this node. The limit must be adjusted before the offset.
        let child_limit = clamped_limit(
            child.parent_offset_locked(child_token),
            child.parent_limit_locked(child_token),
            self.parent_limit_locked(token),
        );
        child.set_parent_limit_locked(child_token, child_limit);
        let child_offset = debug_checked_add(
            self.parent_offset_locked(token),
            child.parent_offset_locked(child_token),
        );
        child.set_parent_offset_locked(child_token, child_offset);

        // The child's last visible offset into this node's parent must be no larger than this
        // node's last visible offset, unless the child can't see anything in this node's parent -
        // in which case its limit will be 0.
        debug_assert!(
            child.parent_limit_locked(child_token) == 0
                || debug_checked_add(
                    self.parent_offset_locked(token),
                    self.parent_limit_locked(token),
                ) >= debug_checked_add(
                    child.parent_offset_locked(child_token),
                    child.parent_limit_locked(child_token),
                )
        );

        // We don't check the hierarchy because it is inconsistent at this point.
        // It will be made consistent by the caller and checked then.

        // Merge succeeded.
        true
    }
}

/// Returns the share count of the content of `p`, which must hold a page, a reference or a marker.
///
/// # Safety
///
/// `p` must be a slot of the page list of a `VmCowPages` whose lock is held. A reference that it
/// holds must be a valid compressed reference that belongs to the `VmCompression` given in
/// `compression` (with `None` this panics).
#[inline]
unsafe fn share_count(p: &VmPageOrMarker, compression: Option<&VmCompression>) -> u32 {
    debug_assert!(p.is_page_or_ref() || p.is_marker());

    if p.is_page() {
        // SAFETY: Per `# Safety`, `p.page()` is in the page list of a `VmCowPages` whose lock is
        // held, so it is a valid page in the `OBJECT` state.
        unsafe { p.page().get_share_count() }
    } else if p.is_reference() {
        let compression = compression.expect("reference requires page compression");
        // SAFETY: Per `# Safety`, `p.reference()` is a valid compressed reference of
        // `compression` in the page list of a `VmCowPages` whose lock is held.
        unsafe { compression.get_metadata(p.reference()) }
    } else if p.is_marker() {
        p.marker_share_count()
    } else {
        0
    }
}
