// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

// This file was split out of the parent module without changing the code in it. The glob
// import keeps the single namespace that the code had in one file, so that the move did not
// depend on writing a new import list for each file. It can be narrowed to explicit imports.
use super::*;

/// Helper for walking up a VmCowPages hierarchy where the start node is locked, and the immediate
/// parent may or may not be locked.
///
/// Pinned, as it holds a [`LockedPtr`]; construct it in place with [`ksync::lock!`] (see
/// [`LockedPtr`]).
#[pin_data]
struct LockedParentWalker<'w, 'a> {
    /// Tracks whether a call to `current` should return the `pre_locked_parent`, or the normal
    /// `current` tracker.
    current_is_pre_locked_parent: bool,
    pre_locked_parent: Option<(&'w VmCowPages, &'w LockToken<'w, VmCowPagesLockClass>)>,
    #[pin]
    current: LockedPtr<'a>,
}

impl<'w, 'a> LockedParentWalker<'w, 'a> {
    /// Construct the parent walker with the immediate parent and a token for its lock, if the
    /// caller has locked it. This can be `None` if the immediate parent is either not locked, or
    /// does not exist.
    #[inline]
    fn new(
        maybe_locked_parent: Option<(&'w VmCowPages, &'w LockToken<'w, VmCowPagesLockClass>)>,
    ) -> impl PinInit<Self> {
        pin_init!(Self {
            current_is_pre_locked_parent: false,
            pre_locked_parent: maybe_locked_parent,
            current <- LockedPtr::empty(),
        })
    }

    /// Returns a locked reference to the current node in the walk, which is `cow` (whose lock is
    /// proven held by `cow_token`) until the walker first walks up.
    #[inline]
    fn current<'s>(
        &'s self,
        cow: &'s VmCowPages,
        cow_token: &'s LockToken<'_, VmCowPagesLockClass>,
    ) -> (&'s VmCowPages, &'s LockToken<'s, VmCowPagesLockClass>) {
        // `walk_up` only sets `current_is_pre_locked_parent` after matching `pre_locked_parent`.
        if let Some(pre_locked_parent) = self.pre_locked_parent
            && self.current_is_pre_locked_parent
        {
            return pre_locked_parent;
        }
        self.current.locked_or(cow, cow_token)
    }

    /// Resets the walker to its initial state, allowing for a new walk.
    #[inline]
    fn reset(self: Pin<&mut Self>) {
        let this = self.project();
        this.current.release();
        *this.current_is_pre_locked_parent = false;
    }

    /// Walk up the hierarchy, changing the current node to the current nodes parent. It is an
    /// error to call this if current has no parent.
    // Kept out of line: this runs once per ancestor.
    #[inline(never)]
    fn walk_up(
        self: Pin<&mut Self>,
        cow: &VmCowPages,
        cow_token: &LockToken<'_, VmCowPagesLockClass>,
    ) {
        let (cur, cur_token) = self.as_ref().get_ref().current(cow, cow_token);
        let next = cur.parent_locked(cur_token);
        debug_assert!(next.is_some());
        // If the next node in the chain matches the pre locked parent, then use that, otherwise
        // move current up and acquire the lock.
        if let Some(next) = next
            && self.pre_locked_parent.is_some_and(|(pre_locked, _)| ptr::eq(next, pre_locked))
        {
            // Double check that the pre_locked_parent is actually the immediate parent.
            debug_assert!(cow.parent_locked(cow_token).is_some_and(|p| ptr::eq(p, next)));
            *self.project().current_is_pre_locked_parent = true;
        } else {
            // Acquire the parent's lock while `cur`'s is still held, then move it into `current`
            // (releasing `current`'s previous lock, if any).
            // SAFETY: The walk never releases a reference to a parent, and gives its users no
            // safe way to do so (see `LockedPtr::step_to_parent`).
            let next_init = unsafe { cur.parent_lock_init_locked(cur_token) };
            ksync::lock!(let next_locked = next_init.expect("walk_up requires a parent"));
            let this = self.project();
            *this.current_is_pre_locked_parent = false;
            this.current.move_from(next_locked);
        }
    }
}

/// Selects the entry type handed to the callbacks of
/// `VmCowPages::for_every_owned_hierarchy_page_in_range`, and the matching page list traversal.
trait OwnedHierarchyWalk {
    /// The entry type handed to the callback for each slot.
    type Entry<'s>: Deref<Target = VmPageOrMarker>;

    /// Walks `[start_offset, end_offset)` of `cow`'s page list, calling `per_page_fn` for every
    /// populated slot and `per_gap_fn` for every gap.
    ///
    /// # Safety
    ///
    /// `token` must be for the lock of `cow`: a `LockToken` only proves that some `VmCowPages`
    /// lock is held.
    ///
    /// If `Self` mutates slots in `cow`'s page list (`MutEntry` or `RefEntry`):
    ///
    /// * `per_page_fn` and `per_gap_fn` must not access `cow.page_list` (other than through
    ///   the `Self::Entry` passed to `per_page_fn`).
    /// * No reference or cursor into `cow`'s page list may be live across the call (obtained before
    ///   it and used during or after it). The traversal reads the page list and gives
    ///   `per_page_fn` a mutable reference to each non-empty slot, which the shared `token` does
    ///   not make exclusive. `MutEntry` also erases the nodes it leaves empty, so a raw slot
    ///   pointer into the list obtained before the call can dangle after it.
    unsafe fn traverse<PageFunc, GapFunc>(
        cow: &VmCowPages,
        token: &LockToken<'_, VmCowPagesLockClass>,
        start_offset: u64,
        end_offset: u64,
        per_page_fn: PageFunc,
        per_gap_fn: GapFunc,
    ) -> Result<(), Status>
    where
        PageFunc: for<'s> FnMut(Self::Entry<'s>, u64) -> Status,
        GapFunc: FnMut(u64, u64) -> Status;
}

/// `P = const VmPageOrMarker*`: entries are constant and may not be modified in any way.
struct ConstEntry;

impl OwnedHierarchyWalk for ConstEntry {
    type Entry<'s> = &'s VmPageOrMarker;

    /// Traverses `cow`'s page list by shared reference.
    ///
    /// # Safety
    ///
    /// No additional preconditions beyond `OwnedHierarchyWalk::traverse`.
    #[inline]
    unsafe fn traverse<PageFunc, GapFunc>(
        cow: &VmCowPages,
        token: &LockToken<'_, VmCowPagesLockClass>,
        start_offset: u64,
        end_offset: u64,
        per_page_fn: PageFunc,
        per_gap_fn: GapFunc,
    ) -> Result<(), Status>
    where
        PageFunc: for<'s> FnMut(Self::Entry<'s>, u64) -> Status,
        GapFunc: FnMut(u64, u64) -> Status,
    {
        cow.page_list_locked(token).for_every_page_and_gap_in_range(
            start_offset,
            end_offset,
            per_page_fn,
            per_gap_fn,
        )
    }
}

/// Entries are `&mut VmPageOrMarker`: the callback may modify them or replace them with an empty
/// entry.
struct MutEntry;

impl OwnedHierarchyWalk for MutEntry {
    type Entry<'s> = &'s mut VmPageOrMarker;

    /// Traverses `cow`'s page list via `remove_pages_and_iterate_gaps_ptr`.
    ///
    /// # Safety
    ///
    /// * `token` must be for the lock of `cow`.
    /// * Neither `per_page_fn` nor `per_gap_fn` may access `cow.page_list` other than
    ///   through the `&mut VmPageOrMarker` passed to `per_page_fn`.
    /// * No reference or cursor into `cow`'s page list may be live across the call (obtained before
    ///   it and used during or after it).
    #[inline]
    unsafe fn traverse<PageFunc, GapFunc>(
        cow: &VmCowPages,
        token: &LockToken<'_, VmCowPagesLockClass>,
        start_offset: u64,
        end_offset: u64,
        mut per_page_fn: PageFunc,
        per_gap_fn: GapFunc,
    ) -> Result<(), Status>
    where
        PageFunc: for<'s> FnMut(Self::Entry<'s>, u64) -> Status,
        GapFunc: FnMut(u64, u64) -> Status,
    {
        let per_page = core::convert::identity(
            #[inline(always)]
            |mut slot: NonNull<VmPageOrMarker>, off| {
                // SAFETY: Per the safety-usable invariant of `remove_pages_and_iterate_gaps_ptr`,
                // `slot` is aligned and points to a live, initialized slot of `cow`'s page list,
                // and the traversal holds no reference to it while this closure runs. Per
                // `# Safety` nothing else accesses the page list, so the reference is the only
                // access to the slot for as long as `per_page_fn` can use it, which is this call.
                per_page_fn(unsafe { slot.as_mut() }, off)
            },
        );
        // SAFETY: Contract of `page_list_locked_ptr_unchecked`: per `# Safety` `token` is for
        // `cow`'s lock, and it is borrowed for this whole call, which is as long as `list` is used.
        // Nothing else accesses the page list during the traversal: per `# Safety` the callbacks
        // only reach it through the `&mut VmPageOrMarker` handed to `per_page_fn`, and no reference
        // or cursor into it from before the call is in use. The traversal's own cursor is the only
        // one derived from `list`, and the only nodes removed are those it erases.
        let list = unsafe { cow.page_list_locked_ptr_unchecked(token) };
        // SAFETY: Contract of `remove_pages_and_iterate_gaps_ptr`: `list` points to the page list
        // inside `cow`, whose lock is held, so it is valid and no other thread accesses
        // it. `list` comes from the `KCell`'s `UnsafeCell`, not from a `&VmPageList` or
        // `&mut VmPageList`, and no reference into the list is live across the call (`# Safety`).
        // The callbacks reach the list only through the slot handed to `per_page` (`# Safety`),
        // so they insert or erase no node and make no other access to the node being traversed.
        // `per_page` does not use `slot` after the call it was passed to: the reference it makes
        // cannot outlive `per_page_fn`.
        unsafe {
            VmPageList::remove_pages_and_iterate_gaps_ptr(
                list,
                start_offset,
                end_offset,
                per_page,
                per_gap_fn,
            )
        }
    }
}

/// Entries are `VmPageOrMarkerRef`: the callback may perform limited in-place mutations (such as
/// swapping a compressed reference for a page) without removing entries from the page list.
struct RefEntry;

impl OwnedHierarchyWalk for RefEntry {
    type Entry<'s> = VmPageOrMarkerRef<'s>;

    /// Traverses `cow`'s page list via `for_every_page_and_gap_in_range_raw`.
    ///
    /// # Safety
    ///
    /// * `token` must be for the lock of `cow`.
    /// * Neither `per_page_fn` nor `per_gap_fn` may access `cow.page_list` other than
    ///   through the `VmPageOrMarkerRef` passed to `per_page_fn`.
    /// * No reference or cursor into `cow`'s page list may be live across the call (obtained before
    ///   it and used during or after it).
    #[inline(always)]
    unsafe fn traverse<PageFunc, GapFunc>(
        cow: &VmCowPages,
        token: &LockToken<'_, VmCowPagesLockClass>,
        start_offset: u64,
        end_offset: u64,
        mut per_page_fn: PageFunc,
        per_gap_fn: GapFunc,
    ) -> Result<(), Status>
    where
        PageFunc: for<'s> FnMut(Self::Entry<'s>, u64) -> Status,
        GapFunc: FnMut(u64, u64) -> Status,
    {
        let per_page = core::convert::identity(
            #[inline(always)]
            |mut slot: NonNull<VmPageOrMarker>, off| {
                // SAFETY: Per the safety-usable invariant of `for_every_page_and_gap_in_range_raw`,
                // `slot` is aligned and points to a live, initialized slot of `cow`'s page list,
                // and the traversal holds no reference to it while this closure runs. Per
                // `# Safety` nothing else accesses the page list, so the reference is the only
                // access to the slot for as long as `per_page_fn` can use it, which is this call.
                per_page_fn(VmPageOrMarkerRef::new(unsafe { slot.as_mut() }), off)
            },
        );
        // SAFETY: Contract of `page_list_locked_ptr_unchecked`: per `# Safety` `token` is for
        // `cow`'s lock, and it is borrowed for this whole call, which is as long as `list` is used.
        // Nothing else accesses the page list during the traversal: per `# Safety` the callbacks
        // only reach it through the `VmPageOrMarkerRef` handed to `per_page_fn`, and no reference
        // or cursor into it from before the call is in use.
        let list = unsafe { cow.page_list_locked_ptr_unchecked(token) };
        // SAFETY: Contract of `for_every_page_and_gap_in_range_raw`: `list` points to the page
        // list inside `cow`, whose lock is held, so it is valid and no other thread
        // accesses it. `list` comes from the `KCell`'s `UnsafeCell`, not from a `&VmPageList` or
        // `&mut VmPageList`, and no reference into the list is live across the call (`# Safety`).
        // The callbacks reach the list only through the slot handed to `per_page` (`# Safety`),
        // so they insert or erase no node and make no other access to the node being traversed.
        // The reference `per_page` makes to the slot cannot outlive `per_page_fn`.
        unsafe {
            VmPageList::for_every_page_and_gap_in_range_raw(
                list,
                start_offset,
                end_offset,
                per_page,
                per_gap_fn,
            )
        }
    }
}

/// Result of `VmCowPages::find_page_content_locked`; see that method for the meaning of the
/// fields.
///
/// Pinned, as it holds a [`LockedPtr`]; construct it in place with [`ksync::lock!`] (see
/// [`LockedPtr`]) from the initializer returned by `find_page_content_locked` or
/// `find_initial_page_content_locked`, which acquire the owner's lock.
#[pin_data]
pub(super) struct PageLookup<'a> {
    // Safety invariant: `cursor` may point into the page list of the node whose lock `owner` holds,
    // or, when `owner` is empty, of the node the lookup was started from, whose lock the caller
    // holds for `'a`. It is only valid while that lock is held, so `cursor` must not be used after
    // `owner` has released its lock or moved on to another node, and must not be moved out of the
    // `PageLookup` to outlive `owner`. For as long as `cursor`, or a pointer returned by its
    // `current_ptr()`, is used, the conditions of `VmPageListCursor::new` must hold for that page
    // list: no node may be inserted into or removed from it, and nothing may write to a node while
    // `current()`, `for_every_contiguous()`, or `VmPageList::for_every_page_in_cursor_range()`
    // holds a reference into it.
    pub(super) cursor: VmPageListCursor<'a>,
    #[pin]
    pub(super) owner: LockedPtr<'a>,
    pub(super) owner_offset: u64,
    pub(super) visible_end: u64,
}

impl<'a> PageLookup<'a> {
    /// Creates a lookup with no content and an empty `owner`, i.e. one that refers to
    /// `[owner_offset, visible_end)` of the `VmCowPages` it was looked up in.
    #[inline]
    pub(super) fn empty(owner_offset: u64, visible_end: u64) -> impl PinInit<Self> {
        pin_init!(Self {
            cursor: VmPageListCursor::default(),
            owner <- LockedPtr::empty(),
            owner_offset,
            visible_end,
        })
    }

    /// Returns the current `VmPageOrMarker` pointed at by the lookup cursor, tied to the borrow of
    /// `self` so that `owner`'s lock remains held for the lifetime of the returned reference.
    #[inline]
    pub(super) fn current(&self) -> Option<&VmPageOrMarker> {
        self.cursor.current()
    }

    /// Returns a reference to the `LockedPtr` holding the owning ancestor's lock (or an empty
    /// `LockedPtr` when `self` is the owner).
    #[inline]
    pub(super) fn owner(&self) -> &LockedPtr<'a> {
        &self.owner
    }
}

/// Implements a cursor that allows for retrieving successive pages over a range in a VMO. The
/// range that is iterated is determined at construction from
/// [`get_lookup_cursor_locked`](VmObjectPaged::get_lookup_cursor_locked)
/// and cannot be modified, although it can be effectively shrunk by ceasing queries early.
///
/// The cursor is designed under the assumption that the caller is tracking, implicitly or
/// explicitly, how many queries have been done, and the methods do not return errors if more slots
/// are queried than was originally requested in the range. They will, however, assert and panic.
///
/// There are three controls provided by this object.
///
///   Zero forks: By default new zero pages will be considered zero forks and added to the zero page
///   scanner list, this can be disabled with `disable_zero_fork`.
///
///   Access time: By default pages that are returned will be considered accessed. This can be
///   changed with [`disable_mark_accessed`](Self::disable_mark_accessed).
///
///   Allocation lists: By default pages will be acquired from the pmm as needed. An allocation list
///   can be given using `give_alloc_list`.
///
/// The VMO lock *must* be held contiguously from the call to `get_lookup_cursor_locked` over the
/// entire usage of this object. Callers can assume that for any [`VmPagePtr`] that is returned
/// that the lock of the owner of that page is held up until the next operation performed on the
/// cursor.
#[pin_data(PinnedDrop)]
#[repr(C)]
pub struct LookupCursor<'a> {
    /// Target always exists. This is provided in the constructor and will always be non-null.
    target: &'a VmCowPages,

    /// The current offset in `target`. This will always be <= `end_offset` and is only allowed to
    /// increase. The validity of this range is checked prior to construction by
    /// `get_lookup_cursor_locked`.
    ///
    /// # Safety
    ///
    /// Page aligned: the range that `new` is given is, and the cursor only moves by whole pages.
    offset: u64,

    /// The offset in `target` at which the cursor ceases being valid. The `end_offset` itself will
    /// never be used as a valid offset. VMOs are designed such that the end of a VMO+1 will not
    /// overflow.
    end_offset: u64,

    /// Captures information about the cursor owner. The different fields can be interpreted as
    /// follows.
    ///
    /// `owner_info.cursor`:
    /// Cursor in the page list of the current `owner_info.owner` or `target`, depending on who
    /// owns the page. Is only valid if `is_valid` is true. This is used to efficiently pull
    /// contiguous pages in the owner and the `current_ptr()` value of it is cached in
    /// `owner_cursor`.
    ///
    /// `owner_info.owner`:
    /// Represents the current owner of `owner_cursor`/`owner_info.cursor`. Can hold a lock while
    /// `owner_info.cursor` is invalid to indicate a lack of content, although in this case the
    /// owner can also be assumed to be the root. If `owner_info.owner` is empty while `is_valid`
    /// is true, `target` is the owner of the cursor.
    ///
    /// `owner_info.owner_offset`:
    /// The `offset` normalized to the current owner. This is equal to `offset` when
    /// `target_is_owner()`.
    ///
    /// `owner_info.visible_end`:
    /// Tracks the offset in `target` at which the current `owner_info.cursor` becomes invalid.
    /// This range essentially means that no VMO between `target` and `owner_info.owner` had any
    /// content, and so the cursor in owner is free to walk contiguous pages up to this point. This
    /// does not mean that there is no content in the parent of the owner, and so even if
    /// `owner_info.visible_end` is not reached, if an empty slot is found the parent must then be
    /// checked. See `increment_cursor` for more details.
    #[pin]
    pub(super) owner_info: PageLookup<'a>,

    /// This is a cache of `owner_info.cursor.current_ptr()`.
    // Safety invariant: `owner_cursor` is `Some` only while `is_valid` is true, and then points to
    // the slot at `owner_info.owner_offset` in the page list of the owner (`owner_info.owner`, or
    // `target` if that is empty), which stays live and is only modified through this cursor until
    // the cursor is invalidated: the owner's lock is held (by `owner_info.owner`, or for `target`
    // as proven by `token`), and nothing else modifies the page lists of `target` or of the owner
    // while the cursor is in use. The exception is a cursor that, per the contract of `new`, may
    // only be dropped because something else has modified them: its pointer may dangle, and is
    // never dereferenced. The pointer is derived from the slot's node without creating a reference
    // to the node, and no reference into the slot outlives the method that creates it.
    pub(super) owner_cursor: Option<NonNull<VmPageOrMarker>>,

    /// Value of `target.page_source_type() == PageSourceType::UserPager` cached on creation as
    /// there is spare padding space to store it here, and needed to retrieve this value to
    /// initialize `zero_fork` anyway.
    target_directly_backed_by_user_pager: bool,

    /// Tracks whether zero forks should be tracked and placed in the corresponding page queue.
    /// This is initialized to true if it's legal to place pages in the zero fork queue, which
    /// requires that `target` not be pager backed.
    zero_fork: bool,

    /// Whether existing pages should be have their access time updated when they are returned.
    mark_accessed: bool,

    /// Whether the cursor is valid. The `owner_info` can only be used if `is_valid` is true,
    /// otherwise it needs to be computed with `establish_cursor()`.
    is_valid: bool,

    /// Optional allocation list that will be used for any page allocations.
    // Safety invariant: when `Some`, points to a live list that only this cursor accesses, that is
    // never moved again until it is dropped, and whose pages are `ALLOC`-state pages owned by
    // whoever gave the list (the contract of `give_alloc_list`).
    alloc_list: Option<NonNull<VmPageDoublyLinkedList>>,

    /// Proof that the lock of `target` is held, which it is for `'a`: the token the cursor was
    /// created with is exclusively borrowed for `'a`.
    token: LockToken<'a, VmCowPagesLockClass>,
    phantom: PhantomData<&'a mut LockToken<'a, VmCowPagesLockClass>>,
}

#[pin_init::pinned_drop]
impl PinnedDrop for LookupCursor<'_> {
    #[inline]
    fn drop(self: Pin<&mut Self>) {
        // This impl exists only for the debug assertion below: any list given to `give_alloc_list`
        // must have been cleared with `clear_alloc_list` before the cursor is dropped. Dropping
        // the fields releases any owner lock held by `owner_info`; dropping a cursor never
        // dereferences `owner_cursor`.
        debug_assert!(self.alloc_list.is_none());
    }
}

/// Convenience struct holding the return result of the `require_*` methods.
#[derive(Debug, Copy, Clone)]
pub struct RequireResult {
    pub page: VmPagePtr,
    pub writable: bool,
}

impl<'a> LookupCursor<'a> {
    /// Creates a cursor over `range` of `target`. `range` must be page aligned, must not be empty
    /// and must be within `target`. Before it constructs a cursor,
    /// `VmCowPages::get_lookup_cursor_locked` checks that `range` is within `target`, and
    /// `debug_assert!`s that it is page aligned and not empty.
    ///
    /// A method of the cursor may acquire the lock of each ancestor of `target` in turn (see
    /// `establish_cursor_slow`), so callers must satisfy the locking rules of
    /// [`LockedPtr::acquire_raw`] (blockable context, no spinlocks or active
    /// `ChainLockTransaction`, no ancestor locks held, and under lockdep every held `VmCowPages`
    /// lock must have a lock order below that of each ancestor).
    ///
    /// # Safety
    ///
    /// * The lock of `target` must be held for `'a`.
    /// * While the cursor is used, that is from its first use until its last use other than being
    ///   dropped, nothing other than the cursor may change the page lists, parent links, parent
    ///   limits or sizes of `target` or of the owner the cursor has locked. Once something else has
    ///   changed one of them, the cursor may only be dropped.
    /// * `target` must be `LifeCycle::Alive` and must not be a hidden node.
    /// * `range` must be page aligned.
    #[inline]
    pub(super) unsafe fn new(target: &'a VmCowPages, range: VmCowRange) -> impl PinInit<Self> {
        debug_assert!(target.lock_is_held());
        let target_directly_backed_by_user_pager =
            target.page_source_type() == PageSourceType::UserPager;
        let zero_fork = !target_directly_backed_by_user_pager && target.can_decommit_zero_pages();
        pin_init!(Self {
            target,
            offset: range.offset,
            end_offset: range.end(),
            owner_info <- PageLookup::empty(0, 0),
            owner_cursor: None,
            target_directly_backed_by_user_pager,
            zero_fork,
            mark_accessed: true,
            is_valid: false,
            alloc_list: None,
            // SAFETY: Per `# Safety` the lock of `target` is held for `'a`.
            token: unsafe { LockToken::new() },
            phantom: PhantomData,
        })
    }

    /// Attempts to lookup the next offset in the VMO and return an allocated and owned page in
    /// this VMO. As such this will never return a reference to the zero page. `will_write`
    /// indicates if this page needs to be writable or not, which for an owned and allocated page
    /// just involves a potential dirty request / transition.
    ///
    /// If a page is returned in `Ok`, the internal cursor is incremented by one page and future
    /// operations act on the next offset. If an error occurs, the internal cursor is not
    /// incremented.
    ///
    /// `page_request` is populated when returning `Status::SHOULD_WAIT`. For optimal page request
    /// generation `max_request_pages` controls how many pages you intend to lookup, and must not
    /// exceed the remaining window of the cursor.
    ///
    /// `currently_faulting` is the page fault that the lookup is for, if any. If the lookup forks
    /// the zero page, the mapping that is faulting can skip the unmap of that page (see
    /// `RangeChange::UnmapZeroPage`).
    ///
    /// Unless newly allocated, the returned page has its access time updated unless disabled via
    /// [`disable_mark_accessed`](Self::disable_mark_accessed).
    ///
    /// `max_request_pages` must be non-zero and at most the number of pages left in the range of
    /// the cursor, and `page_request` must not hold an active request.
    ///
    /// # Safety
    ///
    /// * `deferred` must have been made for the VMO this cursor was made for.
    /// * No reference into the page list of the target of the cursor may be live across the call.
    /// * If this is called from a callback of a raw traversal of the page list of the target
    ///   (`VmPageList::remove_pages_ptr` or `VmPageList::remove_pages_and_iterate_gaps_ptr`), the
    ///   slot of the target at the cursor's current offset must hold either a page that is not
    ///   loaned, or a parent content marker with the target having no page source. Those are the
    ///   cases of the `# Safety-usable invariant`, in which this call changes nothing that such a
    ///   traversal forbids its callbacks (see [`VmCowPages::begin_add_page_locked`]).
    ///
    /// # Safety-usable invariant
    ///
    /// If the target of the cursor has no page source and its slot at the cursor's current offset
    /// holds a parent content marker, then this call, whether it succeeds or fails, inserts no
    /// node into the page list of the target, removes none from it, and creates no
    /// `&mut VmPageList` or `&mut VmPageListNode` into it. On `Ok` the content of that slot has
    /// been replaced in place with the returned page.
    ///
    /// If the slot of the target at the cursor's current offset holds a page that is not loaned,
    /// then this call begins no add-page transaction and replaces no page: it inserts no node
    /// into the page list of the target, removes none from it, and creates no `&mut VmPageList`
    /// or `&mut VmPageListNode` into it.
    pub(in crate::vm) unsafe fn require_owned_page(
        mut self: Pin<&mut Self>,
        will_write: bool,
        max_request_pages: u64,
        mut deferred: Pin<&mut DeferredOps<'_>>,
        page_request: Pin<&MultiPageRequest>,
        currently_faulting: Option<&CurrentlyFaulting<'_>>,
    ) -> Result<RequireResult, Status> {
        // Make sure the cursor is valid.
        self.as_mut().establish_cursor();

        // Convert any references to pages.
        if self.cursor_is_reference() {
            // Decompress in place.
            // SAFETY: The reference is only used by the call below, which does not otherwise
            // access `page_request`.
            let anonymous = unsafe { page_request.get_anonymous() };
            // SAFETY: `cursor_is_reference` returned true.
            unsafe { self.as_mut().cursor_reference_to_page(anonymous) }?;
        }

        // If page exists in the target, i.e. the owner is the target, then we handle this case
        // separately as it's the only scenario where we might be dirtying an existing committed
        // page.
        if self.target_is_owner() && self.cursor_is_page() {
            // If we're writing to a root VMO backed by a user pager, we might need to mark pages
            // Dirty so that they can be written back later. This is the only path that can result
            // in a write to such a page; if the page was not present, we would have already blocked
            // on a read request the first time, and ended up here when unblocked, at which point
            // the page would be present.
            if will_write && self.target_directly_backed_by_user_pager {
                // SAFETY: `cursor_is_page` returned true.
                let mut page = unsafe { self.cursor_page() };
                // If this page was loaned, it should be replaced with a non-loaned page, so that we
                // can make progress with marking pages dirty. `prepare_for_write_locked` terminates
                // its page walk when it encounters a loaned page; loaned pages are reclaimed by
                // evicting them and we cannot evict dirty pages.
                // SAFETY: `page` is in the page list of `target`, whose lock is held.
                if unsafe { page.is_loaned() } {
                    debug_assert!({
                        // SAFETY: `page` is in the page list of `target`, whose lock is held.
                        unsafe { VmCowPages::is_page_clean(page) }
                    });
                    let this = self.as_mut().project();
                    let target: &VmCowPages = this.target;
                    // SAFETY: The reference is only used by the call below, which does not
                    // otherwise access `page_request`.
                    let anonymous = unsafe { page_request.get_anonymous() };
                    // SAFETY: `page` is the page at `offset` in `target`, whose lock `this.token`
                    // proves is held, `offset` is page aligned by the safety invariant of the
                    // cursor's `offset`, no reference into `target`'s page list is live
                    // (`owner_cursor` is a raw pointer and `replace_page_locked` updates the slot
                    // at `offset` in place without otherwise modifying the page list), and per
                    // `# Safety` `deferred` was made for `target`.
                    let res_page = unsafe {
                        target.replace_page_locked(
                            this.token,
                            page,
                            *this.offset,
                            ReplaceTarget::NonLoaned(anonymous),
                            deferred.as_mut(),
                        )
                    }?;
                    // Cursor should remain valid and have been replaced with the page.
                    debug_assert!(self.cursor_is_page());
                    debug_assert!({
                        // SAFETY: `cursor_is_page` was asserted above.
                        unsafe { self.cursor_page() == res_page }
                    });
                    debug_assert!({
                        // SAFETY: `res_page` is in the page list of `target`, whose lock is held.
                        unsafe { !res_page.is_loaned() }
                    });
                    page = res_page;
                }
                // If the page is not already dirty, then generate a dirty request. The dirty
                // request code can handle the page already being dirty, this is just a short
                // circuit optimization.
                // SAFETY: `page` is in the page list of `target`, whose lock is held.
                if !unsafe { VmCowPages::is_page_dirty(page) }
                    && let Err(status) =
                        self.dirty_request(max_request_pages, page_request.get_lazy_dirty_request())
                {
                    if status == Status::SHOULD_WAIT {
                        page_request.made_dirty_request();
                    }
                    return Err(status);
                }
            }
            // Return the page.
            // SAFETY: `cursor_is_page` returned true above, and neither replacing the page nor a
            // dirty request takes the page out of the slot.
            return Ok(unsafe { self.cursor_as_result() });
        }

        // Should there be page, but it not be owned by the target, then we are performing copy on
        // write into the target. As the target cannot have a page source do not need to worry about
        // writes or dirtying.
        if self.cursor_is_page() {
            debug_assert!(!self.target_is_owner());
            // SAFETY: `cursor_is_page` returned true.
            let page = unsafe { self.cursor_page() };
            // Although we are not returning the page, the act of forking counts as an access, and
            // this is an access regardless of whether the final returned page should be considered
            // accessed, so ignore the `mark_accessed` check here.
            // SAFETY: `page` is in the page list of the owner, whose lock this cursor holds.
            unsafe { pmm_page_queues().mark_accessed(page) };
            if !self.owner_info.owner.locked_or(self.target, &self.token).0.is_hidden() {
                // Directly copying the page from the owner into the target.
                // SAFETY: The reference is only used by the call below, which does not otherwise
                // access `page_request`.
                let anonymous = unsafe { page_request.get_anonymous() };
                // SAFETY: The cursor is valid, `page` is the page in its current slot, and per
                // `# Safety` `deferred` was made for `target`. The page list conditions of
                // `begin_add_page_locked` hold for `target` and the cursor's offset: per
                // `# Safety` no reference into the page list of `target` is live, and if this is
                // called from a callback of a raw traversal of that page list, the slot of
                // `target` at that offset holds a parent content marker and `target` has no page
                // source (in the other permitted case `target` owns a page there, which returned
                // above), so `target` is not directly backed by a user pager and the slot exists
                // and is not empty.
                return unsafe {
                    self.target_allocate_copy_page_as_result(
                        page,
                        DirtyState::Untracked,
                        deferred,
                        anonymous,
                        currently_faulting,
                    )
                };
            }
            let this = self.as_mut().project();
            let target: &VmCowPages = this.target;
            let owner_info = this.owner_info.project();
            let owner_offset = *owner_info.owner_offset;
            let (page_owner, owner_token) = owner_info.owner.locked_mut();
            // SAFETY: `this.alloc_list` is the `alloc_list` field of this cursor.
            let alloc_list = unsafe { Self::alloc_list_pin(this.alloc_list) };
            // SAFETY: The reference is only used by the call below, which does not otherwise
            // access `page_request`.
            let anonymous = unsafe { page_request.get_anonymous() };
            // SAFETY: `page` is the page in the slot at `owner_offset` of `page_owner`, whose lock
            // `owner_token` proves is held. `page_owner` is not `target`, which is not the owner
            // here: that case returned above. After a successful return the cursor is invalidated
            // below, so that no reference or cursor into the page list of `page_owner` is used
            // again. The allocation list satisfies the contract of `give_alloc_list`, and per
            // `# Safety` `deferred` was made for `target`. `page_owner` is a hidden node: the
            // branch for an owner that is not hidden returned above.
            // `this.token` is the token of this cursor, which is for the lock of `target` (see
            // `new`). The page list conditions of `begin_add_page_locked` hold for `target` and
            // the cursor's offset, as for the call of `target_allocate_copy_page_as_result` above.
            let res_page = unsafe {
                target.clone_cow_page_locked(
                    this.token,
                    *this.offset,
                    alloc_list,
                    page_owner,
                    owner_token,
                    page,
                    owner_offset,
                    deferred,
                    anonymous,
                )
            }?;
            // Cloning the cow page may have impacted our cursor due to a page being moved so
            // invalidate the cursor to perform a fresh lookup on the next page requested.
            self.increment_offset_and_invalidate_cursor(::page::SIZE as u64);
            // This page as just allocated so no need to worry about update access times, can just
            // return.
            return Ok(RequireResult { page: res_page, writable: true });
        }

        // Zero content is the most complicated cases where, even if reading, dirty requests might
        // need to be performed and the resulting committed pages may / may not be dirty.
        if self.cursor_is_content_zero() {
            // If the page source is a PagerProxy, and is configured to trap dirty
            // transitions, we first need to generate a DIRTY request *before* the zero page
            // can be forked and marked dirty. If dirty transitions are not trapped, we will
            // fall through to allocate the page and then mark it dirty below.
            //
            // Note that the check for `should_trap_dirty_transitions()` is an optimization here.
            // `prepare_for_write_locked()` would do the right thing depending on
            // `should_trap_dirty_transitions()`, however we choose to avoid the extra work only to
            // have it be a no-op if dirty transitions should not be trapped.
            let target_page_dirty = self.target_zero_content_supply_dirty(will_write);
            if target_page_dirty
                && self.target.page_source().is_some_and(|ps| ps.should_trap_dirty_transitions())
            {
                let status =
                    self.dirty_request(max_request_pages, page_request.get_lazy_dirty_request());
                // Since we know we have a page source that traps, and page sources will never
                // succeed synchronously, our dirty request must have 'failed'.
                let Err(status) = status else {
                    core::hint::cold_path();
                    panic!("dirty request of a trapping page source succeeded synchronously");
                };
                if status == Status::SHOULD_WAIT {
                    page_request.made_dirty_request();
                }
                return Err(status);
            }

            // If there is a marker in a hidden node not owned by the target, fork the marker so its
            // share count is decremented (or it is removed) now that `target` will own a page
            // shadowing it.
            if let Some(marker) = self.owner_cursor
                && self.cursor_is_marker()
                && !self.target_is_owner()
                && self.owner_info.owner.locked_or(self.target, &self.token).0.is_hidden()
            {
                let zero_fork = self.zero_fork;
                let this = self.as_mut().project();
                let target: &VmCowPages = this.target;
                let owner_info = this.owner_info.project();
                let owner_offset = *owner_info.owner_offset;
                let (marker_owner, owner_token) = owner_info.owner.locked_mut();
                // SAFETY: `this.alloc_list` is the `alloc_list` field of this cursor.
                let alloc_list = unsafe { Self::alloc_list_pin(this.alloc_list) };

                // SAFETY: The reference is only used by the call below, which does not otherwise
                // access `page_request`.
                let anonymous = unsafe { page_request.get_anonymous() };
                // SAFETY: `marker` is `owner_cursor`, which per the safety invariant on that field
                // is the slot at `owner_offset` of `marker_owner`, whose lock `owner_token` proves
                // is held, and it holds a marker as `cursor_is_marker` returned true; no reference
                // to the slot is live. `marker_owner` is not `target`, which is not the owner
                // (checked above). After a successful return the cursor is invalidated below, so
                // that no reference or cursor into the page list of `marker_owner` is used again.
                // The allocation list satisfies the contract of `give_alloc_list`, and per
                // `# Safety` `deferred` was made for `target`. The page list conditions of
                // `begin_add_page_locked` hold for `target` and the cursor's offset, as for the
                // first call of `target_allocate_copy_page_as_result` above. The cursor's offset
                // is page aligned by its safety invariant.
                let res_page = unsafe {
                    target.fork_marker_locked(
                        this.token,
                        *this.offset,
                        alloc_list,
                        marker_owner,
                        owner_token,
                        marker,
                        owner_offset,
                        zero_fork,
                        deferred,
                        anonymous,
                        currently_faulting,
                    )
                }?;

                self.increment_offset_and_invalidate_cursor(::page::SIZE as u64);
                // This page as just allocated so no need to worry about update access times, can
                // just return.
                return Ok(RequireResult { page: res_page, writable: true });
            }

            // Allocate the page and mark it dirty or clean as previously determined.
            // SAFETY: The reference is only used by the call below, which does not otherwise
            // access `page_request`.
            let anonymous = unsafe { page_request.get_anonymous() };
            // SAFETY: The cursor is valid, the source is the zero page, and per `# Safety`
            // `deferred` was made for `target`. The page list conditions of
            // `begin_add_page_locked` hold for `target` and the cursor's offset, as for the first
            // call of `target_allocate_copy_page_as_result` above.
            return unsafe {
                self.target_allocate_copy_page_as_result(
                    vm_get_zero_page(),
                    if target_page_dirty { DirtyState::Dirty } else { DirtyState::Clean },
                    deferred,
                    anonymous,
                    currently_faulting,
                )
            };
        }
        debug_assert!(self.cursor_is_empty());

        // Generate a read request to populate the content in the owner. Even if this is a write, we
        // still populate content first, then perform any dirty transitions / requests.
        Err(self.read_request(max_request_pages, page_request.get_read_request()))
    }

    /// Attempts to lookup the next offset in the VMO and return a page that will only be read
    /// from. This can return zero pages or pages from a parent VMO.
    /// A `DeferredOps` is required to be passed in, even though a read does not ever directly
    /// generate any deferred actions, to enforce the requirement that all operations on a pager
    /// backed VMO are serialized with the `paged_vmo_lock`. Having to present a `DeferredOps` here
    /// is a simple way to ensure this lock is held.
    ///
    /// Cursor advancement, `page_request`, and access-time behavior match
    /// [`require_owned_page`](Self::require_owned_page).
    ///
    /// `max_request_pages` must be non-zero and at most the number of pages left in the range of
    /// the cursor, and `page_request` must not hold an active request.
    ///
    /// # Safety-usable invariant
    ///
    /// On `Ok`, the returned page is either the zero page (`vm_get_zero_page()`) or the page held
    /// by a slot of the page list of its owner, which is the target of the cursor or one of the
    /// target's ancestors. In the second case the lock of the owner is held when this returns and
    /// stays held at least until the next operation performed on the cursor, or until the cursor
    /// is dropped. As a page in the page list of a node whose lock is held, the page is a valid
    /// `VmPage` in the `OBJECT` state that is in the page queues, and its back pointer is the
    /// owner.
    pub fn require_read_page(
        mut self: Pin<&mut Self>,
        max_request_pages: u64,
        _deferred: Pin<&mut DeferredOps<'_>>,
        page_request: Pin<&MultiPageRequest>,
    ) -> Result<RequireResult, Status> {
        // Make sure the cursor is valid.
        self.as_mut().establish_cursor();

        // If there's a page or reference, return it.
        if self.cursor_is_page() || self.cursor_is_reference() {
            if self.cursor_is_reference() {
                // SAFETY: The reference is only used by the call below, which does not
                // otherwise access `page_request`.
                let anonymous = unsafe { page_request.get_anonymous() };
                // SAFETY: `cursor_is_reference` returned true.
                unsafe { self.as_mut().cursor_reference_to_page(anonymous) }?;
                debug_assert!(self.cursor_is_page());
            }
            // SAFETY: Either `cursor_is_page` returned true, or the reference in the slot was just
            // replaced with a page.
            return Ok(unsafe { self.cursor_as_result() });
        }

        // Check for zero page options.
        if self.cursor_is_content_zero() {
            self.increment_cursor();
            return Ok(RequireResult { page: vm_get_zero_page(), writable: false });
        }

        // No available content, need to fetch it from the page source. `read_request` performs all
        // the requisite asserts to ensure we are not doing this mistakenly.
        Err(self.read_request(max_request_pages, page_request.get_read_request()))
    }

    /// Attempts to lookup the next offset in the VMO and return a page that is readable or
    /// writable based on the `will_write` flag.
    ///
    /// Cursor advancement, `page_request`, `currently_faulting`, and access-time behavior match
    /// [`require_owned_page`](Self::require_owned_page).
    ///
    /// `max_request_pages` must be non-zero and at most the number of pages left in the range of
    /// the cursor, and `page_request` must not hold an active request.
    ///
    /// # Safety
    ///
    /// The same as for [`require_owned_page`](Self::require_owned_page): `deferred` must have been
    /// made for the VMO this cursor was made for, no reference into the page list of the target
    /// may be live across the call, and the restriction on calling it from a callback of a raw
    /// traversal of that page list applies.
    ///
    /// # Safety-usable invariant
    ///
    /// On `Ok(result)`, `result.page` is either the permanent shared zero page (only when
    /// `!will_write`) or a valid PMM-managed RAM page mapped in the kernel physmap that stays
    /// committed (owned by the cursor's target if `will_write`) until the next operation on, or
    /// drop of, this cursor, which holds its owner's lock until then.
    #[inline]
    pub(in crate::vm) unsafe fn require_page(
        self: Pin<&mut Self>,
        will_write: bool,
        max_request_pages: u64,
        deferred: Pin<&mut DeferredOps<'_>>,
        page_request: Pin<&MultiPageRequest>,
        currently_faulting: Option<&CurrentlyFaulting<'_>>,
    ) -> Result<RequireResult, Status> {
        // Being writable implies owning the page, so forward to the correct operation.
        if will_write {
            // SAFETY: The caller upholds the contract of `require_owned_page`, which is the same
            // as this function's.
            return unsafe {
                self.require_owned_page(
                    true,
                    max_request_pages,
                    deferred,
                    page_request,
                    currently_faulting,
                )
            };
        }
        self.require_read_page(max_request_pages, deferred, page_request)
    }

    /// The `if_exist_pages` method is intended to be cheaper than the `require_*` methods and to
    /// allow for performing actions if pages already exist, without performing allocations. As a
    /// result this may fail to return pages in scenarios that `require_*` methods would, and in
    /// general is allowed to always fail for any reason.
    /// This method cannot generate page requests and will not perform allocations or otherwise
    /// mutate the VMO contents and will not update the access time of the pages.
    ///
    /// Walks up to `paddrs.len()` pages from the current offset, filling in `paddrs` as long as
    /// there are actual pages and, if `will_write` is true, that they can be written to. The
    /// return value is the slice of contiguous pages found and filled into `paddrs`, and the
    /// cursor is incremented by that many pages.
    ///
    /// `paddrs.len()` must be at most the number of pages left in the range of the cursor.
    pub fn if_exist_pages<'p>(
        mut self: Pin<&mut Self>,
        will_write: bool,
        paddrs: &'p mut [MaybeUninit<PAddr>],
    ) -> &'p mut [PAddr] {
        if paddrs.is_empty() {
            return &mut [];
        }
        let mut max_pages = paddrs.len() as u64;
        // Ensure that the requested range is valid.
        debug_assert!(self.offset + (::page::SIZE as u64) * max_pages <= self.end_offset);

        self.as_mut().establish_cursor();

        // We only return actual pages that are ready to use right now without any dirty transitions
        // or copy-on-write or needing to mark them accessed.
        if !self.cursor_is_usable_page(will_write) || self.mark_accessed {
            return &mut [];
        }

        // Trim max pages to the visible length of the current owner. This only has an effect when
        // `target` is not the owner as otherwise the `visible_end` is the same as `end_offset` and
        // we already validated that we are within that range.
        if !self.target_is_owner() {
            max_pages = cmp::min(
                max_pages,
                (self.owner_info.visible_end - self.offset) / (::page::SIZE as u64),
            );
        }
        debug_assert!(max_pages > 0);

        // The entries of `paddrs` that may be filled. Taking this sub-slice cannot panic:
        // `max_pages` starts as `paddrs.len()` and is only ever reduced, so it is at most
        // `paddrs.len()` and converts back to `usize` without loss.
        let mut out = paddrs[..max_pages as usize].iter_mut();

        // Take up to the max_pages as long as they exist contiguously.
        let mut pages: u64 = 0;
        let _ = self.as_mut().project().owner_info.project().cursor.for_every_contiguous(|page| {
            // An entry is left whenever this is called, unless `max_pages` is 0: the iteration
            // stops in the call that fills the last entry.
            if page.is_page()
                && let Some(entry) = out.next()
            {
                entry.write(page.page_as_paddr());
                pages += 1;
                return if out.len() == 0 { Status::STOP } else { Status::NEXT };
            }
            Status::STOP
        });
        // Update the cursor to reflect the number of pages we found and are returning.
        // We could check if cursor is still valid, but it's more efficient to just invalidate it
        // and let any potential next page request recalculate it.
        self.increment_offset_and_invalidate_cursor(pages * (::page::SIZE as u64));
        // SAFETY: The loop above initialized the first `pages` entries of `paddrs`: `pages` counts
        // the entries it took from `out`, which yields the entries of a sub-slice of `paddrs` in
        // order from the first, each once, and it wrote every entry it took. `PAddr` has the same
        // layout as `MaybeUninit<PAddr>`, `paddrs` is a valid slice so its pointer is non-null and
        // aligned even when `pages == 0`, and the result exclusively borrows `paddrs` for `'p`.
        unsafe {
            core::slice::from_raw_parts_mut(paddrs.as_mut_ptr().cast::<PAddr>(), pages as usize)
        }
    }

    /// Checks the current slot for a page and returns it. This does not return zero pages and, due
    /// to the lack of taking a page request, will not perform copy-on-write allocations or dirty
    /// transitions. In these cases it will return `None` even though there is content.
    /// The internal cursor is always incremented regardless of the return value.
    ///
    /// The range of the cursor must have a page left.
    ///
    /// # Safety-usable invariant
    ///
    /// A page returned in `Some` is the page held by a slot of the page list of its owner, which
    /// is the target of the cursor or one of the target's ancestors, and is never the zero page.
    /// The lock of the owner is held when this returns and stays held at least until the next
    /// operation performed on the cursor, or until the cursor is dropped. As a page in the page
    /// list of a node whose lock is held, the page is a valid PMM-managed RAM `VmPage` mapped in
    /// the kernel physmap in the `OBJECT` state that stays committed, is in the page queues, and
    /// has the owner as its back pointer.
    pub fn maybe_page(mut self: Pin<&mut Self>, will_write: bool) -> Option<VmPagePtr> {
        self.as_mut().establish_cursor();

        // If the page is immediately usable, i.e. no dirty transitions etc needed, then we can
        // provide it. Otherwise just increment the cursor and return `None`.
        let page = if self.cursor_is_usable_page(will_write) {
            // SAFETY: `cursor_is_usable_page` returned true, which implies `cursor_is_page`.
            Some(unsafe { self.cursor_page() })
        } else {
            None
        };

        if let Some(page) = page
            && self.mark_accessed
        {
            // SAFETY: `page` is in the page list of the owner, whose lock this cursor holds.
            unsafe { pmm_page_queues().mark_accessed(page) };
        }

        self.increment_cursor();

        page
    }

    /// Has similar properties of `maybe_page`, except it returns how many times in a row
    /// `maybe_page` would have returned `None`. Regardless of the return value of this method, it
    /// is not guaranteed that the next call to `maybe_page` will not be `None`. The cursor is
    /// incremented by the number of pages returned.
    ///
    /// The range of the cursor must have a page left.
    pub fn skip_missing_pages(mut self: Pin<&mut Self>) -> u64 {
        self.as_mut().establish_cursor();

        // Check if the cursor is truly empty
        if !self.cursor_is_empty() || self.cursor_is_in_interval_zero() {
            return 0;
        }

        let mut possibly_empty = self.owner_info.visible_end - self.offset;
        // Limit possibly_empty by the first page visible in the owner which, since our cursor is
        // empty, would also be the root vmo.
        if possibly_empty > (::page::SIZE as u64) {
            let owner_offset = self.owner_info.owner_offset;
            let (owner, owner_token) = self.owner_info.owner.locked_or(self.target, &self.token);
            let _ = owner.page_list_locked(owner_token).for_every_page_in_range(
                owner_offset,
                owner_offset + possibly_empty,
                |p, offset| {
                    // Content should have been empty initially, so should not find anything at the
                    // start offset.
                    debug_assert!(offset > owner_offset);
                    // If this is an interval sentinel, it can only be a start or slot, since we
                    // know we started in a true gap outside of an interval.
                    debug_assert!(
                        !p.is_interval() || p.is_interval_slot() || p.is_interval_start()
                    );
                    let new_size = offset - owner_offset;
                    // Due to the limited range of the operation, the only way this callback ever
                    // fires is if the range is actually getting trimmed.
                    debug_assert!(new_size < possibly_empty);
                    possibly_empty = new_size;
                    Status::STOP
                },
            );
        }
        // The cursor was empty, so we should have ended up with at least one page.
        debug_assert!(possibly_empty >= (::page::SIZE as u64));
        debug_assert!(::page::is_page_rounded(possibly_empty as usize));
        debug_assert!(possibly_empty + self.offset <= self.end_offset);
        self.increment_offset_and_invalidate_cursor(possibly_empty);
        possibly_empty / (::page::SIZE as u64)
    }

    /// Provides a list of pages that can be used to service any allocations. This is useful if you
    /// know you will be looking up multiple absent pages and want to avoid repeatedly hitting the
    /// pmm for single pages.
    /// If a list is provided then `clear_alloc_list` must be called prior to the cursor being
    /// destroyed.
    ///
    /// # Safety
    ///
    /// Until `clear_alloc_list` is called, `alloc_list` must point to a live list that nothing
    /// other than this cursor accesses, and every page in it must be a valid `VmPage` in the
    /// `ALLOC` state that the caller conceptually owns. The list must never be moved again until it
    /// is dropped, before or after `clear_alloc_list` is called.
    #[inline]
    pub unsafe fn give_alloc_list(
        self: Pin<&mut Self>,
        alloc_list: NonNull<VmPageDoublyLinkedList>,
    ) {
        *self.project().alloc_list = Some(alloc_list);
    }

    /// Clears any remaining allocation list. This does not free any remaining pages, and it is the
    /// caller's responsibility to check the list and free any pages.
    #[inline]
    pub fn clear_alloc_list(self: Pin<&mut Self>) {
        let this = self.project();
        debug_assert!(this.alloc_list.is_some());
        *this.alloc_list = None;
    }

    /// Disables placing newly allocated zero pages in the zero fork list.
    #[inline]
    pub fn disable_zero_fork(self: Pin<&mut Self>) {
        *self.project().zero_fork = false;
    }

    /// Indicates that any existing pages that are returned should not be considered accessed and
    /// have their accessed times updated.
    #[inline]
    pub fn disable_mark_accessed(self: Pin<&mut Self>) {
        *self.project().mark_accessed = false;
    }

    /// Exposed for lock assertions.
    #[inline]
    pub fn lock_is_held(&self) -> bool {
        self.target.lock_is_held()
    }

    /// Returns the token of the cursor for the lock of its target, for operating on the target
    /// while the cursor is live.
    ///
    /// # Safety
    ///
    /// The caller must ensure nothing done with the returned token changes the page lists, parent
    /// links, parent limits, or sizes of the VMO hierarchy of the cursor, or acquires ancestor
    /// locks in that hierarchy while the cursor is live.
    #[inline]
    pub(in crate::vm) unsafe fn token_mut(
        self: Pin<&mut Self>,
    ) -> &mut LockToken<'a, VmCowPagesLockClass> {
        self.project().token
    }

    // Note: Some of these methods are marked `#[inline(always)]` as doing so has a dramatic
    // performance improvement, and is worth the increase in code size.

    /// Increments the cursor to the next offset. Doing so may invalidate the cursor and requiring
    /// recalculating.
    #[inline(always)]
    fn increment_cursor(mut self: Pin<&mut Self>) {
        let this = self.as_mut().project();
        *this.offset += ::page::SIZE as u64;
        if *this.offset == this.owner_info.visible_end {
            // Have reached either the end of the valid iteration range, or the end of the visible
            // portion of the owner. In the latter case we invalidate the cursor as we need to walk
            // up the hierarchy again to find the next owner that applies to this slot.
            // In the case where we have reached the end of the range, i.e. `offset` is also equal
            // to `end_offset`, there is nothing we need to do, but to ensure that an error is
            // generated if the user incorrectly attempts to get another page we also invalidate the
            // owner.
            self.invalidate_cursor();
        } else {
            // Increment the owner offset and step the page list cursor to the next slot.
            let owner_info = this.owner_info.project();
            *owner_info.owner_offset += ::page::SIZE as u64;
            owner_info.cursor.step();
            *this.owner_cursor = owner_info.cursor.current_ptr();

            // When iterating, it's possible that we need to find a new owner even before we hit the
            // `visible_end`. This happens since even if we have no content at our cursor, we might
            // have a parent with content, and the `visible_end` is tracking the range visible in us
            // from the target and does not imply we have all the content.
            // Consider a simple hierarchy where the root has a page in slot 1, [.P.], then its
            // child has a page in slot 0 [P...] and then its child, the target, has no pages [...]
            // A cursor on this range will initially find the owner as this middle object, and a
            // visible length of 3 pages. However, when we step the cursor we clearly need to then
            // walk up to our parent to get the page. In this case we would ideally walk up to the
            // parent, if there is one, and check for content, or if no parent keep returning empty
            // slots. Unfortunately once the cursor returns `None` we cannot know where the next
            // content might be. To make things simpler we just invalidate owner if we hit this case
            // and re-walk from the bottom again.
            // Whether or not a parent might have content is a combination of
            //  1. There must be a parent and the offset within the parent limit
            //  2. Either the slot is empty, meaning we see the parent, and the node does not use
            //     parent content markers. Or there is a parent content marker.
            let can_see_parent = |owner_cursor: &VmPageOrMarker| -> bool {
                let (owner, owner_token) =
                    self.owner_info.owner.locked_or(self.target, &self.token);
                if !owner.has_parent_locked(owner_token) {
                    return false;
                }
                if self.owner_info.owner_offset >= owner.parent_limit_locked(owner_token) {
                    return false;
                }
                if owner.node_has_parent_content_markers() {
                    return owner_cursor.is_parent_content();
                }
                owner_cursor.is_empty()
            };
            if self.owner_cursor().is_none_or(can_see_parent) {
                self.invalidate_cursor();
            }
        }
    }

    /// Increments the current offset by the given delta, but invalidates the cursor itself
    /// requiring it to be recalculated next time `establish_cursor` is called.
    fn increment_offset_and_invalidate_cursor(mut self: Pin<&mut Self>, delta: u64) {
        *self.as_mut().project().offset += delta;
        self.invalidate_cursor();
    }

    /// Returns whether the cursor is currently valid or needs to be re-calculated.
    #[inline]
    pub(super) fn is_cursor_valid(&self) -> bool {
        self.is_valid
    }

    /// Calculates the current cursor, finding the correct owner, owner offset etc. There is always
    /// an owner and this process can never fail.
    #[inline]
    pub(super) fn establish_cursor(self: Pin<&mut Self>) {
        // Check if the cursor needs recalculating.
        if !self.is_cursor_valid() {
            self.establish_cursor_slow();
        }
    }

    /// Recalculates the cursor by looking up the owner of the current offset. `establish_cursor`
    /// calls this only when the cursor is not valid. It is out of line so that the check in
    /// `establish_cursor` can be inlined into every caller.
    #[inline(never)]
    fn establish_cursor_slow(self: Pin<&mut Self>) {
        let mut this = self.project();
        let target: &'a VmCowPages = this.target;
        // Release any lock held from any previous cursor. As per the comment on
        // `invalidate_cursor`, the lock is dropped here to ensure that up until the next page is
        // required, the caller can assume the lock of the owning VMO is held.
        this.owner_info.as_mut().project().owner.release();

        // Ensure still in the valid range.
        debug_assert!(*this.offset < *this.end_offset);

        // SAFETY: `this.token` proves the lock of `target` is held, and it stays held for `'a` (see
        // the `token` field), which outlives this cursor and so `owner_info`. For the second
        // clause: this cursor never calls `current()` or
        // `VmPageList::for_every_page_in_cursor_range()` on `owner_info.cursor`, and calls its
        // `for_every_contiguous()` only in `if_exist_pages`, with a closure that does not write to
        // the page list. While `owner_info.cursor` is positioned at a node, every path of this
        // cursor that inserts a node into or removes one from the page list it points into
        // invalidates this cursor before `owner_info.cursor` or `owner_cursor` is used again, and
        // this function then replaces both. That includes a `begin_add_page_locked` that fails:
        // `target_allocate_copy_page_as_result` invalidates this cursor before returning the error.
        // Per the contract of `new` nothing else changes that page list while the cursor is used.
        // The owner lock was released above, so the search starts from `target`.
        unsafe {
            target.find_page_content_into_locked(
                this.token,
                this.owner_info.as_mut(),
                *this.offset,
                *this.end_offset - *this.offset,
            );
        }
        *this.owner_cursor = this.owner_info.cursor.current_ptr();
        *this.is_valid = true;
    }

    /// Returns true if `target` is the owner.
    #[inline]
    pub(super) fn target_is_owner(&self) -> bool {
        self.owner_info.owner.is_none()
    }

    /// Invalidates the owner, so that the next page will have to perform the lookup again, walking
    /// up the hierarchy if needed.
    #[inline]
    fn invalidate_cursor(self: Pin<&mut Self>) {
        let this = self.project();
        // Mark the cursor as invalid, but do not drop the owner lock. This ensures that the up
        // until the next page lookup is performed the lock for the owner of the page most recently
        // returned remains held.
        *this.is_valid = false;
        // The slot may only be reached through `owner_cursor` while the cursor is valid.
        *this.owner_cursor = None;
    }

    /// Returns the slot that `owner_cursor` points to, if any.
    #[inline]
    fn owner_cursor(&self) -> Option<&VmPageOrMarker> {
        // SAFETY: Per the safety invariant on `owner_cursor` it points to a live slot of the
        // owner's page list, whose lock is held: this cursor is being used, so it is not one that
        // may only be dropped. No `&mut` to the slot is live: those are only created by methods
        // that borrow the cursor exclusively.
        self.owner_cursor.map(|slot| unsafe { slot.as_ref() })
    }

    /// Returns the page in the slot that `owner_cursor` points to.
    ///
    /// # Safety
    ///
    /// `self.cursor_is_page()` must be true.
    #[inline]
    unsafe fn cursor_page(&self) -> VmPagePtr {
        // SAFETY: Per `# Safety` `cursor_is_page()` is true, so `owner_cursor` is `Some`.
        unsafe { self.owner_cursor().unwrap_unchecked() }.page()
    }

    /// Returns the list given to `give_alloc_list`, if any, for use by a page allocation.
    ///
    /// # Safety
    ///
    /// `alloc_list` must be the `alloc_list` field of a `LookupCursor`.
    #[inline]
    unsafe fn alloc_list_pin(
        alloc_list: &mut Option<NonNull<VmPageDoublyLinkedList>>,
    ) -> Option<Pin<&mut VmPageDoublyLinkedList>> {
        // SAFETY: Two operations, `as_mut()` and `Pin::new_unchecked`. Per `# Safety` and the
        // safety invariant on that field (the contract of `give_alloc_list`) the list is live and
        // only accessed by the cursor, which `alloc_list` is exclusively borrowed from, so the
        // reference is valid and unique. The list is only ever popped from through the returned
        // reference, and per the same invariant it is never moved again until it is dropped, so
        // pinning it is sound; it stays owned, and is eventually dropped in place, by whoever gave
        // it.
        alloc_list.as_mut().map(|list| unsafe { Pin::new_unchecked(list.as_mut()) })
    }

    /// Helpers for querying the state of the cursor.
    #[inline]
    pub(super) fn cursor_is_page(&self) -> bool {
        self.owner_cursor().is_some_and(|slot| slot.is_page())
    }
    #[inline]
    pub(super) fn cursor_is_marker(&self) -> bool {
        self.owner_cursor().is_some_and(|slot| slot.is_marker())
    }
    #[inline]
    fn cursor_is_empty(&self) -> bool {
        self.owner_cursor().is_none_or(|slot| slot.is_empty())
    }
    #[inline]
    fn cursor_is_parent_content(&self) -> bool {
        self.owner_cursor().is_some_and(|slot| slot.is_parent_content())
    }
    #[inline]
    pub(super) fn cursor_is_reference(&self) -> bool {
        self.owner_cursor().is_some_and(|slot| slot.is_reference())
    }
    /// Checks if the cursor is exactly at a sentinel, and not generally inside an interval.
    #[inline]
    fn cursor_is_interval_zero(&self) -> bool {
        self.owner_cursor().is_some_and(|slot| slot.is_interval_zero())
    }

    /// Checks if the cursor, as determined by the current offset and not the literal
    /// `owner_info.cursor`, is in a zero interval.
    #[inline]
    fn cursor_is_in_interval_zero(&self) -> bool {
        self.cursor_is_interval_zero() || {
            let (owner, owner_token) = self.owner_info.owner.locked_or(self.target, &self.token);
            owner
                .page_list_locked(owner_token)
                .is_offset_in_zero_interval(self.owner_info.owner_offset)
        }
    }

    /// The cursor can be considered to have content of zero if either it points at a zero marker,
    /// or the cursor itself is empty and content is initially zero. Content is initially zero if
    /// either there isn't a page source, or the offset is in a zero interval.
    /// If a page source is not a user pager then we could consider it to be zero, except we
    /// would not necessarily be able to fork that zero page to create an owned/writable page. In
    /// practice this case only exists for contiguous VMOs, and the way they are used makes
    /// optimizing to return the zero page in the case of reads not beneficial.
    fn cursor_is_content_zero(&self) -> bool {
        // Markers are always zero.
        if self.cursor_is_marker() {
            return true;
        }

        if self.owner_info.owner.locked_or(self.target, &self.token).0.page_source().is_some() {
            // With a page source emptiness implies needing to request content, however we can have
            // zero intervals which do start as zero content.
            return self.cursor_is_in_interval_zero();
        }
        // Without a page source emptiness is filled with zeros and intervals are only permitted if
        // there is a page source.
        // We consider parent content to be empty since a parent content marker can be spurious, and
        // the only time the cursor would actually point to the parent content marker is if there is
        // no content to be found in the parent.
        self.cursor_is_empty() || self.cursor_is_parent_content()
    }

    /// A usable page is either just any page, if not writing, or if writing, a page that is owned
    /// by the target and doesn't need any dirty transitions. i.e., a page that is ready to use
    /// right now.
    #[inline]
    fn cursor_is_usable_page(&self, writing: bool) -> bool {
        self.cursor_is_page()
            && (!writing || (self.target_is_owner() && !self.target_dirty_tracked()))
    }

    /// Determines whether the zero content at the current cursor should be supplied as dirty or
    /// not. This is only allowed to be called if `cursor_is_content_zero` is true.
    fn target_zero_content_supply_dirty(&self, writing: bool) -> bool {
        if !self.target_dirty_tracked() {
            return false;
        }
        if writing {
            return true;
        }
        // Markers start clean
        if self.cursor_is_marker() {
            return false;
        }
        // The only way this offset can have been zero content and reach here, is if we are in an
        // interval. If this slot were empty then, since we are dirty tracked and hence must have a
        // page source, we would not consider this zero.
        debug_assert!(self.cursor_is_in_interval_zero());
        // Zero intervals are considered implicitly dirty and allocating them, even for reading,
        // causes them to be supplied as new dirty pages.
        true
    }

    /// Returns whether the target is tracking the dirtying of content with dirty pages and dirty
    /// transitions.
    #[inline]
    fn target_dirty_tracked(&self) -> bool {
        self.target_directly_backed_by_user_pager
    }

    /// Turns the supplied page into a result. Does not increment the cursor. `in_target` specifies
    /// whether the page is known to be in `target` or in some parent object.
    ///
    /// # Safety
    ///
    /// If `in_target` is true, `page` must be a page in the `OBJECT` state that is in the page list
    /// of `target`.
    #[inline]
    unsafe fn page_as_result_no_increment(
        &self,
        page: VmPagePtr,
        in_target: bool,
    ) -> RequireResult {
        // The page is writable if it's present in the target (non owned pages are never writable)
        // and it does not need a dirty transition. A page doesn't need a dirty transition if the
        // target isn't a user pager, or if the page is just already dirty.
        RequireResult {
            page,
            writable: in_target
                && (!self.target_directly_backed_by_user_pager || {
                    // SAFETY: `in_target` is true, so per `# Safety` `page` is an `OBJECT`-state
                    // page of `target`, whose lock `token` proves is held.
                    unsafe { VmCowPages::is_page_dirty(page) }
                }),
        }
    }

    /// Turns the current cursor, which must be a page, into a result and handles any access time
    /// updating. Increments the cursor.
    ///
    /// # Safety
    ///
    /// `self.cursor_is_page()` must be true.
    #[inline(always)]
    unsafe fn cursor_as_result(self: Pin<&mut Self>) -> RequireResult {
        // SAFETY: Per `# Safety` `cursor_is_page()` is true.
        let page = unsafe { self.cursor_page() };
        if self.mark_accessed {
            // SAFETY: `page` is in the page list of the owner, whose lock this cursor holds.
            unsafe { pmm_page_queues().mark_accessed(page) };
        }
        // Inform `page_as_result_no_increment` whether the owner is the `target`, but otherwise let
        // it calculate the actual writability of the page.
        // SAFETY: `page` is in the page list of the owner, which is `target` if
        // `target_is_owner()`.
        let result = unsafe { self.page_as_result_no_increment(page, self.target_is_owner()) };
        self.increment_cursor();
        result
    }

    /// Allocates a new page for the target that is a copy of the provided `source` page. On
    /// success page is inserted into target at the current `offset` and the cursor is incremented.
    /// If beginning the insertion fails the cursor is invalidated and `offset` is unchanged.
    /// `currently_faulting` is the page fault that the copy is for, if any.
    ///
    /// # Safety
    ///
    /// * The cursor must be valid (established and not invalidated since).
    /// * `source` must be the zero page, or the page in the slot the cursor is currently at.
    /// * `deferred` must have been made for `target`.
    /// * The page list conditions of [`VmCowPages::begin_add_page_locked`] must hold for `target`
    ///   and the current `offset`: no reference into the page list of `target` is live across the
    ///   call, and if this is called from a callback of a raw traversal of that page list,
    ///   `target` is not directly backed by a user pager and its slot at `offset` already exists
    ///   and is not empty.
    ///
    /// # Safety-usable invariant
    ///
    /// If `target` is not directly backed by a user pager and its slot at the current `offset`
    /// already exists and is not empty, then this call, whether it succeeds or fails, inserts no
    /// node into the page list of `target`, removes none from it, and creates no
    /// `&mut VmPageList` or `&mut VmPageListNode` into it. On `Ok` the content of that slot has
    /// been replaced in place with the returned page.
    unsafe fn target_allocate_copy_page_as_result(
        mut self: Pin<&mut Self>,
        source: VmPagePtr,
        dirty_state: DirtyState,
        mut deferred: Pin<&mut DeferredOps<'_>>,
        page_request: &mut AnonymousPageRequest,
        currently_faulting: Option<&CurrentlyFaulting<'_>>,
    ) -> Result<RequireResult, Status> {
        let target: &'a VmCowPages = self.target;
        let offset = self.offset;
        // SAFETY: Per `# Safety` `source` is the zero page or a page in the page list of the
        // owner, whose lock this cursor holds, so it is a live page.
        let source_paddr = unsafe { source.paddr() };
        // SAFETY: The argument is the `alloc_list` field of this cursor.
        let alloc_list = unsafe { Self::alloc_list_pin(self.as_mut().project().alloc_list) };
        // SAFETY: The allocation list, if any, satisfies the contract of `give_alloc_list`.
        // `source_paddr` is the zero page, or a page that stays in the owner's page list, and so
        // allocated and in the physmap, while this cursor holds the owner's lock.
        let out_page =
            unsafe { target.allocate_copy_page(source_paddr, alloc_list, Some(page_request)) }?;
        // The forked page was just allocated, and so cannot be a loaned page.
        debug_assert!({
            // SAFETY: `out_page` was just allocated and is owned by this function.
            unsafe { !out_page.is_loaned() }
        });

        // We could be allocating a page to replace a zero page marker in a pager-backed VMO. If so
        // then set its dirty state to what was requested, `complete_add_page_locked` below will
        // then insert the page into the appropriate page queue.
        if self.target_directly_backed_by_user_pager {
            // The only page we can be forking here is the zero page.
            debug_assert!(source == vm_get_zero_page());
            // The object directly owns the page.
            debug_assert!(self.target_is_owner());

            // SAFETY: `self.token` witnesses ownership of `target`'s lock, and
            // `allocate_copy_page` returned `out_page` in the `OBJECT` state about to be added to
            // `target` at `offset`.
            unsafe {
                target.update_dirty_state_locked(
                    &self.token,
                    out_page,
                    offset,
                    dirty_state,
                    /*is_pending_add=*/ true,
                );
            }
        }

        // For efficiently we would like to use the slot we already have in our cursor if possible,
        // however that can only be done if all of the following hold:
        //  * `target_is_owner()` - If not true then we do not even have a cursor (and hence slot)
        //    for where the insertion is happening.
        //  * `owner_cursor`, the cached `owner_info.cursor.current_ptr()`, is `Some` - Must be an
        //    actual node and slot already allocated, it is either empty or a marker type.
        //  * `page_source_type() != PageSourceType::UserPager` - May have intervals, which are
        //    zeroes that we could be overwriting here, but the slot itself we have found could be
        //    empty and the interval may need splitting. For simplicity we do not attempt to check
        //    for and handle interval splitting, and just skip reusing our slot in this case.
        let reuse_slot = if self.target_is_owner()
            && self.owner_info.owner.locked_or(target, &self.token).0.page_source_type()
                != PageSourceType::UserPager
        {
            self.owner_cursor
        } else {
            None
        };
        let can_reuse_slot = reuse_slot.is_some();
        let page_transaction = if let Some(slot) = reuse_slot {
            // SAFETY: `slot` is `owner_cursor`, so per the safety invariant on that field it is the
            // live slot at `owner_info.owner_offset` in the page list of the owner. `target` is the
            // owner, so that is the slot at `offset` in the page list of `target`. `target` is not
            // backed by a user pager, so has no intervals. Nothing touches the slot until the
            // transaction is completed below.
            unsafe {
                target.begin_add_page_with_slot_locked(
                    self.as_mut().project().token,
                    offset,
                    slot,
                    CanOverwriteSlot::ZeroMarkerOrInterval,
                )
            }
        } else {
            // SAFETY: The token of this cursor is for the lock of `target` (see `new`), and per
            // `# Safety` the page list conditions of `begin_add_page_locked` hold for `target`
            // and `offset`.
            unsafe {
                target.begin_add_page_locked(
                    self.as_mut().project().token,
                    offset,
                    CanOverwriteSlot::ZeroMarkerOrInterval,
                )
            }
        };
        let mut page_transaction = match page_transaction {
            Ok(page_transaction) => page_transaction,
            Err(status) => {
                core::hint::cold_path();
                // SAFETY: The contract of `rollback_allocated_page` is that of `free_page`:
                // `out_page` was freshly allocated (non-loaned) for `target` above, is exclusively
                // owned by this function, and is in no page queue or list; called in initialized,
                // blockable, non-interrupt `ThreadState::Running` context with no spinlocks,
                // thread lock, local scheduler `queue_lock_`, or conflicting current
                // `Thread`/`SchedulerState` reference held.
                unsafe { target.rollback_allocated_page(out_page) };
                // A failed `begin_add_page_locked` can have changed the nodes of the page list of
                // `target`, which the cursor may point into, so do not keep the cursor.
                self.as_mut().invalidate_cursor();
                return Err(status);
            }
        };

        // Skip range change updates in the case where we're forking the singleton zero page so that
        // we can use a more optimal unmap request ourselves. However, if the zero content came from
        // a hidden owner with a pending child range update (e.g. a concurrent `dedup_zero_page`
        // whose deferred unmap has not yet run), mappings in `target` may still point to the old
        // page rather than the shared zero page, so perform a full `Unmap` that the faulting
        // mapping does not skip.
        let (owner, owner_token) = self.owner_info.owner.locked_or(target, &self.token);
        let unmap_zero_page = source == vm_get_zero_page()
            && owner.pending_child_range_updates_locked(owner_token) == 0;
        // SAFETY: `page_transaction` was begun on `target` just above with no page list operation
        // since, `out_page` is an `OBJECT`-state page owned by this function that is in no page
        // queue, and per `# Safety` `deferred` was made for `target`. No reference to the slot, to
        // its node or to the page list of `target` is live: per `# Safety` none is live across
        // the call, and this function holds none.
        let old = unsafe {
            target.complete_add_page_locked(
                self.as_mut().project().token,
                &mut page_transaction,
                VmPageOrMarker::from_page(out_page),
                if unmap_zero_page { None } else { Some(deferred.as_mut()) },
            )
        };
        debug_assert!(!old.is_page_or_ref());
        if unmap_zero_page {
            // SAFETY: `self.token` witnesses ownership of `target`'s own lock, and per `# Safety`
            // `deferred` was made for `target`. `offset` is the cursor's offset, which is page
            // aligned by its safety invariant. `out_page` was just allocated and added there, so
            // it is not pinned. The content of `target` at `offset` was the zero page until now,
            // and no range update of the owner is pending for its children, so any mapping of it
            // only maps the shared zero page.
            unsafe {
                target.unmap_forked_zero_page_locked(
                    &self.token,
                    offset,
                    currently_faulting,
                    deferred.as_mut(),
                );
            }
        }

        // If asked to explicitly mark zero forks, and this is actually fork of the zero page, move
        // to the correct queue. Discardable pages are not considered zero forks as they are always
        // in the reclaimable page queues.
        if self.zero_fork && source == vm_get_zero_page() && !target.is_discardable() {
            // SAFETY: `out_page` was just added to `target`, which placed it in the page queues.
            unsafe { pmm_page_queues().move_anonymous_to_anonymous_zero_fork(out_page) };
        }

        // This is the only path where we can allocate a new page without being a clone (clones are
        // always cached). So we check here if we are not fully cached and if so perform a
        // clean/invalidate to flush our zeroes. After doing this we will not touch the page via the
        // physmap and so we can pretend there isn't an aliased mapping.
        // There are three potential states that may exist
        //  * VMO is cached, paged_ref might be null, we might have children -> no cache op needed
        //  * VMO is uncached, paged_ref is not null, we have no children -> cache op needed
        //  * VMO is uncached, paged_ref is null, we have no children -> cache op not needed /
        //                                                                state cannot happen
        // In the uncached case we know we have no children, since it is by definition not valid to
        // have copy-on-write children of uncached pages. The third case cannot happen, but even if
        // it could with no children and no paged_ref the pages cannot actually be referenced so any
        // cache operation is pointless.
        // The paged_ref could be null if the VmObjectPaged has been destroyed.
        // SAFETY: `self.token` witnesses ownership of `target`'s lock, and we only read the
        // mapping cache policy without calling `RefPtr::from_ref` or `RefPtr::add_ref`.
        if let Some(paged) = unsafe { target.get_paged_backlink_locked(&self.token) }
            // SAFETY: `paged` is `target`'s paged backlink so it shares `target`'s object lock,
            // which `self.token` witnesses.
            && unsafe { paged.vmo().get_mapping_cache_policy_locked(&self.token) }
                != ARCH_MMU_FLAG_CACHED
        {
            core::hint::cold_path();
            // SAFETY: Two operations. `out_page.paddr()`: `out_page` was just added to `target`,
            // whose lock `self.token` proves is held, so it is a live page that is safe to inspect.
            // `arch_clean_invalidate_cache_range`: `vaddr` is the physmap address of that page, so
            // `[vaddr, vaddr + page::SIZE)` is a valid mapped range that does not wrap.
            unsafe {
                let vaddr = paddr_to_physmap(out_page.paddr());
                arch_clean_invalidate_cache_range(vaddr.0, ::page::SIZE);
            }
        }

        // Need to increment the cursor, but we have also potentially modified the page lists in the
        // process of inserting the page.
        if self.target_is_owner() {
            // In the case of `target_is_owner()` we may have to create a node and need to establish
            // a cursor. However, if we were able to reuse the slot and insert directly into the
            // cursor, then we know that we already had a node and that the cursor remains valid as
            // the page list was not otherwise modified.
            if !can_reuse_slot {
                self.as_mut().increment_offset_and_invalidate_cursor(::page::SIZE as u64);
            } else {
                // Cursor should have been updated to the new page
                debug_assert!(self.cursor_is_page());
                debug_assert!({
                    // SAFETY: `cursor_is_page` was asserted above.
                    unsafe { self.cursor_page() == out_page }
                });
                self.as_mut().increment_cursor();
            }
        } else {
            // If `!target_is_owner()` then the owner's page list will not have been modified, so
            // safe to just increment.
            self.as_mut().increment_cursor();
        }

        // Return the page. We know it's in the target, since we just put it there, but let
        // `page_as_result_no_increment` determine if that means it is actually writable or not.
        // SAFETY: `out_page` is an `OBJECT`-state page that was just added to `target`.
        Ok(unsafe { self.page_as_result_no_increment(out_page, true) })
    }

    /// Attempts to turn the current cursor, which must be a reference, into a page.
    ///
    /// # Safety
    ///
    /// `self.cursor_is_reference()` must be true.
    ///
    /// # Safety-usable invariant
    ///
    /// On `Ok`, the slot that the cursor is at holds a page: `self.cursor_is_page()` is true.
    unsafe fn cursor_reference_to_page(
        self: Pin<&mut Self>,
        page_request: &mut AnonymousPageRequest,
    ) -> Result<(), Status> {
        debug_assert!(self.cursor_is_reference());

        let (owner, owner_token) = self.owner_info.owner.locked_or(self.target, &self.token);
        // SAFETY: Per `# Safety` `cursor_is_reference()` is true, so `owner_cursor` is `Some`.
        let mut slot = unsafe { self.owner_cursor.unwrap_unchecked() };
        // SAFETY: Per the safety invariant on `owner_cursor`, `slot` points to a live slot of the
        // owner's page list (this cursor is being used, so it is not one that may only be dropped),
        // and no other reference to the slot is live as this method borrows the cursor exclusively.
        let page_or_mark = VmPageOrMarkerRef::new(unsafe { slot.as_mut() });
        // SAFETY: `page_or_mark` is the slot at `owner_info.owner_offset` in the page list of
        // `owner`, whose lock `owner_token` proves is held, and per `# Safety` it holds a
        // reference, which a page list slot only does for a live reference of the compressor.
        // The callee takes `page_or_mark` by value, so it borrows the slot exclusively for the
        // whole call: nothing else uses the slot until it returns, as this method borrows the
        // cursor exclusively and does not use `owner_cursor` during the call.
        unsafe {
            owner.replace_reference_with_page_locked(
                owner_token,
                page_or_mark,
                self.owner_info.owner_offset,
                Some(page_request),
            )
        }
    }

    /// Helper for generating a read request for the given maximal range.
    fn read_request(&self, max_request_pages: u64, page_request: Pin<&PageRequest>) -> Status {
        let (owner, owner_token) = self.owner_info.owner.locked_or(self.target, &self.token);
        // The owner must have a page_source to be doing a read request, and the caller must hold
        // its `paged_vmo_lock` (via a `DeferredOps`) to serialize against shrinking resizes on the
        // root.
        let page_source = owner.page_source().expect("read_request requires a page source");
        debug_assert!(page_source.paged_vmo_lock_is_held());
        // The cursor should be explicitly empty as read requests are only for complete content
        // absence.
        debug_assert!(self.cursor_is_empty());
        debug_assert!(!self.cursor_is_in_interval_zero());
        // The total range requested should not be beyond the cursors valid range.
        debug_assert!(self.offset + (::page::SIZE as u64) * max_request_pages <= self.end_offset);
        debug_assert!(max_request_pages > 0);

        let mut vmo_debug_info = VmoDebugInfo::default();
        // The page owner has a page source so it cannot be a hidden node, but the VmObjectPaged
        // could have been destroyed. We could be looking up a page via a lookup in a child after
        // the parent VmObjectPaged has gone away, so paged_ref could be null. Let the page source
        // handle any failures requesting the pages.
        // SAFETY: `owner_token` witnesses ownership of `owner`'s lock, and we only inspect
        // borrowed metadata (`user_id` and `get_name_locked`) without calling `RefPtr::from_ref`
        // or `RefPtr::add_ref`.
        if let Some(paged) = unsafe { owner.get_paged_backlink_locked(owner_token) } {
            vmo_debug_info.vmo_id = paged.vmo().user_id();
            // SAFETY: `paged` is `owner`'s paged backlink so it shares `owner`'s object lock,
            // which `owner_token` witnesses.
            vmo_debug_info.vmo_name =
                unsafe { paged.vmo().get_name_locked(owner_token) }.truncated();
        }

        // Try and batch more pages up to `max_request_pages`.
        let mut request_size = max_request_pages * (::page::SIZE as u64);
        if !self.target_is_owner() {
            debug_assert!(self.owner_info.visible_end > self.offset);
            // Limit the request by the number of pages that are actually visible from the `target`
            // to owner.
            request_size = cmp::min(request_size, self.owner_info.visible_end - self.offset);
        }
        // Limit `request_size` to the first page visible in the page owner to avoid requesting
        // pages that are already present. If there is one page present in an otherwise long run of
        // absent pages then it might be preferable to have one big page request, but for now only
        // request absent pages. If already requesting a single page then can avoid the page list
        // operation.
        let owner_offset = self.owner_info.owner_offset;
        debug_assert!(owner_offset + request_size <= owner.size_locked(owner_token));
        if request_size > (::page::SIZE as u64) {
            let _ = owner.page_list_locked(owner_token).for_every_page_in_range(
                owner_offset,
                owner_offset + request_size,
                |p, offset| {
                    debug_assert!(!p.is_parent_content());
                    // Content should have been empty initially, so should not find anything at the
                    // start offset.
                    debug_assert!(offset > owner_offset);
                    // If this is an interval sentinel, it can only be a start or slot, since we
                    // know we started in a true gap outside of an interval.
                    debug_assert!(
                        !p.is_interval() || p.is_interval_slot() || p.is_interval_start()
                    );
                    let new_size = offset - owner_offset;
                    // Due to the limited range of the operation, the only way this callback ever
                    // fires is if the range is actually getting trimmed.
                    debug_assert!(new_size < request_size);
                    request_size = new_size;
                    Status::STOP
                },
            );
        }
        debug_assert!(request_size >= (::page::SIZE as u64));

        let status =
            page_source.get_pages(owner_offset, request_size, page_request, vmo_debug_info);
        // Pager page sources will never synchronously return a page.
        let Err(status) = status else {
            core::hint::cold_path();
            panic!("page source synchronously returned a page");
        };
        status
    }

    /// Helper for generating a dirty request for the given maximal range.
    fn dirty_request(
        &self,
        max_request_pages: u64,
        page_request: Pin<&LazyPageRequest>,
    ) -> Result<(), Status> {
        // Dirty requests, unlike read requests, happen directly against the target, and not the
        // owner. This is because to make something dirty you must own it. Simply checking for
        // `target_is_owner()` is insufficient, since the cursor may have been made invalid
        // (clearing the owner) just prior to generating this dirty request, and we do not otherwise
        // need the cursor here.
        // So we also validate that we have no parent, and that we have a page source.
        debug_assert!(self.target_is_owner());
        debug_assert!(!self.target.has_parent_locked(&self.token));
        debug_assert!(self.target.page_source().is_some());
        debug_assert!(max_request_pages > 0);
        debug_assert!(self.offset + (::page::SIZE as u64) * max_request_pages <= self.end_offset);

        // As we know `target` is the owner there is no need to trim the requested range to any kind
        // of visible range, so just attempt to dirty the entire range.
        // SAFETY: `self.token` witnesses ownership of `self.target`'s own lock.
        let dirty_len = unsafe {
            self.target.prepare_for_write_locked(
                &self.token,
                VmCowRange::new(self.offset, (::page::SIZE as u64) * max_request_pages),
                page_request,
            )
        }?;
        // If success is claimed then it must be the case that at least one page was dirtied,
        // allowing us to make progress.
        debug_assert!(dirty_len != 0 && dirty_len <= max_request_pages * (::page::SIZE as u64));
        Ok(())
    }
}

impl VmCowPages {
    /// See `VmObjectInterface::get_attributed_memory_in_range`.
    #[inline]
    pub fn get_attributed_memory_in_range_locked(
        &self,
        token: &LockToken<'_, VmCowPagesLockClass>,
        range: VmCowRange,
    ) -> AttributionCounts {
        self.assert_canary();

        debug_assert!(!self.is_hidden());

        let compression = pmm::get_page_compression();

        // Accumulate bytes for all pages and references this node has ownership over.
        let mut counts = AttributionCounts::zero();
        let status = self.for_every_owned_hierarchy_page_in_range_locked(
            token,
            |p, owner, _this_offset, _owner_offset| {
                // Capture `counts` as a whole, so that the closure holds a single pointer to it
                // rather than one pointer per accumulator field used below.
                let counts = &mut counts;
                // The short-circuit condition of (owner == this) greatly improves performance by
                // removing the need to dereference 'random' vm_page_ts/references in the common
                // case, greatly reducing memory stalls. For this reason the get_share_count is a
                // callback, and not a value.
                #[inline]
                fn do_attribution(
                    owner_is_self: bool,
                    get_share_count: impl FnOnce() -> u32,
                    bytes: &mut usize,
                    private_bytes: &mut usize,
                    scaled_bytes: &mut FractionalBytes,
                ) {
                    let share_count = if owner_is_self { 0 } else { get_share_count() };
                    if share_count == 0 {
                        *bytes += ::page::SIZE;
                        *private_bytes += ::page::SIZE;
                        *scaled_bytes += ::page::SIZE as u64;
                    } else {
                        // An unshared (i.e. private) page has a share count of 0, add 1 to get the
                        // number of owners and scale the full page by this.
                        let scaled_contribution = FractionalBytes::from_fraction(
                            ::page::SIZE as u64,
                            u64::from(share_count) + 1,
                        );
                        *bytes += ::page::SIZE;
                        *scaled_bytes += scaled_contribution;
                    }
                }

                let owner_is_self = ptr::eq(owner, self);
                if p.is_page() {
                    do_attribution(
                        owner_is_self,
                        || {
                            // SAFETY: `p` is a page in `owner`'s page list in the `OBJECT` state
                            // and `owner`'s lock is held by the walk.
                            unsafe { p.page().get_share_count() }
                        },
                        &mut counts.uncompressed_bytes,
                        &mut counts.private_uncompressed_bytes,
                        &mut counts.scaled_uncompressed_bytes,
                    );
                } else if p.is_reference() {
                    do_attribution(
                        owner_is_self,
                        || {
                            let compression = compression.expect("compression must be present");
                            // SAFETY: `p` holds a live reference owned by `owner`'s page list, and
                            // `owner`'s lock is held by the walk.
                            unsafe { compression.get_metadata(p.reference()) }
                        },
                        &mut counts.compressed_bytes,
                        &mut counts.private_compressed_bytes,
                        &mut counts.scaled_compressed_bytes,
                    );
                }
                Status::NEXT
            },
            range.offset,
            range.len,
        );
        debug_assert!(status.is_ok());

        counts
    }

    /// See `for_every_owned_hierarchy_page_in_range`. Each entry given to `func` is constant and
    /// may not be modified in any way.
    ///
    /// `token` must be for the lock of `self`.
    #[inline]
    pub(super) fn for_every_owned_hierarchy_page_in_range_locked<T>(
        &self,
        token: &LockToken<'_, VmCowPagesLockClass>,
        mut func: T,
        offset: u64,
        size: u64,
    ) -> Result<(), Status>
    where
        T: for<'s> FnMut(&'s VmPageOrMarker, &VmCowPages, u64, u64) -> Status,
    {
        let mut ctx = ();
        // SAFETY: `ConstEntry` only reads `cur`'s page list via shared reference (`&VmPageList`).
        // For the token, this safe function relies on its callers passing `token` as its doc says,
        // as every safe `*_locked` method relies on its `token`. No pre-locked parent is passed.
        unsafe {
            self.for_every_owned_hierarchy_page_in_range::<ConstEntry, _, _, _>(
                token,
                &mut ctx,
                |_, p, owner, _, this_off, owner_off| func(p, owner, this_off, owner_off),
                |_, _| {},
                offset,
                size,
                None,
            )
        }
    }

    /// Iterates owned hierarchy entries in `[offset, offset + size)`, giving `func` a
    /// [`VmPageOrMarkerRef`] for limited in-place mutation (such as replacing a compressed
    /// reference with a page) without removing entries from the page list.
    ///
    /// See [`Self::for_every_owned_hierarchy_page_in_range`].
    ///
    /// # Safety
    ///
    /// * `token` must witness ownership of `self`'s own `VmCowPages` lock.
    /// * `func` must not access the page list of the node it is called for (`owner`) other than
    ///   through the [`VmPageOrMarkerRef`] passed to it.
    /// * No reference or cursor into the page list of `self` may be live across the call.
    /// * This may acquire the lock of each ancestor of `self` in turn, so the acquisition
    ///   preconditions of [`LockedPtr::acquire_raw`] must hold for every ancestor of `self`.
    ///
    /// # Safety-usable invariant
    ///
    /// While `func` is running, the lock of the `owner` passed to it is held, and the `&LockToken`
    /// passed to it is for that lock.
    #[inline]
    pub(super) unsafe fn for_every_owned_mutable_hierarchy_page_in_range_locked<T>(
        &self,
        token: &mut LockToken<'_, VmCowPagesLockClass>,
        mut func: T,
        offset: u64,
        size: u64,
    ) -> Result<(), Status>
    where
        T: for<'s> FnMut(
            VmPageOrMarkerRef<'s>,
            &VmCowPages,
            &LockToken<'_, VmCowPagesLockClass>,
            u64,
            u64,
        ) -> Status,
    {
        let mut ctx = ();
        // SAFETY: The contract of `for_every_owned_hierarchy_page_in_range` for `RefEntry` is this
        // function's `# Safety`. No pre-locked parent is passed.
        unsafe {
            self.for_every_owned_hierarchy_page_in_range::<RefEntry, _, _, _>(
                token,
                &mut ctx,
                |_, p, owner, owner_token, this_off, owner_off| {
                    func(p, owner, owner_token, this_off, owner_off)
                },
                |_, _| {},
                offset,
                size,
                None,
            )
        }
    }

    /// Iterates owned hierarchy entries in `[offset, offset + size)`, giving `func` a mutable
    /// entry that it may modify or replace with an empty entry, and calling `on_node_done` after
    /// traversing each node while that node's lock is still held.
    ///
    /// See `for_every_owned_hierarchy_page_in_range`.
    ///
    /// # Safety
    ///
    /// * `token` must be for the lock of `self`, and the token in `parent` (if any) for the lock
    ///   of the parent it is paired with: a `LockToken` only proves that some `VmCowPages` lock
    ///   is held.
    /// * `func` must not access the page list of the node it is called for (`owner`) other than
    ///   through the `&mut VmPageOrMarker` passed to it.
    /// * No reference or cursor into the page list of `self` may be live across the call (obtained
    ///   before it and used during or after it).
    /// * If `parent` is `Some`, the same applies to the page list of that parent: the walk mutates
    ///   it, although the token passed for it is shared.
    ///
    /// # Safety-usable invariant
    ///
    /// While `func` or `on_node_done` is running, the lock of the `owner` passed to it is held,
    /// and `on_node_done` is invoked for each traversed node before the walk releases that node's
    /// lock.
    #[inline]
    #[expect(clippy::too_many_arguments)]
    pub(super) unsafe fn remove_owned_hierarchy_pages_in_range_locked<Ctx, T, D>(
        &self,
        token: &mut LockToken<'_, VmCowPagesLockClass>,
        ctx: &mut Ctx,
        mut func: T,
        on_node_done: D,
        offset: u64,
        size: u64,
        parent: Option<(&VmCowPages, &LockToken<'_, VmCowPagesLockClass>)>,
    ) -> Result<(), Status>
    where
        T: for<'s> FnMut(&mut Ctx, &'s mut VmPageOrMarker, &VmCowPages, u64, u64) -> Status,
        D: FnMut(&mut Ctx, &VmCowPages),
    {
        // SAFETY: The contract of `for_every_owned_hierarchy_page_in_range` for `MutEntry` is this
        // function's `# Safety`.
        unsafe {
            self.for_every_owned_hierarchy_page_in_range::<MutEntry, Ctx, _, D>(
                token,
                ctx,
                |ctx, p, owner, _, this_off, owner_off| func(ctx, p, owner, this_off, owner_off),
                on_node_done,
                offset,
                size,
                parent,
            )
        }
    }

    /// Iterates a range within a visible node, invoking a callback for every `VmPageOrMarker` the
    /// node owns (fully or partially) in that range.
    ///
    /// The callback is invoked at most once per each offset within the range, as the node can own
    /// at most one entry at each offset. Either:
    ///  * The node directly contains the first visible entry at the offset and thus fully owns it.
    ///  * A hidden parent contains the first visible entry at the offset and thus the node
    ///    partially owns it.
    ///  * A visible parent contains the first visible entry at the offset and thus that parent
    ///    fully owns it. This method doesn't evaluate such parents and skips the offset.
    ///  * There is no visible entry at the offset. This method skips the offset.
    ///
    /// Prefer using the non-generic methods above over invoking this function directly.
    ///
    /// The caller provides:
    ///  * `self`: Node to begin the iteration from. It must be a visible node.
    ///  * `func`: Callback function invoked for each non-empty entry.
    ///  * `offset`: Offset relative to `self` to begin iterating at.
    ///  * `size`: Size of the range to iterate.
    ///  * `parent`: If the caller has locked the immediate parent, then it can pass the parent and
    ///    a token for its lock in here to avoid double locking, otherwise if no parent or not
    ///    locked `None` can be given.
    ///
    /// The type `P` selects the entry type handed to `func` and the matching page list traversal;
    /// see [`OwnedHierarchyWalk`].
    /// The type `T` must be:
    /// `FnMut(&mut Ctx, P::Entry<'_>, &VmCowPages, &LockToken<'_, VmCowPagesLockClass>, u64, u64)
    /// -> Status` (passing `owner`, `owner_token`, `self_offset`, and `owner_offset`).
    ///  The return value controls whether iteration continues:
    ///   * `Status::NEXT`: Continue iteration or stop with `Ok(())` if no more entries to iterate.
    ///   * `Status::STOP`: Stop iteration immediately with `Ok(())`.
    ///   * Any other code: Stop iteration immediately with that error code.
    ///
    /// Returns `Ok(())` if no `func` invocations returned any errors, otherwise returns the error
    /// code from the failing `func` invocation.
    ///
    /// # Safety
    ///
    /// `token` must be for the lock of `self`, and the token in `parent` (if any) for the lock of
    /// the parent it is paired with: a `LockToken` only proves that some `VmCowPages` lock is
    /// held.
    ///
    /// If `P` mutates slots in the walked nodes' page lists (`MutEntry` or `RefEntry`):
    ///
    /// * `func` must not access the page list of the node it is called for (`owner`) other than
    ///   through the entry passed to it.
    /// * No reference or cursor into the page list of `self`, or of the parent given in `parent`
    ///   (if any), may be live across the call (obtained before it and used during or after it).
    ///   `token` and the token in `parent` are shared, so they do not rule such a reference out.
    ///   Every other node the walk visits is an ancestor whose lock the walk acquires itself.
    ///
    /// # Safety-usable invariant
    ///
    /// While `func` or `on_node_done` is running, the lock of the `owner` passed to it is held
    /// (and the `&LockToken` passed to `func` is for `owner`'s lock), and `on_node_done` is
    /// invoked for each traversed node before the walk releases that node's lock.
    #[inline]
    #[expect(clippy::too_many_arguments)]
    unsafe fn for_every_owned_hierarchy_page_in_range<P: OwnedHierarchyWalk, Ctx, T, D>(
        &self,
        token: &LockToken<'_, VmCowPagesLockClass>,
        ctx: &mut Ctx,
        mut func: T,
        mut on_node_done: D,
        offset: u64,
        size: u64,
        parent: Option<(&VmCowPages, &LockToken<'_, VmCowPagesLockClass>)>,
    ) -> Result<(), Status>
    where
        T: for<'s> FnMut(
            &mut Ctx,
            P::Entry<'s>,
            &VmCowPages,
            &LockToken<'_, VmCowPagesLockClass>,
            u64,
            u64,
        ) -> Status,
        D: FnMut(&mut Ctx, &VmCowPages),
    {
        debug_assert!(self.lock_is_held());
        debug_assert!(::page::is_page_rounded(offset as usize));
        debug_assert!(::page::is_page_rounded(size as usize));

        let mut start_in_self = offset;
        let end_in_self = {
            let (end, overflow) = offset.overflowing_add(size);
            debug_assert!(!overflow);
            end
        };
        let mut start_in_cur = start_in_self;
        let mut end_in_cur = end_in_self;

        ksync::lock!(let walker = LockedParentWalker::new(parent));

        while start_in_self < end_in_self {
            let mut stopped_early = false;
            // These are `Cell`s as both `page_callback` and `gap_callback` update them.
            let parent_content_start = Cell::new(u64::MAX);
            let parent_content_end = Cell::new(0u64);
            let (cur, cur_token) = walker.current(self, token);
            let page_callback = |p: P::Entry<'_>, page_offset: u64| {
                let cur_to_self = start_in_cur - start_in_self;
                // If we had started tracking a run of contiguous parent content then we must walk
                // up once it stops, either due to a gap or a switch to some other entry type.
                if parent_content_end.get() != 0
                    && (page_offset != parent_content_end.get() || !p.is_parent_content())
                {
                    return Status::STOP;
                }
                if p.is_parent_content() {
                    // ParentContent markers can exist spuriously (see explanation on
                    // tree_has_parent_content_markers) and so only consider walking up if within
                    // the parent_limit.
                    if page_offset < cur.parent_limit_locked(cur_token) {
                        // Either adding to or starting a new contiguous parent content run.
                        parent_content_start.set(cmp::min(parent_content_start.get(), page_offset));
                        parent_content_end.set(page_offset + (::page::SIZE as u64));
                    }
                    return Status::NEXT;
                }
                let status = func(ctx, p, cur, cur_token, page_offset - cur_to_self, page_offset);
                if status == Status::STOP {
                    stopped_early = true;
                }
                status
            };
            // For efficiency of the gap_callback we pre-calculate whether or not gaps need to be
            // considered at all. Although we could use a different kind of page_list iteration
            // when not considering gaps, doing so creates a code branch that causes two usages of
            // the page_callback, which greatly hurts inlining and code generation.
            // If can see into a hidden parent, and cannot use content markers to optimize the walk
            // up, then we need to consider any gaps.
            let consider_gaps = cur.is_parent_hidden_locked(cur_token)
                && start_in_cur < cur.parent_limit_locked(cur_token)
                && !cur.node_has_parent_content_markers();

            let gap_callback = |gap_start_offset: u64, gap_end_offset: u64| {
                if !consider_gaps {
                    return Status::NEXT;
                }
                // The gap is empty, so walk up if the parent is accessible from any part of it.
                // Mark the range immediately preceding the gap as processed.

                // Gaps will never be considered on nodes that have parent content markers, so
                // should never be in the middle of calculating a parent content run.
                debug_assert!(parent_content_end.get() == 0);
                if gap_start_offset < cur.parent_limit_locked(cur_token) {
                    parent_content_start.set(gap_start_offset);
                    parent_content_end.set(gap_end_offset);
                    return Status::STOP;
                }
                Status::NEXT
            };

            // SAFETY: `cur_token` is for `cur`'s lock: for `self` and the parent given in `parent`
            // that is this function's `# Safety`, and any other `cur` is an ancestor that `walker`
            // locked during this call, whose `LockedPtr` gives the token for that lock. The caller
            // guarantees `func` does not touch `cur`'s page list other than through the entry
            // handed to it, including through the `cur_token` it is passed. `page_callback` and
            // `gap_callback` themselves use `cur_token` only for `parent_limit_locked`, which
            // does not touch the page list. No reference or cursor into `cur`'s page list
            // from before this call is in use: for `self` and the parent given in `parent` that is
            // again this function's `# Safety`, and into the page list of an ancestor that `walker`
            // locked this function makes no reference outside `P::traverse`.
            let traverse_result = unsafe {
                P::traverse(cur, cur_token, start_in_cur, end_in_cur, page_callback, gap_callback)
            };
            // Invoke `on_node_done` while `cur`'s lock is still held by `walker`, on every exit
            // path (error, early stop, walk_up, or reset).
            on_node_done(ctx, cur);
            traverse_result?;

            // If the page callback wanted to stop early, then do so.
            if stopped_early {
                return Ok(());
            }

            let parent_content_start = parent_content_start.get();
            let parent_content_end = parent_content_end.get();
            if parent_content_end != 0 {
                // If we found a run of parent content, either via parent content markers or from a
                // gap, then need to walk up and look for it.
                start_in_self += parent_content_start - start_in_cur;
                start_in_cur = parent_content_start + cur.parent_offset_locked(cur_token);
                end_in_cur = cmp::min(parent_content_end, cur.parent_limit_locked(cur_token))
                    + cur.parent_offset_locked(cur_token);
                walker.as_mut().walk_up(self, token);
            } else {
                // If not walk up, then mark the entire range as processed and begin another walk
                // up from `self`.
                start_in_self += end_in_cur - start_in_cur;
                start_in_cur = start_in_self;
                end_in_cur = end_in_self;
                walker.as_mut().reset();
            }
        }

        Ok(())
    }

    /// Searches for the initial content, i.e. the content that would be used to initially populate
    /// the page, of `self` at `offset`. Whether there is presently any content populated in `self`
    /// is ignored, and if there is content then this will still return what would be used to
    /// re-populate that slot.
    ///
    /// # Safety
    ///
    /// * Whoever uses `cursor` of the initialized [`PageLookup`], or a pointer from its
    ///   `current_ptr()`, must keep to the conditions of `VmPageListCursor::new` for the page list
    ///   it points into for as long as they do.
    /// * This may acquire the lock of each ancestor of `self` in turn, so the acquisition
    ///   preconditions of [`LockedPtr::acquire_raw`] must hold for every ancestor of `self`
    ///   (blockable thread context, no spinlocks held, no active `ChainLockTransaction`, caller
    ///   does not hold any ancestor lock, and under lockdep every held `VmCowPages` lock has lock
    ///   order below each ancestor).
    #[inline]
    pub(super) unsafe fn find_initial_page_content_locked<'a>(
        &'a self,
        token: &'a LockToken<'_, VmCowPagesLockClass>,
        offset: u64,
    ) -> impl PinInit<PageLookup<'a>> {
        // If the parent can supply content, lock it directly into `owner` so that the search
        // below starts from it. Otherwise the result is no cursor and no owner.
        let parent = if self.has_parent_locked(token) && offset < self.parent_limit_locked(token) {
            // SAFETY: The initializer is only run into `PageLookup::owner`, which the search
            // below either keeps holding the parent's lock or walks further up with, and the
            // returned `PageLookup` gives its users no safe way to release a parent reference
            // while `owner` holds its lock. Per `# Safety`, the `LockedPtr::acquire_raw`
            // preconditions hold for `self`'s parent.
            unsafe { self.parent_lock_init_locked(token) }
        } else {
            None
        };
        let search_parent = parent.is_some();
        pin_init!(PageLookup {
            cursor: VmPageListCursor::default(),
            owner <- LockedPtr::init_or_empty(parent),
            owner_offset: offset,
            visible_end: offset + (::page::SIZE as u64),
        })
        .pin_chain(move |lookup| {
            if search_parent {
                // SAFETY: `token` is borrowed for `'a`, so the lock of `self` stays held for as
                // long as the `PageLookup<'a>` being initialized exists. Per `# Safety`, callers
                // uphold the `VmPageListCursor::new` invariant for `lookup.cursor`, and the
                // `LockedPtr::acquire_raw` preconditions hold for every ancestor of `self`.
                unsafe {
                    self.find_page_content_into_locked(
                        token,
                        lookup,
                        offset + self.parent_offset_locked(token),
                        ::page::SIZE as u64,
                    );
                }
            }
            Ok(())
        })
    }

    /// Searches for the content for the page in `self` at `offset`. If the offset is already
    /// populated in `self` then that page is returned with the `owner` unset, otherwise the parent
    /// hierarchy is searched for any content. The result could be used to initialize a commit, or
    /// compare an existing commit with the original. The initial content is a `VmPageListCursor`
    /// and may be invalid if there was no explicit initial content. How to interpret an absence of
    /// content, whether it is zero or otherwise, is left up to the caller.
    ///
    /// If an ancestor has a committed page which corresponds to `offset`, returns a cursor with
    /// `current()` as that page as well as a `LockedPtr` to the `VmCowPages` and offset which own
    /// the page. If no ancestor has a committed page for the offset, returns a cursor whose
    /// `current()` is `None` or an empty slot, as well as the `VmCowPages`/offset which need to be
    /// queried to populate the page. If `self` needs to be queried to populate the page, `owner`
    /// is not set, otherwise it is set to the ancestor that owns the page. The reason being that
    /// `self` will already be externally locked by the caller, whereas an ancestor needs to be
    /// locked inside this function.
    ///
    /// The returned `visible_end` represents the size of the range in the owner for which it can
    /// be assumed that no child has content for, although for which the content might be in yet a
    /// higher up parent. This will always be a subset of the provided `max_owner_length`, which
    /// serves as a bound for the calculation and so passing in a smaller `max_owner_length` can
    /// sometimes be more efficient.
    /// It is an error for the `max_owner_length` to be < `page::SIZE`.
    #[inline]
    pub(super) fn find_page_content_locked<'a>(
        &'a self,
        token: &'a LockToken<'_, VmCowPagesLockClass>,
        offset: u64,
        max_owner_length: u64,
    ) -> impl PinInit<PageLookup<'a>> {
        PageLookup::empty(offset, offset + max_owner_length).pin_chain(move |lookup| {
            // SAFETY: `token` is borrowed for `'a`, so the lock of `self` stays held for as long as
            // the `PageLookup<'a>` being initialized exists. The second clause is the safety
            // invariant on `PageLookup::cursor`: the users of the initialized `PageLookup` uphold
            // the conditions of `VmPageListCursor::new` for as long as its cursor, or a pointer
            // from the cursor's `current_ptr()`, is used. The one user of this initializer,
            // `lookup_readable_locked`, only reads, and never uses the cursor of the result: it
            // reads `visible_end`, `owner_offset` and `owner()`.
            unsafe { self.find_page_content_into_locked(token, lookup, offset, max_owner_length) };
            Ok(())
        })
    }

    /// `find_page_content_locked` searching from `lookup.owner` (or from `self` if it is empty),
    /// where `offset` is relative to that starting node, and filling in `lookup` with the result.
    ///
    /// `lookup` may be reused from a previous lookup: its `cursor`, `owner_offset` and
    /// `visible_end` are always overwritten.
    ///
    /// The search may acquire the lock of each ancestor of the starting node in turn, so callers
    /// must uphold the locking rules of [`LockedPtr::acquire_raw`] (blockable context, no
    /// spinlocks or active `ChainLockTransaction`, no ancestor locks held, and under lockdep every
    /// held `VmCowPages` lock must have a lock order below that of each ancestor).
    ///
    /// # Safety
    ///
    /// * The lock of `self`, which `token` proves is held now, must stay held for as long as
    ///   `lookup` holds the result. If `self` is the owner then `lookup.cursor` points into the
    ///   page list of `self` with `lookup.owner` empty, so nothing in `lookup` keeps that lock
    ///   held, and the borrow of `token` ends when this returns.
    /// * For as long as `lookup.cursor`, or a pointer returned by its `current_ptr()`, is used, the
    ///   conditions of [`VmPageListCursor::new`] must hold for the page list it points into: no
    ///   node may be inserted into or removed from that list, and nothing may write to a node while
    ///   `current()`, `for_every_contiguous()`, or `VmPageList::for_every_page_in_cursor_range()`
    ///   holds a reference into it.
    pub(super) unsafe fn find_page_content_into_locked<'a>(
        &'a self,
        token: &LockToken<'_, VmCowPagesLockClass>,
        lookup: Pin<&mut PageLookup<'a>>,
        mut offset: u64,
        mut max_owner_length: u64,
    ) {
        let this_offset = offset;
        let lookup = lookup.project();
        let mut cur = lookup.owner;

        // Search up the clone chain for any committed pages. cur_offset is the offset
        // into cur we care about. The loop terminates either when that offset contains
        // a committed page or when that offset can't reach into the parent.
        loop {
            let (c, c_token) = cur.locked_or(self, token);
            if offset >= c.parent_limit_locked(c_token) {
                break;
            }
            debug_assert!(c.has_parent_locked(c_token));

            // SAFETY: `c`'s lock is held (`cur`, or `token` for `self`), so
            // `page_list_locked_ptr_unchecked` returns a non-null, aligned pointer to `c`'s live,
            // initialized `VmPageList`, and nothing writes it or holds a conflicting `&mut`
            // reference during this call. The cursor is either stored in `lookup` alongside `cur`,
            // which keeps holding that lock, or is not used again once `cur` moves on to the
            // parent. Nothing conflicts with it: this function only reads `c`'s page list, and
            // only through the cursor, and once the cursor has been handed to the caller in
            // `lookup`, per `# Safety` no node is inserted into or removed from that list, and no
            // slot is written under a reference of the cursor, for as long as the cursor is used
            // (see `page_list_locked_ptr_unchecked` and `VmPageListCursor::new`).
            let mut cursor = unsafe {
                VmPageList::lookup_nearest_mut_cursor_raw(
                    c.page_list_locked_ptr_unchecked(c_token),
                    offset,
                )
            };
            let p = cursor.current();
            let has_slot = p.is_some();
            let cursor_correct_offset = has_slot && cursor.offset() == offset;
            // If this slot has any actual content, then can immediately return it.
            if cursor_correct_offset
                && p.is_some_and(|slot| !slot.is_empty() && !slot.is_parent_content())
            {
                *lookup.cursor = cursor;
                *lookup.owner_offset = offset;
                *lookup.visible_end = max_owner_length + this_offset;
                return;
            }
            // If using parent content markers then unless there is a marker we can skip walking
            // up, as we know there is no content above us.
            if c.node_has_parent_content_markers()
                && (!cursor_correct_offset || !p.is_some_and(|slot| slot.is_parent_content()))
            {
                // `lookup` may hold the cursor of a previous lookup (see
                // `LookupCursor::establish_cursor_slow`), so it must be explicitly invalidated.
                *lookup.cursor = VmPageListCursor::default();
                *lookup.owner_offset = offset;
                *lookup.visible_end = max_owner_length + this_offset;
                return;
            }

            // Need to walk up, see if we need to trim the owner length.
            if max_owner_length > (::page::SIZE as u64) {
                // First trim to the parent limit.
                max_owner_length =
                    cmp::min(max_owner_length, c.parent_limit_locked(c_token) - offset);
                if max_owner_length > (::page::SIZE as u64) {
                    // There are three cases to consider for determining the range of the parent
                    // that we can actually see. The cases are considered in order, with each case
                    // also assuming the negation of the condition of all cases above it.
                    //  1. Leaf node using parent content markers - Here the current cursor must be
                    //     valid and be a ParentContent marker, otherwise we would have already
                    //     returned with content and would not be walking up. In this case the
                    //     visible length is the number of contiguous parentContent markers.
                    //  2. The cursor is valid - We know that the current offset does not have
                    //     content, but there is some content later on, and see we must find its
                    //     offset to determine if it limits the visible range or not.
                    //  3. The cursor is invalid - There is no content from here till the end of
                    //     the page list, in which case the visible length extends to the parent
                    //     limit (i.e. what was just calculated in max_owner_length), and we know
                    //     there is no content to look for to trim this length.
                    if c.node_has_parent_content_markers() {
                        let mut new_owner_length: u64 = 0;
                        let _ = cursor.for_every_contiguous(|p| {
                            if p.is_parent_content() && new_owner_length < max_owner_length {
                                new_owner_length += ::page::SIZE as u64;
                                return Status::NEXT;
                            }
                            Status::STOP
                        });
                        // The first slot in the cursor was parent content, so should always have
                        // incremented at least once.
                        debug_assert!(new_owner_length > 0);
                        max_owner_length = cmp::min(new_owner_length, max_owner_length);
                    } else if has_slot {
                        let _ = VmPageList::for_every_page_in_cursor_range(
                            cursor,
                            offset + max_owner_length,
                            |slot, slot_offset| {
                                debug_assert!(!slot.is_empty() && slot_offset >= offset);
                                let new_owner_length = slot_offset - offset;
                                debug_assert!(
                                    new_owner_length > 0 && new_owner_length <= max_owner_length
                                );
                                max_owner_length = new_owner_length;
                                Status::STOP
                            },
                        );
                    }
                }
            }

            offset += c.parent_offset_locked(c_token);
            // Acquire the parent's lock before `cur`'s is released by `move_from`.
            // SAFETY: This search never releases a reference to a parent, and the `PageLookup`
            // it fills in gives its users no safe way to do so (see `LockedPtr::step_to_parent`).
            let parent_init = unsafe { c.parent_lock_init_locked(c_token) };
            ksync::lock!(let parent = parent_init.expect("asserted above"));
            cur.as_mut().move_from(parent);
        }
        let (c, c_token) = cur.locked_or(self, token);
        // SAFETY: `c`'s lock is held (`cur`, or `token` for `self`), so
        // `page_list_locked_ptr_unchecked` returns a non-null, aligned pointer to `c`'s live,
        // initialized `VmPageList`, and nothing writes it or holds a conflicting `&mut` reference
        // during this call. `PageLookup` keeps `cursor` alongside `cur` so that it is not used
        // past the lock hold (see the invariant on `PageLookup`). Nothing conflicts with it: no
        // other access to `c`'s page list is made here, and once the cursor has been handed to the
        // caller in `lookup`, per `# Safety` no node is inserted into or removed from that list,
        // and no slot is written under a reference of the cursor, for as long as the cursor is
        // used (see `page_list_locked_ptr_unchecked` and `VmPageListCursor::new`).
        let cursor = unsafe {
            VmPageList::lookup_mut_cursor_raw(c.page_list_locked_ptr_unchecked(c_token), offset)
        };
        *lookup.cursor = cursor;
        *lookup.owner_offset = offset;
        *lookup.visible_end = max_owner_length + this_offset;
    }

    /// Returns true if a page is not currently committed, and if the offset were to be read from,
    /// it would be read as zero. Requested offset must be page aligned and within range.
    ///
    /// May acquire the lock of each ancestor of `self` in turn, so callers must uphold the
    /// locking rules of [`LockedPtr::acquire_raw`].
    #[inline(never)]
    pub fn page_would_read_zero_locked(
        &self,
        token: &LockToken<'_, VmCowPagesLockClass>,
        page_offset: u64,
    ) -> bool {
        self.assert_canary();

        debug_assert!(::page::is_page_rounded(page_offset as usize));
        debug_assert!(page_offset < self.size_locked(token));
        let page_list = self.page_list_locked(token);
        let slot = page_list.lookup(page_offset);
        if self.node_has_parent_content_markers() {
            if slot.is_some_and(|slot| slot.is_page_or_ref()) {
                return false;
            }
            if !slot.is_some_and(|slot| slot.is_parent_content()) {
                return true;
            }
        }

        if slot.is_some_and(|slot| slot.is_marker()) {
            // This is already considered zero as there's a marker.
            return true;
        }
        if self.page_source_type() == PageSourceType::UserPager
            && (slot.is_some_and(|slot| slot.is_interval_zero())
                || page_list.is_offset_in_zero_interval(page_offset))
        {
            // Pages in zero intervals are supplied as zero by the kernel.
            return true;
        }
        // If we don't have a page or reference here we need to check our parent.
        if !slot.is_some_and(|slot| slot.is_page_or_ref()) {
            // SAFETY: `content.current()` is read once and dropped immediately without mutating
            // any ancestor's page list, and per `# Safety` the ancestor lock-acquisition
            // preconditions hold.
            let content_init = unsafe { self.find_initial_page_content_locked(token, page_offset) };
            ksync::lock!(let content = content_init);
            if content.current().is_none() {
                // Parent doesn't have a page either, so would also read as zero, assuming no page
                // source.
                return !self.is_root_source_user_pager_backed();
            }
        }
        // Content either locally or in our parent, assume it is non-zero and return false.
        false
    }

    /// Similar to `lookup_locked`, but enumerate all readable pages in the hierarchy within the
    /// requested range. The offset passed to the `lookup_fn` is the offset this page is visible at
    /// in this object, even if the page itself is committed in a parent object. The physical
    /// addresses given to the lookup_fn should not be retained in any way unless the range has
    /// also been pinned by the caller.
    /// Ranges of length zero are considered invalid and will return `Err(Status::INVALID_ARGS)`.
    /// The lookup_fn can terminate iteration early by returning `Status::STOP`.
    ///
    /// # Safety-usable invariant
    ///
    /// Each invocation of `lookup_fn(page_offset, pa)`:
    ///
    /// - receives a `page::SIZE`-aligned `page_offset` such that
    ///   `[page_offset, page_offset + page::SIZE)` intersects `range`;
    /// - receives the `page::SIZE`-aligned physical address `pa` of a PMM-managed RAM page that
    ///   is mapped in the kernel physmap and committed in `self` or one of its ancestors, whose
    ///   owning `VmCowPages` lock is held for the whole invocation (so the page cannot be freed or
    ///   moved during it).
    #[inline]
    pub fn lookup_readable_locked<F>(
        &self,
        token: &LockToken<'_, VmCowPagesLockClass>,
        range: VmCowRange,
        mut lookup_fn: F,
    ) -> Result<(), Status>
    where
        F: FnMut(u64, PAddr) -> Status,
    {
        self.assert_canary();
        if range.is_empty() {
            core::hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }

        // verify that the range is within the object
        if !range.is_bounded_by(self.size_locked(token)) {
            core::hint::cold_path();
            return Err(Status::OUT_OF_RANGE);
        }

        let mut current_page_offset = ::page::round_down(range.offset as usize) as u64;
        let end_page_offset = ::page::round_up(range.end() as usize) as u64;

        debug_assert!(!self.is_hidden());

        let mut stopped = false;
        while current_page_offset != end_page_offset {
            // Attempt to process any pages we have first. Skip over anything that's not a page
            // since the lookup_fn only applies to actual pages.
            let status = self.page_list_locked(token).for_every_page_in_range(
                current_page_offset,
                end_page_offset,
                |page_or_marker, offset| {
                    // The offset can advance ahead if we encounter gaps or sparse intervals.
                    if offset != current_page_offset {
                        if !page_or_marker.is_interval_end()
                            && !self.node_has_parent_content_markers()
                        {
                            // There was a gap before this offset and the tree does not use parent
                            // content markers so we must walk up to find the content.
                            return Status::STOP;
                        }
                        // Otherwise, we can advance our cursor to the interval/gap end.
                        current_page_offset = offset;
                    }
                    // Parent content is like a gap and so we need to exit and find the content.
                    if page_or_marker.is_parent_content() {
                        return Status::STOP;
                    }
                    debug_assert!(offset == current_page_offset);
                    current_page_offset = offset + (::page::SIZE as u64);
                    if !page_or_marker.is_page() {
                        return Status::NEXT;
                    }
                    let lookup_status = lookup_fn(offset, page_or_marker.page_as_paddr());
                    stopped = lookup_status == Status::STOP;
                    lookup_status
                },
            );
            status?;
            if stopped {
                return Ok(());
            }

            // Check if we've processed the whole range.
            if current_page_offset == end_page_offset {
                break;
            }

            // See if any of our parents have the content.
            // Note that page intervals are only supported in root VMOs, so if we ended the page
            // list traversal above partway into an interval, we will be able to continue the
            // traversal over the rest of the interval after this call - since we're the root, we
            // will be the owner and the owner length won't be clipped.
            ksync::lock!(let content = self.find_page_content_locked(
                token,
                current_page_offset,
                end_page_offset - current_page_offset,
            ));

            // This should always get filled out.
            debug_assert!(content.visible_end > current_page_offset);
            let owner_length = content.visible_end - current_page_offset;

            // Iterate over any potential content.
            let (owner_cow, owner_token) = content.owner().locked_or(self, token);
            let status = owner_cow.page_list_locked(owner_token).for_every_page_in_range(
                content.owner_offset,
                content.owner_offset + owner_length,
                |page_or_marker, offset| {
                    if !page_or_marker.is_page() {
                        return Status::NEXT;
                    }
                    let lookup_status = lookup_fn(
                        offset - content.owner_offset + current_page_offset,
                        page_or_marker.page_as_paddr(),
                    );
                    stopped = lookup_status == Status::STOP;
                    lookup_status
                },
            );
            status?;
            if stopped {
                return Ok(());
            }

            current_page_offset += owner_length;
        }
        Ok(())
    }

    /// This function merely calls `lookup_readable_locked` with the lock held. Note that there is
    /// no way non-test code can use this function in a correct way due to its internal locking.
    #[inline]
    pub fn debug_lookup_readable<F>(&self, range: VmCowRange, lookup_fn: F) -> Result<(), Status>
    where
        F: FnMut(u64, PAddr) -> Status,
    {
        self.assert_canary();
        #[rustfmt::skip]
        ksync::lock!(let guard = self
            .lock_ref()
            .lock_policy_with::<CriticalMutexOrderedPolicy>(self.lock_order() as usize));
        self.lookup_readable_locked(guard.token(), range, lookup_fn)
    }

    /// See `VmObjectPaged::get_lookup_cursor_locked`. `range` must be page aligned and must not be
    /// empty.
    ///
    /// A method of the cursor may acquire the lock of each ancestor of `self` in turn, so callers
    /// must uphold the locking rules of [`LockedPtr::acquire_raw`] (blockable context, no
    /// spinlocks or active `ChainLockTransaction`, no ancestor locks held, and under lockdep every
    /// held `VmCowPages` lock must have a lock order below that of each ancestor, i.e., `self`'s
    /// lock acquired with `CriticalMutexOrderedPolicy(self.lock_order())`).
    ///
    /// # Safety
    ///
    /// * `token` must be for the lock of `self`.
    /// * `self` must be `LifeCycle::Alive` and must not be a hidden node.
    /// * `range` must be page aligned.
    #[inline]
    pub(in crate::vm) unsafe fn get_lookup_cursor_locked<'a>(
        &'a self,
        token: &'a mut LockToken<'_, VmCowPagesLockClass>,
        range: VmCowRange,
    ) -> impl PinInit<LookupCursor<'a>, Status> {
        let init = move |slot: *mut LookupCursor<'a>| {
            self.assert_canary();
            debug_assert!(!self.is_hidden());
            debug_assert!(!range.is_empty());
            debug_assert!(range.is_page_aligned());
            debug_assert!(self.life_cycle_locked(token) == LifeCycle::Alive);

            if range.offset >= self.size_locked(token)
                || !range.is_bounded_by(self.size_locked(token))
            {
                core::hint::cold_path();
                return Err(Status::OUT_OF_RANGE);
            }

            if let Some(discardable_tracker) = self.discardable_tracker() {
                // This vmo was discarded and has not been locked yet after the discard. Do not
                // return any pages.
                // SAFETY: `token` is the token for the lock of `self`, which owns the tracker.
                if unsafe { discardable_tracker.was_discarded_locked(token) } {
                    core::hint::cold_path();
                    return Err(Status::NOT_FOUND);
                }
            }

            // SAFETY: Per the contract of `pin_init_from_closure`, `slot` is valid, pinned,
            // uninitialized storage for a `LookupCursor`. Per `# Safety` `token` is the caller's
            // token for the lock of `self`, and it is exclusively borrowed for `'a`, so that lock
            // is held for `'a` and the caller cannot use its token while the cursor exists. That
            // leaves the cursor, which alone holds the lock of an owner, and
            // `LookupCursor::token_mut`, whose contract rules out the changes that
            // `LookupCursor::new` forbids. The last clause of its contract (that `self` is
            // `LifeCycle::Alive` and not a hidden node) is the last clause of `# Safety`.
            let Ok(()) = unsafe { LookupCursor::new(self, range).__pinned_init(slot) };
            Ok(())
        };
        // SAFETY: `init` initializes `slot` when it returns `Ok`, and leaves it uninitialized when
        // it returns `Err`.
        unsafe { pin_init_from_closure(init) }
    }

    /// See `VmObjectInterface::lookup_pages`.
    ///
    /// `lookup_fn` is called while the page list of `self` is being traversed and must not modify
    /// it.
    pub fn lookup_locked<F>(
        &self,
        token: &LockToken<'_, VmCowPagesLockClass>,
        range: VmCowRange,
        mut lookup_fn: F,
    ) -> Result<(), Status>
    where
        F: FnMut(u64, PAddr) -> Status,
    {
        self.assert_canary();
        if range.is_empty() {
            core::hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }

        // verify that the range is within the object
        if !range.is_bounded_by(self.size_locked(token)) {
            core::hint::cold_path();
            return Err(Status::OUT_OF_RANGE);
        }

        let start_page_offset = ::page::round_down(range.offset as usize) as u64;
        let end_page_offset = ::page::round_up(range.end() as usize) as u64;

        self.page_list_locked(token).for_every_page_in_range(
            start_page_offset,
            end_page_offset,
            |p, off| {
                if !p.is_page() {
                    // Skip non pages.
                    return Status::NEXT;
                }
                // SAFETY: `p.page()` is a valid `VmPage` in `self`'s page list.
                let pa = unsafe { p.page().paddr() };
                lookup_fn(off, pa)
            },
        )
    }

    /// Allocates a new page and populates it with the data at `parent_paddr`.
    ///
    /// Placed in `lookup.rs` so it shares a codegen unit with all three callers
    /// (`require_owned_page` via inlined `clone_cow_page_locked`/`fork_marker_locked`, and
    /// `target_allocate_copy_page_as_result`), letting LLVM inline per site without cross-CGU
    /// duplication.
    ///
    /// # Safety
    ///
    /// * Any page in `alloc_list` must be a valid `VmPage` in the `ALLOC` state that the caller
    ///   conceptually owns.
    /// * If `parent_paddr != vm_get_zero_page_paddr()`, `parent_paddr` must be a valid
    ///   page-aligned physical RAM address in the physmap that is not concurrently mutated for the
    ///   duration of the copy.
    pub(super) unsafe fn allocate_copy_page(
        &self,
        parent_paddr: PAddr,
        alloc_list: Option<Pin<&mut VmPageDoublyLinkedList>>,
        mut request: Option<&mut AnonymousPageRequest>,
    ) -> Result<VmPagePtr, Status> {
        debug_assert!(request.is_some() || (self.pmm_alloc_flags() & ALLOC_FLAG_CAN_WAIT) == 0);
        debug_assert_matches!(
            self.page_source_type(),
            PageSourceType::Anonymous | PageSourceType::UserPager
        );

        let p_clone = match request
            .as_deref_mut()
            .and_then(AnonymousPageRequest::take_page)
            .or_else(|| alloc_list.and_then(|list| list.pop_front().map(VmPagePtr::new)))
        {
            Some(page) => page,
            None => self.alloc_uninitialized_page(request)?,
        };
        // SAFETY: `p_clone` was taken from `AnonymousPageRequest`, popped from `alloc_list` (per
        // `# Safety`), or returned by `alloc_uninitialized_page`, so the caller conceptually owns
        // it in the `ALLOC` state and it is not in any list.
        unsafe { initialize_vm_page(p_clone) };

        // SAFETY: `p_clone` is a valid allocated page in the physmap.
        let dst_paddr = unsafe { p_clone.as_ref() }.paddr();
        let dst = paddr_to_physmap_mut::<u8>(dst_paddr);
        debug_assert!(!dst.is_null());

        if parent_paddr != vm_get_zero_page_paddr() {
            // Do a direct copy of the two pages.
            let src = paddr_to_physmap_ptr::<u8>(parent_paddr);
            debug_assert!(!src.is_null());
            // SAFETY: `src` and `dst` point to distinct, valid `PAGE_SIZE`-byte physmap pages.
            unsafe {
                ptr::copy_nonoverlapping(src, dst, ::page::SIZE);
            }
        } else {
            // Avoid pointless fetches by directly zeroing `dst`.
            // SAFETY: `dst_paddr` maps to a valid writable `PAGE_SIZE`-byte physmap page.
            unsafe {
                arch_zero_page(paddr_to_physmap(dst_paddr));
            }
        }

        Ok(p_clone)
    }
}
