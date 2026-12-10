// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::*;

/// Lock class of the `lock` of a [`TreeWalkCursorNode`]. It is acquired with `VmCowPages` locks
/// held, never the other way around.
#[derive(Debug, Copy, Clone)]
struct TreeWalkCursorLockClass;

ksync::declare_interned_string!(TREE_WALK_CURSOR_LOCK_STRING_REG, "TreeWalkCursor::lock");

// SAFETY: The linker script defines the `rust_lock_classes` section for
// `LockClassRegistration` entries.
#[unsafe(link_section = "rust_lock_classes")]
#[used]
static TREE_WALK_CURSOR_LOCK_REGISTRATION: ksync::LockClassRegistration =
    ksync::LockClassRegistration::with_flags(
        TREE_WALK_CURSOR_LOCK_STRING_REG,
        <TreeWalkCursorLockClass as LockClass>::FLAGS,
    );

impl LockClass for TreeWalkCursorLockClass {
    const ID: *mut c_void = TREE_WALK_CURSOR_LOCK_REGISTRATION.get();
    const FLAGS: ksync::LockFlags = TrackedCriticalMutex::LOCK_FLAGS;
}

/// Guard holding the `lock` of a [`TreeWalkCursorNode`].
type TreeWalkCursorGuard<'a> = KMutexGuard<'a, TreeWalkCursorLockClass, TrackedCriticalMutex>;

/// Tag for the `root_cursor_list` of a `VmCowPages` (`VmCowPagesState::root_cursor_list`).
// Safety invariant: Private to this module. A `TreeWalkCursorNode::root_node` is linked in at most
// one `root_cursor_list`, that of the root of the cursor, and is only accessed with the lock of
// that `VmCowPages` held.
pub(super) struct RootListTag;

/// Tag for the `cur_cursor_list` of a `VmCowPages` (`VmCowPagesState::cur_cursor_list`).
// Safety invariant: Private to this module. A `TreeWalkCursorNode::cur_node` is linked in at most
// one `cur_cursor_list`, that of the current node of the cursor, and is only accessed with the
// lock of that `VmCowPages` held.
pub(super) struct CurListTag;

/// Unmanaged, shared-only pointer for the entries of the cursor lists of a `VmCowPages`.
///
/// Intentionally does not implement `fbl::MutPtr`, so the lists cannot expose mutable element
/// accessors: a cursor is shared between the thread that owns it and the threads that fix it up.
// Safety invariant: `self.0` points to a live `TreeWalkCursorNode`. It is made from a
// `&TreeWalkCursorNode`: every byte of a node that is written after it is initialized is in an
// `UnsafeCell`, so the node may be modified through it.
#[repr(transparent)]
pub(super) struct UnmanagedCursorPtr(NonNull<TreeWalkCursorNode>);

impl UnmanagedCursorPtr {
    /// Wraps `node` in an `UnmanagedCursorPtr`.
    ///
    /// # Safety
    ///
    /// `node` must stay live for as long as the returned pointer, or a list entry made from it, is
    /// used.
    #[inline]
    unsafe fn from_node(node: &TreeWalkCursorNode) -> Self {
        Self(NonNull::from(node))
    }
}

// SAFETY: `UnmanagedCursorPtr` is a transparent wrapper around `NonNull<TreeWalkCursorNode>` with
// identity `into_raw`/`from_raw` conversions, no lifecycle management (`IS_MANAGED = false`), and
// shared-only `get_ref`.
unsafe impl fbl::PtrTraits for UnmanagedCursorPtr {
    type Target = TreeWalkCursorNode;
    const IS_MANAGED: bool = false;
    #[inline]
    fn into_raw(self) -> *mut TreeWalkCursorNode {
        self.0.as_ptr()
    }
    /// Reconstructs an `UnmanagedCursorPtr` from the pointer to an element of a cursor list.
    ///
    /// # Safety
    ///
    /// `raw` must be non-null and uphold the safety invariant of `UnmanagedCursorPtr`, as a
    /// pointer does that the list got from `into_raw` or cast from the `&TreeWalkCursorNode` of an
    /// element that is in a cursor list, or is being removed from one.
    #[inline]
    unsafe fn from_raw(raw: *mut TreeWalkCursorNode) -> Self {
        // SAFETY: Per `# Safety`, `raw` is non-null.
        Self(unsafe { NonNull::new_unchecked(raw) })
    }
    #[inline]
    fn get_ref(&self) -> &TreeWalkCursorNode {
        // SAFETY: By the safety invariant of `UnmanagedCursorPtr`, `self.0` points to a live
        // `TreeWalkCursorNode`, of which no `&mut` is made while it is in a list.
        unsafe { self.0.as_ref() }
    }
}

/// The list of the cursors whose root is a given `VmCowPages`.
pub(super) type RootCursorList = DoublyLinkedList<UnmanagedCursorPtr, RootListTag>;
/// The list of the cursors that are currently at a given `VmCowPages`.
pub(super) type CurCursorList = DoublyLinkedList<UnmanagedCursorPtr, CurListTag>;

/// Result of [`TreeWalkCursor::update_cur_locked`].
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
enum UpdateResult {
    Invalid,
    Unchanged,
    Moved,
}

/// The part of a [`TreeWalkCursor`] that the cursor lists of the `VmCowPages` link, and that
/// threads other than the one walking the tree fix up when a node the cursor is at, or is rooted
/// at, goes away.
///
/// # Lifetime
///
/// A node lives on the stack of the thread that walks the tree, its owner. Every other thread
/// finds it in a cursor list, with the lock of the `VmCowPages` that has that list held, and
/// takes `lock` before it uses it. The owner does not destroy the node before it has either erased
/// it from both lists itself, or has found, with `lock` held, that another thread erased it.
/// Therefore:
///
/// * A node that is in a cursor list stays live for as long as the lock of the `VmCowPages` that
///   has the list is held and the node is in that list, as it cannot be erased from the list
///   without that lock.
/// * Once a thread other than the owner has erased the node from both lists, the node only stays
///   live until that thread releases `lock`. Such a thread therefore takes the node by pointer,
///   and every `&TreeWalkCursorNode` it makes is last used before it releases `lock`.
///
/// Every field that is written after initialization is in an `UnsafeCell` (the list nodes, the
/// `KCell`s, the atomics and the state of the mutex), so that a `&TreeWalkCursorNode` asserts
/// nothing about what the other threads do to the node.
#[derive(DoublyLinkedListContainable)]
#[pin_data]
pub(super) struct TreeWalkCursorNode {
    /// Node for the `root_cursor_list` of `root`.
    // Safety invariant: See `RootListTag`. It is linked exactly while `root` is `Some`.
    #[pin]
    #[dll_node(tag = RootListTag)]
    root_node: DoublyLinkedListNode<TreeWalkCursorNode>,

    /// Node for the `cur_cursor_list` of `cur`.
    // Safety invariant: See `CurListTag`. It is linked exactly while `cur` is `Some`.
    #[pin]
    #[dll_node(tag = CurListTag)]
    cur_node: DoublyLinkedListNode<TreeWalkCursorNode>,

    /// Modifying any item, such as `root` or `cur`, requires holding the lock of the respective
    /// object, but to support being able to non-racily read the current value we define an
    /// additional `lock`. Reading any value can be performed by holding either `lock`, or the
    /// respective object lock, but both must be held to modify.
    #[pin]
    lock: KMutex<TreeWalkCursorLockClass, TrackedCriticalMutex>,

    /// Tracks the offset that projects offsets from the original root, to the current node. This
    /// is read with either `lock` or the lock of `cur` held, and written with both held. The owner
    /// reads it with only the lock of `cur` held, which it knows it holds through its
    /// `cur_locked`.
    cumulative_parent_offset: KCell<u64, (TreeWalkCursorLockClass, VmCowPagesLockClass)>,

    /// The invariant that we maintain is that if `root` or `cur` is not `None`, then the object
    /// they point to must be in the Alive state, and this cursor must be in the respective cursor
    /// list. Modifying these can only be done when holding the respective object lock, as well as
    /// `lock`.
    // Safety invariant: A `Some` pointer is to a live `VmCowPages`: a `VmCowPages` moves or erases
    // every cursor in its cursor lists, with `lock` held, before its dead transition completes,
    // and it is not destroyed before that.
    root: KCell<Option<NonNull<VmCowPages>>, TreeWalkCursorLockClass>,
    cur: KCell<Option<NonNull<VmCowPages>>, TreeWalkCursorLockClass>,

    /// Set whenever `move_cur_locked` updates `cur`, and cleared once the cursor owner holds its
    /// `cur_locked` for the new node. Used by `next_child` to distinguish `cur` remaining on the
    /// same node from `cur` having been re-homed to an un-visited node while `cur_locked` was
    /// dropped.
    cur_moved: KCell<bool, TreeWalkCursorLockClass>,

    /// Probable depth of `cur` with respect to `root`. As the cow-pages has a fine-grained lock,
    /// there is a chance that a node outside of the lock races and it becomes inaccurate.
    ///
    /// All writes hold `lock`, but the owner reads it in `debug_depth` holding only the lock
    /// of `cur` (which `merge_root_to_child` does not hold), so it must be atomic. All accesses
    /// are `Relaxed`: the value is only ever a hint, and nothing is published through it.
    debug_depth: AtomicI32,

    /// Whether the owner holds the lock of `cur` in its `cur_locked`, for the assertions that the
    /// cursor is only moved while it does not. It is an atomic as the threads that move the cursor
    /// cannot read the `cur_locked` of the owner. The owner clears it before it releases the lock
    /// of `cur`, and sets it with that lock held, and the threads that read it hold that lock, so
    /// `Relaxed` accesses are ordered by the lock.
    #[cfg(debug_assertions)]
    has_cur_locked: AtomicBool,
}

impl TreeWalkCursorNode {
    /// Returns an initializer for the node of a cursor whose root and current node are the
    /// `VmCowPages` that `root_ptr` points to. The node is in no list until
    /// [`TreeWalkCursor::new`] links it.
    #[inline]
    fn new(root_ptr: NonNull<VmCowPages>) -> impl PinInit<Self> {
        pin_init!(Self {
            root_node: DoublyLinkedListNode::new(),
            cur_node: DoublyLinkedListNode::new(),
            lock <- KMutex::init(),
            cumulative_parent_offset: KCell::new(0),
            root: KCell::new(Some(root_ptr)),
            cur: KCell::new(Some(root_ptr)),
            cur_moved: KCell::new(false),
            debug_depth: AtomicI32::new(0),
            #[cfg(debug_assertions)]
            has_cur_locked: AtomicBool::new(true),
        })
    }

    /// Returns an initializer that acquires the `lock` of `cursor` when run. The guard does not
    /// borrow the node: it releases the lock through a pointer, without a reference to the node
    /// held across the release.
    ///
    /// As for [`KMutex::lock`], when the initializer runs the calling thread must be allowed to
    /// block on a mutex and must not already hold the `lock` of `cursor`. Like every safe kernel
    /// mutex acquisition, these are treated as ambient kernel-context invariants rather than
    /// per-call `# Safety` obligations.
    ///
    /// # Safety
    ///
    /// * `cursor` must point to a live node when this is called and until the initialized guard
    ///   releases the lock for the last time. The node may be destroyed, by a thread that acquires
    ///   the lock afterwards and then runs the destructor of the node, as soon as that release is
    ///   published.
    #[inline(always)]
    unsafe fn lock_raw<'a>(
        cursor: NonNull<Self>,
    ) -> impl PinInit<TreeWalkCursorGuard<'a>, Infallible> {
        // SAFETY: Per `# Safety`, `cursor` points to a live node, so the projection to its `lock`
        // is in bounds, and the node, and so the mutex, stays valid until the last release of the
        // guard is published, which is how long the policy of the mutex requires it to (see
        // `CriticalMutexPolicy::release_raw`). Its storage is only reused after the destructor
        // of the node has run that of the mutex. No borrow derived from `'a` outlives the guard.
        // The acquisition preconditions of the policy are the same ambient kernel-context
        // invariants that the safe `KMutex::lock` assumes of its callers.
        unsafe { TreeWalkCursorGuard::from_raw(&raw const (*cursor.as_ptr()).lock) }
    }

    /// Returns the pointer that the `root` and `cur` backlinks of a cursor store for `cow`.
    #[inline]
    fn backlink(cow: &VmCowPages) -> NonNull<VmCowPages> {
        // SAFETY: `as_raw` returns the address of `cow`, which is not null. It gives a pointer to
        // the whole object, rather than one that is derived from the shared reference.
        unsafe { NonNull::new_unchecked(cow.as_raw().cast::<VmCowPages>()) }
    }

    /// Returns the root of the cursor, or `None` if the cursor was erased.
    ///
    /// # Safety
    ///
    /// `token` must be for `self.lock`.
    #[inline]
    unsafe fn root_ptr(
        &self,
        token: &LockToken<'_, TreeWalkCursorLockClass>,
    ) -> Option<NonNull<VmCowPages>> {
        // SAFETY: Per `# Safety`, `token` is for `self.lock`, which guards `root`.
        unsafe { *self.root.get(token) }
    }

    /// Returns the current node of the cursor, or `None` if the cursor was erased.
    ///
    /// # Safety
    ///
    /// `token` must be for `self.lock`.
    #[inline]
    unsafe fn cur_ptr(
        &self,
        token: &LockToken<'_, TreeWalkCursorLockClass>,
    ) -> Option<NonNull<VmCowPages>> {
        // SAFETY: Per `# Safety`, `token` is for `self.lock`, which guards `cur`.
        unsafe { *self.cur.get(token) }
    }

    /// Returns whether `cow` is the root of the cursor.
    ///
    /// # Safety
    ///
    /// `token` must be for `self.lock`.
    #[inline]
    unsafe fn is_root(
        &self,
        token: &LockToken<'_, TreeWalkCursorLockClass>,
        cow: &VmCowPages,
    ) -> bool {
        // SAFETY: Per `# Safety`, `token` is for `self.lock`.
        unsafe { self.root_ptr(token) }.is_some_and(|root| ptr::eq(root.as_ptr(), cow))
    }

    /// Returns whether `cow` is the current node of the cursor.
    ///
    /// # Safety
    ///
    /// `token` must be for `self.lock`.
    #[inline]
    unsafe fn is_cur(
        &self,
        token: &LockToken<'_, TreeWalkCursorLockClass>,
        cow: &VmCowPages,
    ) -> bool {
        // SAFETY: Per `# Safety`, `token` is for `self.lock`.
        unsafe { self.cur_ptr(token) }.is_some_and(|cur| ptr::eq(cur.as_ptr(), cow))
    }

    /// Returns the offset that projects offsets from the root of the cursor to its current node.
    ///
    /// # Safety
    ///
    /// `token` must be for `self.lock`.
    #[inline]
    unsafe fn cumulative_parent_offset_locked(
        &self,
        token: &LockToken<'_, TreeWalkCursorLockClass>,
    ) -> u64 {
        // SAFETY: Per `# Safety`, `token` is for `self.lock`, one of the two locks that guard the
        // offset.
        unsafe { *self.cumulative_parent_offset.get(token) }
    }

    /// Records whether the owner holds the lock of `cur` in its `cur_locked`. The owner calls
    /// this with the lock of `cur` held.
    #[inline(always)]
    fn debug_set_has_cur_locked(
        &self,
        #[cfg_attr(not(debug_assertions), allow(unused_variables))] has_cur_locked: bool,
    ) {
        #[cfg(debug_assertions)]
        self.has_cur_locked.store(has_cur_locked, Ordering::Relaxed);
    }

    /// Asserts that the owner does not hold the lock of `cur` in its `cur_locked`. Must be called
    /// with the lock of `cur` held.
    #[inline(always)]
    fn debug_assert_no_cur_locked(&self) {
        #[cfg(debug_assertions)]
        debug_assert!(!self.has_cur_locked.load(Ordering::Relaxed));
    }

    // These static methods exist to simplify the call sites in VmCowPages. See the description of
    // the per-cursor methods for what these do.
    //
    // A cursor is in a cursor list of a node only while a walk is rooted at that node or is
    // currently at it, so the lists are nearly always empty. Each method therefore only checks,
    // inline in its caller, that there is a cursor to fix up, and leaves the fix-ups to a
    // `#[cold]` out-of-line `*_slow` function.

    /// Calls [`Self::move_to_sibling`] on every cursor that is currently at `cur`.
    ///
    /// Acquires the `lock` of each of those cursors, under the locking rules of
    /// [`Self::lock_raw`].
    ///
    /// # Safety
    ///
    /// * `cur_token` must be for the lock of `cur` and `sibling_token` for the lock of `sibling`.
    /// * `sibling` must be alive, and not `cur`.
    #[inline(always)]
    pub(super) unsafe fn move_all_to_sibling(
        cur: &VmCowPages,
        cur_token: &mut LockToken<'_, VmCowPagesLockClass>,
        sibling: &VmCowPages,
        _sibling_token: &mut LockToken<'_, VmCowPagesLockClass>,
    ) {
        // SAFETY: Per `# Safety`, `cur_token` is for the lock of `cur`.
        if unsafe { cur.has_cur_cursors_locked(cur_token) } {
            // SAFETY: Per `# Safety`, the caller holds the locks of `cur` and `sibling`
            // exclusively with no conflicting borrow live, and `sibling` is alive and not `cur`.
            unsafe { Self::move_all_to_sibling_slow(cur, sibling) };
        }
    }

    /// The body of [`Self::move_all_to_sibling`], for when there is a cursor at `cur`.
    ///
    /// # Safety
    ///
    /// Same as [`Self::move_all_to_sibling`], with the calling thread holding the locks of `cur`
    /// and `sibling` exclusively with no conflicting borrow live.
    #[cold]
    #[inline(never)]
    unsafe fn move_all_to_sibling_slow(cur: &VmCowPages, sibling: &VmCowPages) {
        // SAFETY: Per `# Safety`, the caller holds `cur.lock()` exclusively.
        let mut cur_token = unsafe { LockToken::<VmCowPagesLockClass>::new() };
        // SAFETY: Per `# Safety`, the caller holds `sibling.lock()` (distinct from `cur`)
        // exclusively.
        let mut sibling_token = unsafe { LockToken::<VmCowPagesLockClass>::new() };
        // SAFETY: `cur_token` is for the lock of `cur`.
        while let Some(cursor) = unsafe { cur.first_cur_cursor_locked(&cur_token) } {
            // SAFETY: `cursor` is in the `cur_cursor_list` of `cur`. The other clauses are those
            // of `# Safety`.
            unsafe {
                Self::move_to_sibling(cursor, cur, &mut cur_token, sibling, &mut sibling_token)
            };
        }
    }

    /// Calls [`Self::move_to_sibling_of_parent`] on every cursor that is currently at `cur`.
    ///
    /// The locking rules of [`Self::move_to_next_sibling`] apply, with `parent` as its `start`.
    ///
    /// # Safety
    ///
    /// * `cur_token` must be for the lock of `cur` and `parent_token` for the lock of `parent`.
    /// * `parent` must be alive, and not `cur`.
    #[inline(always)]
    pub(super) unsafe fn move_all_to_sibling_of_parent(
        cur: &VmCowPages,
        cur_token: &mut LockToken<'_, VmCowPagesLockClass>,
        parent: &VmCowPages,
        _parent_token: &mut LockToken<'_, VmCowPagesLockClass>,
    ) {
        // SAFETY: Per `# Safety`, `cur_token` is for the lock of `cur`.
        if unsafe { cur.has_cur_cursors_locked(cur_token) } {
            // SAFETY: Per `# Safety`, the caller holds the locks of `cur` and `parent`
            // exclusively with no conflicting borrow live, and `parent` is alive and not `cur`.
            unsafe { Self::move_all_to_sibling_of_parent_slow(cur, parent) };
        }
    }

    /// The body of [`Self::move_all_to_sibling_of_parent`], for when there is a cursor at `cur`.
    ///
    /// # Safety
    ///
    /// Same as [`Self::move_all_to_sibling_of_parent`], with the calling thread holding the locks
    /// of `cur` and `parent` exclusively with no conflicting borrow live.
    #[cold]
    #[inline(never)]
    unsafe fn move_all_to_sibling_of_parent_slow(cur: &VmCowPages, parent: &VmCowPages) {
        // SAFETY: Per `# Safety`, the caller holds `cur.lock()` exclusively.
        let mut cur_token = unsafe { LockToken::<VmCowPagesLockClass>::new() };
        // SAFETY: Per `# Safety`, the caller holds `parent.lock()` (distinct from `cur`)
        // exclusively.
        let mut parent_token = unsafe { LockToken::<VmCowPagesLockClass>::new() };
        // SAFETY: `cur_token` is for the lock of `cur`.
        while let Some(cursor) = unsafe { cur.first_cur_cursor_locked(&cur_token) } {
            // SAFETY: `cursor` is in the `cur_cursor_list` of `cur`. The other clauses are those
            // of `# Safety`.
            unsafe {
                Self::move_to_sibling_of_parent(
                    cursor,
                    cur,
                    &mut cur_token,
                    parent,
                    &mut parent_token,
                )
            };
        }
    }

    /// Calls [`Self::erase`] on every cursor whose root is `leaf`.
    ///
    /// Acquires the `lock` of each of those cursors, under the locking rules of
    /// [`Self::lock_raw`].
    ///
    /// # Safety
    ///
    /// * `leaf_token` must be for the lock of `leaf`.
    /// * Every cursor whose root is `leaf` must currently be at `leaf`, which is the case when
    ///   `leaf` has no children.
    #[inline(always)]
    pub(super) unsafe fn erase_all(
        leaf: &VmCowPages,
        leaf_token: &mut LockToken<'_, VmCowPagesLockClass>,
    ) {
        // SAFETY: Per `# Safety`, `leaf_token` is for the lock of `leaf`.
        if unsafe { leaf.has_root_cursors_locked(leaf_token) } {
            // SAFETY: Per `# Safety`, the caller holds `leaf.lock()` exclusively with no
            // conflicting borrow live, and every cursor whose root is `leaf` is at `leaf`.
            unsafe { Self::erase_all_slow(leaf) };
        }
    }

    /// The body of [`Self::erase_all`], for when there is a cursor whose root is `leaf`.
    ///
    /// # Safety
    ///
    /// Same as [`Self::erase_all`], with the calling thread holding `leaf.lock()` exclusively with
    /// no conflicting borrow live.
    #[cold]
    #[inline(never)]
    unsafe fn erase_all_slow(leaf: &VmCowPages) {
        // SAFETY: Per `# Safety`, the caller holds `leaf.lock()` exclusively.
        let mut leaf_token = unsafe { LockToken::<VmCowPagesLockClass>::new() };
        // SAFETY: `leaf_token` is for the lock of `leaf`.
        while let Some(cursor) = unsafe { leaf.first_root_cursor_locked(&leaf_token) } {
            // SAFETY: `cursor` is in the `root_cursor_list` of `leaf`. The other clauses are those
            // of `# Safety`.
            unsafe { Self::erase(cursor, leaf, &mut leaf_token) };
        }
    }

    /// Calls [`Self::merge_root_to_child`] on every cursor whose root is `cur`, and then
    /// [`Self::merge_to_child`] on every cursor that is currently at `cur`.
    ///
    /// Acquires the `lock` of each of those cursors, under the locking rules of
    /// [`Self::lock_raw`].
    ///
    /// # Safety
    ///
    /// * `cur_token` must be for the lock of `cur` and `child_token` for the lock of `child`.
    /// * `child` must be alive, and not `cur`.
    #[inline]
    pub(super) unsafe fn merge_all_to_child(
        cur: &VmCowPages,
        cur_token: &mut LockToken<'_, VmCowPagesLockClass>,
        child: &VmCowPages,
        child_token: &mut LockToken<'_, VmCowPagesLockClass>,
    ) {
        // SAFETY: Per `# Safety`, `cur_token` is for the lock of `cur`.
        let has_root_cursor = unsafe { cur.has_root_cursors_locked(cur_token) };
        // SAFETY: Per `# Safety`, `cur_token` is for the lock of `cur`.
        let has_cur_cursor = unsafe { cur.has_cur_cursors_locked(cur_token) };
        if has_root_cursor || has_cur_cursor {
            // SAFETY: The clauses are those of `# Safety`.
            unsafe { Self::merge_all_to_child_slow(cur, cur_token, child, child_token) };
        }
    }

    /// The body of [`Self::merge_all_to_child`], for when there is a cursor whose root is `cur`
    /// or that is at `cur`.
    ///
    /// # Safety
    ///
    /// Same as [`Self::merge_all_to_child`].
    #[cold]
    #[inline(never)]
    unsafe fn merge_all_to_child_slow(
        cur: &VmCowPages,
        cur_token: &mut LockToken<'_, VmCowPagesLockClass>,
        child: &VmCowPages,
        child_token: &mut LockToken<'_, VmCowPagesLockClass>,
    ) {
        // SAFETY: Per `# Safety`, `cur_token` is for the lock of `cur`.
        while let Some(cursor) = unsafe { cur.first_root_cursor_locked(cur_token) } {
            // SAFETY: `cursor` is in the `root_cursor_list` of `cur`. The other clauses are those
            // of `# Safety`.
            unsafe { Self::merge_root_to_child(cursor, cur, cur_token, child, child_token) };
        }
        // SAFETY: Per `# Safety`, `cur_token` is for the lock of `cur`.
        while let Some(cursor) = unsafe { cur.first_cur_cursor_locked(cur_token) } {
            // SAFETY: `cursor` is in the `cur_cursor_list` of `cur`. The other clauses are those
            // of `# Safety`.
            unsafe { Self::merge_to_child(cursor, cur, cur_token, child, child_token) };
        }
    }

    /// Inform the cursor that its current node is going away, and it should re-home to its
    /// sibling.
    ///
    /// Acquires the `lock` of the cursor, under the locking rules of [`Self::lock_raw`].
    ///
    /// # Safety
    ///
    /// * `cursor` must be in the `cur_cursor_list` of `cur`.
    /// * `cur_token` must be for the lock of `cur` and `sibling_token` for the lock of `sibling`.
    /// * `sibling` must be alive, and not `cur`.
    unsafe fn move_to_sibling(
        cursor: NonNull<Self>,
        cur: &VmCowPages,
        cur_token: &mut LockToken<'_, VmCowPagesLockClass>,
        sibling: &VmCowPages,
        sibling_token: &mut LockToken<'_, VmCowPagesLockClass>,
    ) {
        // A `lock` is not held while the cursor lists are walked.
        // SAFETY: Per `# Safety`, `cursor` is in the `cur_cursor_list` of `cur`, whose lock this
        // thread holds, so the node is live at least until this thread erases it from that list.
        // If it does, the node stays live until the guard releases the lock.
        ksync::lock!(let guard = unsafe { Self::lock_raw(cursor) });
        let cursor_token = guard.as_mut().token_mut();
        // SAFETY: The node is live while `guard` holds its lock, per above, and `node` is not used
        // after `guard` releases it.
        let node = unsafe { cursor.as_ref() };
        debug_assert!(cur.parent_locked(cur_token).is_some_and(|parent| {
            sibling.parent_locked(sibling_token).is_some_and(|p| ptr::eq(p, parent))
        }));
        // SAFETY: `cursor_token` is for `node.lock`, and per `# Safety` `cur_token` and
        // `sibling_token` are for the locks of `cur` and `sibling` (`sibling` is alive and not
        // `cur`). `cur` is the current node of the cursor, as the cursor is in its
        // `cur_cursor_list`. If `cur` is the root of the cursor, the cursor is also in its
        // `root_cursor_list`.
        unsafe {
            // If current was the root, then do not move to the sibling, as that would be outside
            // our iteration tree, erase instead.
            if node.is_root(cursor_token, cur) {
                node.erase_same_locked(cursor_token, cur, cur_token);
            } else {
                let new_offset = debug_checked_sub(
                    node.cumulative_parent_offset_locked(cursor_token),
                    cur.parent_offset_locked(cur_token),
                ) + sibling.parent_offset_locked(sibling_token);
                let depth = node.debug_depth.load(Ordering::Relaxed);
                node.move_cur_locked(
                    cursor_token,
                    (cur, cur_token),
                    (sibling, sibling_token),
                    new_offset,
                    depth,
                );
            }
        }
    }

    /// Inform the cursor that the root node is going away. Since a node can only be removed if it
    /// has no children, this implies that the cursor is still at the root, and so the entire
    /// cursor should be removed.
    ///
    /// Acquires the `lock` of the cursor, under the locking rules of [`Self::lock_raw`].
    ///
    /// # Safety
    ///
    /// * `cursor` must be in the `root_cursor_list` and in the `cur_cursor_list` of `root`.
    /// * `root_token` must be for the lock of `root`.
    unsafe fn erase(
        cursor: NonNull<Self>,
        root: &VmCowPages,
        root_token: &mut LockToken<'_, VmCowPagesLockClass>,
    ) {
        debug_assert!(root.children_list_len_locked(root_token) == 0);
        // A `lock` is not held while the cursor lists are walked.
        // SAFETY: Per `# Safety`, `cursor` is in the cursor lists of `root`, whose lock this
        // thread holds, so the node is live until this thread erases it from them. From then on
        // it stays live until the guard releases the lock.
        ksync::lock!(let guard = unsafe { Self::lock_raw(cursor) });
        // SAFETY: The node is live while `guard` holds its lock, per above, and `node` is not used
        // after `guard` releases it.
        let node = unsafe { cursor.as_ref() };
        // SAFETY: `guard` holds `node.lock`, and per `# Safety` `root_token` is for the lock of
        // `root`, which is the root and the current node of the cursor, as the cursor is in both
        // of its cursor lists.
        unsafe { node.erase_same_locked(guard.as_mut().token_mut(), root, root_token) };
    }

    /// Inform the cursor that the root node is being merged into the child, and the cursor should
    /// be moved.
    ///
    /// Acquires the `lock` of the cursor, under the locking rules of [`Self::lock_raw`].
    ///
    /// # Safety
    ///
    /// * `cursor` must be in the `root_cursor_list` of `root`.
    /// * `root_token` must be for the lock of `root` and `child_token` for the lock of `child`.
    /// * `child` must be alive, and not `root`.
    unsafe fn merge_root_to_child(
        cursor: NonNull<Self>,
        root: &VmCowPages,
        root_token: &mut LockToken<'_, VmCowPagesLockClass>,
        child: &VmCowPages,
        child_token: &mut LockToken<'_, VmCowPagesLockClass>,
    ) {
        // A `lock` is not held while the cursor lists are walked.
        // SAFETY: Per `# Safety`, `cursor` is in the `root_cursor_list` of `root`, whose lock this
        // thread holds, and this function moves it to that of `child`, whose lock this thread
        // also holds, so the node is live for the whole call.
        ksync::lock!(let guard = unsafe { Self::lock_raw(cursor) });
        // SAFETY: The node is live for the whole call, per above.
        let node = unsafe { cursor.as_ref() };
        // SAFETY: `guard` holds `node.lock`.
        debug_assert!(unsafe { node.is_root(guard.token(), root) });
        debug_assert!(child.parent_locked(child_token).is_some_and(|p| ptr::eq(p, root)));
        // SAFETY: `cursor_token` is for `node.lock`, and per `# Safety` `root_token` and
        // `child_token` are for the locks of `root` and `child` (`child` is alive and not `root`).
        // Where the cursor is moved, `root` is its current node, and so it is in the
        // `cur_cursor_list` of `root`.
        unsafe {
            let cursor_token = guard.as_mut().token_mut();
            // If the cursor was still pointing at the root then also move it. Although this would
            // get updated by a separate call to merge_to_child anyway, it's preferable to maintain
            // the invariant.
            if node.is_cur(cursor_token, root) {
                let new_offset = node.cumulative_parent_offset_locked(cursor_token)
                    + child.parent_offset_locked(child_token);
                let depth = node.debug_depth.load(Ordering::Relaxed);
                node.move_cur_locked(
                    cursor_token,
                    (root, root_token),
                    (child, child_token),
                    new_offset,
                    depth,
                );
            } else {
                node.debug_depth.fetch_sub(1, Ordering::Relaxed);
            }
        }
        // SAFETY: Per `# Safety`, `root_token` is for the lock of `root`.
        let root_list = unsafe { root.root_cursor_list_locked_mut(root_token) };
        // SAFETY: Per `# Safety`, the cursor is in this list.
        let erased = unsafe { root_list.erase(node) };
        debug_assert!(erased.is_some());
        // SAFETY: Per `# Safety`, `child` is alive, so it erases or moves the cursor, which
        // unlinks it from this list, before it completes its dead transition, and `node` is not
        // destroyed before it is erased (see `TreeWalkCursorNode`). The entry made from this
        // pointer is therefore not used after either of the two is destroyed.
        let node_ptr = unsafe { UnmanagedCursorPtr::from_node(node) };
        // SAFETY: Per `# Safety`, `child_token` is for the lock of `child`.
        let child_list = unsafe { child.root_cursor_list_locked_mut(child_token) };
        // SAFETY: `node` is live and was just erased from the only `root_cursor_list` it was in.
        // Its `root_node` links are guarded by the lock of `root` until here, and by the lock of
        // `child` from here on, both of which this thread holds. The list has no mutable element
        // accessors (`UnmanagedCursorPtr`).
        unsafe { child_list.push_back_raw(node_ptr) };
        // SAFETY: `guard` holds `node.lock`, which guards `root`.
        *unsafe { node.root.get_mut(guard.as_mut().token_mut()) } = Some(Self::backlink(child));
    }

    /// Inform the cursor that the current node is merging with its child.
    ///
    /// Acquires the `lock` of the cursor, under the locking rules of [`Self::lock_raw`].
    ///
    /// # Safety
    ///
    /// * `cursor` must be in the `cur_cursor_list` of `cur`.
    /// * `cur_token` must be for the lock of `cur` and `child_token` for the lock of `child`.
    /// * `child` must be alive, and not `cur`.
    unsafe fn merge_to_child(
        cursor: NonNull<Self>,
        cur: &VmCowPages,
        cur_token: &mut LockToken<'_, VmCowPagesLockClass>,
        child: &VmCowPages,
        child_token: &mut LockToken<'_, VmCowPagesLockClass>,
    ) {
        // A `lock` is not held while the cursor lists are walked.
        // SAFETY: Per `# Safety`, `cursor` is in the `cur_cursor_list` of `cur`, whose lock this
        // thread holds, and this function moves it to that of `child`, whose lock this thread
        // also holds, so the node is live for the whole call.
        ksync::lock!(let guard = unsafe { Self::lock_raw(cursor) });
        let cursor_token = guard.as_mut().token_mut();
        // SAFETY: The node is live for the whole call, per above.
        let node = unsafe { cursor.as_ref() };
        debug_assert!(child.parent_locked(child_token).is_some_and(|p| ptr::eq(p, cur)));

        // SAFETY: `cursor_token` is for `node.lock`, which `guard` holds. All cursors rooted at
        // `cur` were moved by `merge_root_to_child` before `merge_to_child` runs.
        debug_assert!(unsafe { !node.is_root(cursor_token, cur) });
        let new_depth = node.debug_depth.load(Ordering::Relaxed).wrapping_sub(1);

        // SAFETY: `cursor_token` is for `node.lock`, and per `# Safety` `cur_token` and
        // `child_token` are for the locks of `cur` and `child` (`child` is alive and not `cur`).
        // `cur` is the current node of the cursor, as the cursor is in its `cur_cursor_list`.
        unsafe {
            let new_offset = node.cumulative_parent_offset_locked(cursor_token)
                + child.parent_offset_locked(child_token);
            node.move_cur_locked(
                cursor_token,
                (cur, cur_token),
                (child, child_token),
                new_offset,
                new_depth,
            );
        }
    }

    /// Inform the cursor that both the current node and its parent are going away and the cursor
    /// should be moved to the next available sibling of the parent, assuming that is still within
    /// the subtree to be walked.
    ///
    /// This method will logically end up at the same final node as just `move_to_next_sibling`,
    /// and it is specialized not for performance, but rather for the scenario where the lock of
    /// `parent` is already held, and hence directly using `move_to_next_sibling` would cause a
    /// double lock acquisition.
    ///
    /// The locking rules of [`Self::move_to_next_sibling`] apply, with `parent` as its `start`.
    ///
    /// # Safety
    ///
    /// * `cursor` must be in the `cur_cursor_list` of `cur`.
    /// * `cur_token` must be for the lock of `cur` and `parent_token` for the lock of `parent`.
    /// * `parent` must be alive, and not `cur`.
    unsafe fn move_to_sibling_of_parent(
        cursor: NonNull<Self>,
        cur: &VmCowPages,
        cur_token: &mut LockToken<'_, VmCowPagesLockClass>,
        parent: &VmCowPages,
        parent_token: &mut LockToken<'_, VmCowPagesLockClass>,
    ) {
        debug_assert!(cur.parent_locked(cur_token).is_some_and(|p| ptr::eq(p, parent)));
        // Not trying to be efficient, as this method is only used for cleaning up when racing
        // deletion with a cursor traversal, so just move the cursor to the parent, then move to
        // the sibling.
        //
        // The block that holds the `lock` of the cursor has one exit, and its value says whether
        // to go on to the sibling. A `return` in the block would be a second exit from it, with a
        // second copy of the code that releases the lock, which is inlined.
        let moved = {
            // A `lock` is not held while the cursor lists are walked.
            // SAFETY: Per `# Safety`, `cursor` is in the `cur_cursor_list` of `cur`, whose lock
            // this thread holds, so the node is live at least until this thread erases it from
            // that list. If it does, the node stays live until the guard releases the lock.
            ksync::lock!(let guard = unsafe { Self::lock_raw(cursor) });
            let cursor_token = guard.as_mut().token_mut();
            // SAFETY: The node is live while `guard` holds its lock, per above, and `node` is not
            // used after `guard` releases it.
            let node = unsafe { cursor.as_ref() };
            // SAFETY: `cursor_token` is for `node.lock`, and per `# Safety` `cur_token` and
            // `parent_token` are for the locks of `cur` and `parent` (`parent` is alive and not
            // `cur`). `cur` is the current node of the cursor, as the cursor is in its
            // `cur_cursor_list`. The cursor is in the `root_cursor_list` of whichever of the two
            // is its root.
            unsafe {
                if node.is_root(cursor_token, cur) {
                    node.erase_same_locked(cursor_token, cur, cur_token);
                    false
                } else if node.is_root(cursor_token, parent) {
                    node.erase_distinct_locked(cursor_token, cur, cur_token, parent, parent_token);
                    false
                } else {
                    let new_offset = debug_checked_sub(
                        node.cumulative_parent_offset_locked(cursor_token),
                        cur.parent_offset_locked(cur_token),
                    );
                    let new_depth = node.debug_depth.load(Ordering::Relaxed).wrapping_sub(1);
                    node.move_cur_locked(
                        cursor_token,
                        (cur, cur_token),
                        (parent, parent_token),
                        new_offset,
                        new_depth,
                    );
                    true
                }
            }
        };
        if moved {
            // SAFETY: The cursor was just moved to the `cur_cursor_list` of `parent`, and per
            // `# Safety` `parent_token` is for the lock of `parent`.
            unsafe { Self::move_to_next_sibling(cursor, parent, parent_token) };
        }
    }

    /// Helper for moving `cur` to the next sibling. The `start` location, which must be equal to
    /// `cur` and held locked externally, must be passed in. This allows the `cur_locked` of the
    /// owner to be set by its caller without having to release its lock.
    ///
    /// Walking the next sibling involves walking both 'up' and 'right' until we either find a node
    /// or we encounter `root` and terminate.
    ///
    /// The owner of the cursor must not hold the lock of `start` as its `cur_locked` (see
    /// [`TreeWalkCursor::next_sibling`] for how the owner itself calls this).
    ///
    /// This acquires the locks of ancestors of `start` below the root of the cursor, and of their
    /// right siblings, as well as the `lock` of the cursor. The thread must be allowed to block on
    /// a mutex, must hold none of those locks, and, under lockdep, every `VmCowPages` lock it
    /// holds must have a lock order of at most that of `start`. As for
    /// [`LockedPtr::acquire_raw`] and [`Self::lock_raw`], these are locking rules rather than
    /// `# Safety` obligations.
    ///
    /// # Safety
    ///
    /// * `cursor` must be in the `cur_cursor_list` of `start`.
    /// * `start_token` must be for the lock of `start`.
    #[inline(always)]
    unsafe fn move_to_next_sibling(
        cursor: NonNull<Self>,
        start: &VmCowPages,
        _start_token: &mut LockToken<'_, VmCowPagesLockClass>,
    ) {
        // SAFETY: Forwarded from `# Safety`; `_start_token` witnesses an exclusive hold on the
        // lock of `start`. Dropping the zero-sized token before the out-of-line call keeps callers'
        // `GuardSlot`s from spilling onto SafeStack.
        unsafe { Self::move_to_next_sibling_impl(cursor, start) };
    }

    /// Outlined body of [`Self::move_to_next_sibling`], with the same locking rules.
    ///
    /// # Safety
    ///
    /// Same as [`Self::move_to_next_sibling`], with the calling thread holding the lock of `start`
    /// exclusively with no conflicting borrow of its locked state live.
    #[inline(never)]
    unsafe fn move_to_next_sibling_impl(cursor: NonNull<Self>, start: &VmCowPages) {
        // SAFETY: Per `# Safety`, the calling thread holds the lock of `start` exclusively.
        let mut start_token = unsafe { LockToken::<VmCowPagesLockClass>::new() };
        // Each block below that holds a lock has one exit, and a value that says how the walk
        // continues (`offset`, `step`, `moved`), rather than a `return` or `continue` inside it.
        // An exit from inside a block would need its own copy of the code that releases what the
        // block holds (the locks and the `RefPtr` of the sibling), all of which is inlined.
        let offset = {
            // Per the locking rules, this thread does not hold the `lock` of the cursor.
            // SAFETY: Per `# Safety`, `cursor` is in the `cur_cursor_list` of `start`, whose lock
            // this thread holds, so the node is live at least until this thread erases it from
            // that list. If it does, the node stays live until the guard releases the lock.
            ksync::lock!(let guard = unsafe { Self::lock_raw(cursor) });
            let cursor_token = guard.as_mut().token_mut();
            // SAFETY: The node is live while `guard` holds its lock, per above, and `node` is not
            // used after `guard` releases it.
            let node = unsafe { cursor.as_ref() };
            node.debug_assert_no_cur_locked();
            // SAFETY: `cursor_token` is for `node.lock`, and `start_token` is for the lock of
            // `start`. `start` is the current node of the cursor, as the cursor is in its
            // `cur_cursor_list`. If `start` is also the root of the cursor, the cursor is in its
            // `root_cursor_list` as well.
            unsafe {
                debug_assert!(node.is_cur(cursor_token, start));
                // The later loop wants to assume that we have a parent (in order to be finding a
                // sibling), which could be false if we are presently at the root and there is
                // otherwise no parent.
                if node.is_root(cursor_token, start) {
                    node.erase_same_locked(cursor_token, start, &mut start_token);
                    None
                } else {
                    // As we hold the lock to cur, the offset cannot change, so we can cache it
                    // outside the lock.
                    Some(node.cumulative_parent_offset_locked(cursor_token))
                }
            }
        };
        let Some(mut offset) = offset else {
            return;
        };
        ksync::lock!(let cur = LockedPtr::empty());
        let mut climbs: i32 = 0;
        loop {
            /// What a step of the walk towards the next sibling found.
            enum Step {
                /// The node that the walk is at has this right sibling.
                Sibling(RefPtr<VmCowPages>),
                /// The node that the walk is at has no right sibling, and the walk moved to its
                /// parent.
                Parent,
                /// The walk reached the root of the cursor, and the cursor was erased.
                Erased,
            }

            let step = {
                // Acquire the parent lock and check for a sibling. If we aren't at the root then,
                // by definition, we are in a subtree and must have a parent.
                let (cur_cow, cur_tok) = cur.locked_or(start, &start_token);
                // For the locking rules of the acquisition: `cur_cow` is `start` or one of its
                // ancestors below the root of the cursor, so its parent is an ancestor of `start`,
                // whose lock this thread does not hold. A parent has a higher lock order than its
                // children, so every lock this thread holds has a lower one.
                // SAFETY: This function never releases a reference to a parent.
                let parent = unsafe { cur_cow.parent_lock_init_locked(cur_tok) }
                    .expect("a node below the root of a cursor has a parent");
                ksync::lock!(let parent = parent);
                let (parent_cow, parent_token) = parent.as_mut().locked_mut();
                // SAFETY: `parent_token` is for the lock of `parent_cow`, which is the parent of
                // `cur_cow`: `cur_cow` cannot change parent while its lock is held, so it is in
                // the child list of `parent_cow`.
                let next_sibling = unsafe { parent_cow.next_sibling_locked(parent_token, cur_cow) };
                match next_sibling {
                    Some(next_sibling) => {
                        // Make a ref to the sibling, we have to drop the parent lock before
                        // acquiring the sibling lock.
                        // SAFETY: `next_sibling` is in the child list of `parent_cow`, whose lock
                        // is held, so it is live for the duration of the call. It is a
                        // `VmCowPages`, a reference-counted object that `VmCowPages::recycle`
                        // frees.
                        let sibling_ref =
                            unsafe { RefPtr::make_ref_ptr_upgrade_from_raw(next_sibling.as_ptr()) };
                        Step::Sibling(
                            sibling_ref.expect("a child in the child list of its parent is live"),
                        )
                    }
                    None => {
                        // If no sibling then walk up to the parent, ensuring we do not walk past
                        // the root. Scope `guard` so `node.lock` is dropped before `cur.move_from`
                        // releases `cur`'s VMO lock.
                        let erased = {
                            // Per the locking rules, this thread does not hold the `lock` of the
                            // cursor.
                            // SAFETY: The cursor is still in the `cur_cursor_list` of `start`,
                            // whose lock this thread holds, so the node is live at least until this
                            // thread erases it from that list. If it does, the node stays live
                            // until the guard releases the lock.
                            ksync::lock!(let guard = unsafe { Self::lock_raw(cursor) });
                            let cursor_token = guard.as_mut().token_mut();
                            // SAFETY: The node is live while `guard` holds its lock, per above, and
                            // `node` is not used after `guard` releases it.
                            let node = unsafe { cursor.as_ref() };
                            // SAFETY: `cursor_token` is for `node.lock`, `start_token` is for the
                            // lock of `start`, and `parent_token` is for the lock of `parent_cow`.
                            // `start` is the current node of the cursor, as the cursor is in its
                            // `cur_cursor_list`, and the cursor is in the `root_cursor_list` of
                            // whichever of the two is its root.
                            unsafe {
                                // Although we checked this previously, the root can get moved into
                                // its child, and so we must re-check.
                                if node.is_root(cursor_token, start) {
                                    node.erase_same_locked(cursor_token, start, &mut start_token);
                                    true
                                } else if node.is_root(cursor_token, parent_cow) {
                                    node.erase_distinct_locked(
                                        cursor_token,
                                        start,
                                        &mut start_token,
                                        parent_cow,
                                        parent_token,
                                    );
                                    true
                                } else {
                                    false
                                }
                            }
                        };
                        if erased {
                            Step::Erased
                        } else {
                            let (cur_cow, cur_tok) = cur.locked_or(start, &start_token);
                            offset =
                                debug_checked_sub(offset, cur_cow.parent_offset_locked(cur_tok));
                            cur.as_mut().move_from(parent.as_mut());
                            Step::Parent
                        }
                    }
                }
            };
            let sibling_ref = match step {
                Step::Sibling(sibling_ref) => sibling_ref,
                Step::Parent => {
                    climbs = climbs.wrapping_add(1);
                    continue;
                }
                Step::Erased => break,
            };

            let moved = {
                let order = cur.locked_or(start, &start_token).0.lock_order() + 1;
                ksync::lock!(let sibling = LockedPtr::with_order(&sibling_ref, order));
                let (sibling_cow, sibling_token) = sibling.as_mut().locked_mut();
                // If the sibling is still from the same parent then no race occurred and sibling
                // must still be alive.
                let (cur_cow, cur_tok) = cur.locked_or(start, &start_token);
                let sibling_parent = sibling_cow.parent_locked(sibling_token).map(ptr::from_ref);
                if sibling_parent == cur_cow.parent_locked(cur_tok).map(ptr::from_ref) {
                    let new_offset =
                        debug_checked_sub(offset, cur_cow.parent_offset_locked(cur_tok))
                            + sibling_cow.parent_offset_locked(sibling_token);
                    // Per the locking rules, this thread does not hold the `lock` of the cursor.
                    // SAFETY: The cursor is still in the `cur_cursor_list` of `start`, whose lock
                    // this thread holds, and it is moved to that of `sibling_cow`, whose lock this
                    // thread holds until after the guard has released the lock, so the node is
                    // live while the guard holds it.
                    ksync::lock!(let guard = unsafe { Self::lock_raw(cursor) });
                    let cursor_token = guard.as_mut().token_mut();
                    // SAFETY: The node is live while `guard` holds its lock, per above.
                    let node = unsafe { cursor.as_ref() };
                    // SAFETY: `cursor_token` is for `node.lock`, `start_token` is for the lock of
                    // `start`, and `sibling_token` is for the lock of `sibling_cow`. `start` is
                    // the current node of the cursor, as the cursor is in its `cur_cursor_list`,
                    // and `sibling_cow` is not `start` and is alive: it is in the child list that
                    // `start`, or the ancestor of `start` that the walk is at, is in, and a node
                    // leaves the child list of its parent in its dead transition.
                    unsafe {
                        debug_assert!(node.is_cur(cursor_token, start));
                        let depth = node.debug_depth.load(Ordering::Relaxed).wrapping_sub(climbs);
                        node.move_cur_locked(
                            cursor_token,
                            (start, &mut start_token),
                            (sibling_cow, sibling_token),
                            new_offset,
                            depth,
                        );
                    }
                    true
                } else {
                    // Raced with a modification, need to go around again and see what the state of
                    // the tree is now and try again. The only way our siblings parent could have
                    // changed is if it got deleted, and since new siblings will be placed at the
                    // head of the list (where as we are iterating towards the tail), the number of
                    // times we can race is strictly bounded.
                    false
                }
            };
            drop(sibling_ref);
            if moved {
                break;
            }
        }
    }

    /// Erase the cursor, removing all the backlinks, when its current node is also its root.
    ///
    /// # Safety
    ///
    /// * `_cursor_token` must be for `self.lock` and `_cow_token` for the lock of `cow`.
    /// * `cow` must be the root and the current node of the cursor.
    #[inline(always)]
    unsafe fn erase_same_locked(
        &self,
        _cursor_token: &mut LockToken<'_, TreeWalkCursorLockClass>,
        cow: &VmCowPages,
        _cow_token: &mut LockToken<'_, VmCowPagesLockClass>,
    ) {
        // SAFETY: Forwarded from `# Safety`; `_cursor_token` and `_cow_token` witness exclusive
        // holds on `self.lock` and `cow.lock()`. Dropping the zero-sized tokens before the
        // out-of-line call keeps callers' lock guards from spilling onto SafeStack.
        unsafe { self.erase_locked_impl(cow, cow) };
    }

    /// Erase the cursor, removing all the backlinks, when its current node is not its root.
    ///
    /// # Safety
    ///
    /// * `_cursor_token` must be for `self.lock`, `_cur_token` for the lock of `cur`, and
    ///   `_root_token` for the lock of `root`.
    /// * `cur` must be the current node of the cursor and `root` its root, and they must not be
    ///   the same node.
    #[inline(always)]
    unsafe fn erase_distinct_locked(
        &self,
        _cursor_token: &mut LockToken<'_, TreeWalkCursorLockClass>,
        cur: &VmCowPages,
        _cur_token: &mut LockToken<'_, VmCowPagesLockClass>,
        root: &VmCowPages,
        _root_token: &mut LockToken<'_, VmCowPagesLockClass>,
    ) {
        debug_assert!(!ptr::eq(cur, root));
        // SAFETY: Forwarded from `# Safety`; `_cursor_token`, `_cur_token`, and `_root_token`
        // witness exclusive holds on `self.lock`, `cur.lock()`, and `root.lock()`.
        unsafe { self.erase_locked_impl(cur, root) };
    }

    /// Outlined body shared by [`Self::erase_same_locked`] and [`Self::erase_distinct_locked`].
    ///
    /// # Safety
    ///
    /// * The calling thread must hold `self.lock`, the lock of `cur`, and the lock of `root`
    ///   exclusively with no conflicting borrow of their locked state live.
    /// * `cur` must be the current node of the cursor and `root` its root (`cur` and `root` may
    ///   be the same node).
    // Kept out of line (`#[inline(never)]`) without `#[cold]`: marking this `#[cold]` causes
    // LLVM to lower the inline threshold in `move_to_next_sibling_impl` and emit out-of-line
    // `GuardSlot` drop glue on the sibling-step path.
    #[inline(never)]
    unsafe fn erase_locked_impl(&self, cur: &VmCowPages, root: &VmCowPages) {
        // SAFETY: Per `# Safety`, the calling thread holds `self.lock` exclusively with no
        // conflicting borrow live.
        let mut cursor_token = unsafe { LockToken::<TreeWalkCursorLockClass>::new() };
        // SAFETY: `cursor_token` is for `self.lock`.
        debug_assert!(unsafe { self.is_cur(&cursor_token, cur) });
        // SAFETY: `cursor_token` is for `self.lock`.
        debug_assert!(unsafe { self.is_root(&cursor_token, root) });
        // `cur` and `root` may be the same node, so mint and drop their tokens sequentially to
        // avoid two overlapping exclusive tokens for the same lock.
        {
            // SAFETY: Per `# Safety`, the calling thread holds the lock of `cur` exclusively.
            let mut cur_token = unsafe { LockToken::<VmCowPagesLockClass>::new() };
            // SAFETY: `cur_token` is for the lock of `cur`.
            let cur_list = unsafe { cur.cur_cursor_list_locked_mut(&mut cur_token) };
            // SAFETY: Per `# Safety`, `cur` is the current node of the cursor, so the cursor is in
            // this list.
            let erased = unsafe { cur_list.erase(self) };
            debug_assert!(erased.is_some());
        }
        {
            // SAFETY: Per `# Safety`, the calling thread holds the lock of `root` exclusively, and
            // `cur_token` above has already dropped.
            let mut root_token = unsafe { LockToken::<VmCowPagesLockClass>::new() };
            // SAFETY: `root_token` is for the lock of `root`.
            let root_list = unsafe { root.root_cursor_list_locked_mut(&mut root_token) };
            // SAFETY: Per `# Safety`, `root` is the root of the cursor, so the cursor is in this
            // list.
            let erased = unsafe { root_list.erase(self) };
            debug_assert!(erased.is_some());
        }
        // SAFETY: `cursor_token` is for `self.lock`, which guards `cur`.
        *unsafe { self.cur.get_mut(&mut cursor_token) } = None;
        // SAFETY: `cursor_token` is for `self.lock`, which guards `root`.
        *unsafe { self.root.get_mut(&mut cursor_token) } = None;
        self.debug_depth.store(0, Ordering::Relaxed);
    }

    /// Helper to update the current location of the cursor.
    ///
    /// # Safety
    ///
    /// * `_cursor_token` must be for `self.lock`, `_old_cur_token` for the lock of `old_cur`, and
    ///   `_new_cur_token` for the lock of `new_cur`.
    /// * `old_cur` must be the current node of the cursor.
    /// * `new_cur` must be alive, and not `old_cur`.
    #[inline(always)]
    unsafe fn move_cur_locked(
        &self,
        _cursor_token: &mut LockToken<'_, TreeWalkCursorLockClass>,
        (old_cur, _old_cur_token): (&VmCowPages, &mut LockToken<'_, VmCowPagesLockClass>),
        (new_cur, _new_cur_token): (&VmCowPages, &mut LockToken<'_, VmCowPagesLockClass>),
        new_offset: u64,
        new_depth: i32,
    ) {
        // SAFETY: Forwarded from `# Safety`; `_cursor_token`, `_old_cur_token`, and
        // `_new_cur_token` witness exclusive holds on `self.lock`, `old_cur.lock()`, and
        // `new_cur.lock()`.
        unsafe { self.move_cur_locked_impl(old_cur, new_cur, new_offset, new_depth) };
    }

    /// Outlined body of [`Self::move_cur_locked`].
    ///
    /// # Safety
    ///
    /// Same as [`Self::move_cur_locked`], with the calling thread holding `self.lock`, the lock of
    /// `old_cur`, and the lock of `new_cur` exclusively with no conflicting borrow of their locked
    /// state live.
    #[inline(never)]
    unsafe fn move_cur_locked_impl(
        &self,
        old_cur: &VmCowPages,
        new_cur: &VmCowPages,
        new_offset: u64,
        new_depth: i32,
    ) {
        // SAFETY: Per `# Safety`, the calling thread holds `self.lock` exclusively with no
        // conflicting borrow live.
        let mut cursor_token = unsafe { LockToken::<TreeWalkCursorLockClass>::new() };
        // SAFETY: Per `# Safety`, the calling thread holds the lock of `old_cur` exclusively with
        // no conflicting borrow live.
        let mut old_cur_token = unsafe { LockToken::<VmCowPagesLockClass>::new() };
        // SAFETY: Per `# Safety`, the calling thread holds the lock of `new_cur`, which is not
        // `old_cur`, exclusively with no conflicting borrow live.
        let mut new_cur_token = unsafe { LockToken::<VmCowPagesLockClass>::new() };
        // SAFETY: `cursor_token` is for `self.lock`.
        debug_assert!(unsafe { self.is_cur(&cursor_token, old_cur) });
        // SAFETY: `cursor_token` is for `self.lock`.
        debug_assert!(!unsafe { self.is_root(&cursor_token, new_cur) });
        // Validate that the owner has no `cur_locked`, and so we can update this without racing
        // with any readers as we hold the lock of `cur`.
        self.debug_assert_no_cur_locked();
        // SAFETY: The joined token is for `self.lock` and for the lock of `old_cur`, the current
        // node of the cursor, which together guard the offset.
        *unsafe { self.cumulative_parent_offset.get_mut(cursor_token.join(&mut old_cur_token)) } =
            new_offset;
        // SAFETY: `old_cur_token` is for the lock of `old_cur`.
        let old_list = unsafe { old_cur.cur_cursor_list_locked_mut(&mut old_cur_token) };
        // SAFETY: Per `# Safety`, `old_cur` is the current node of the cursor, so the cursor is in
        // this list.
        let erased = unsafe { old_list.erase(self) };
        debug_assert!(erased.is_some());
        // SAFETY: Per `# Safety`, `new_cur` is alive, so it erases or moves the cursor, which
        // unlinks it from this list, before it completes its dead transition, and `self` is not
        // destroyed before it is erased (see `TreeWalkCursorNode`). The entry made from this
        // pointer is therefore not used after either of the two is destroyed.
        let node_ptr = unsafe { UnmanagedCursorPtr::from_node(self) };
        // SAFETY: `new_cur_token` is for the lock of `new_cur`.
        let new_list = unsafe { new_cur.cur_cursor_list_locked_mut(&mut new_cur_token) };
        // SAFETY: `self` is live and was just erased from the only `cur_cursor_list` it was in.
        // Its `cur_node` links are guarded by the lock of `old_cur` until here, and by the lock of
        // `new_cur` from here on, both of which the caller holds. The list has no mutable element
        // accessors (`UnmanagedCursorPtr`).
        unsafe { new_list.push_back_raw(node_ptr) };
        self.debug_depth.store(new_depth, Ordering::Relaxed);
        // SAFETY: `cursor_token` is for `self.lock`, which guards `cur`.
        *unsafe { self.cur.get_mut(&mut cursor_token) } = Some(Self::backlink(new_cur));
        // SAFETY: `cursor_token` is for `self.lock`, which guards `cur_moved`.
        *unsafe { self.cur_moved.get_mut(&mut cursor_token) } = true;
    }
}

/// Helper class for iterating over a subtree while respecting the child->parent lock ordering
/// requirement.
///
/// Cursor is constructed with a root, i.e. the starting point, and will iterate over at least
/// every node that existed at the point of construction. Nodes that are racily created mid
/// iteration may or may not be visited. Utilizes the cursor lists in the VmCowPages to coordinate
/// with any destruction.
///
/// A cursor is logically at a 'current' location, which is initially the root the cursor was
/// constructed at. As the current location is always held locked, the cursor can be assumed to be
/// initially valid, and is valid as long as any iteration request (`next_child` / `next_sibling`)
/// returns true. The cursor explicitly performs a pre-order walk, allowing subtrees of a given node
/// to be skipped during the iteration.
///
/// Pinned, as it holds a [`LockedPtr`]. Use [`TreeWalkCursor::with`] or
/// [`TreeWalkCursor::with_locked`] to walk a tree: they keep the [`TreeWalkCursorNode`] that the
/// cursor lists link on the stack for the duration of the walk.
#[pin_data(PinnedDrop)]
pub(super) struct TreeWalkCursor<'c> {
    /// The state that the cursor lists link, and that other threads fix up.
    // Safety invariant: `node` is in the cursor lists of the nodes that its `root` and `cur`
    // point to, and in no cursor list once they are `None`. It is only linked into them by this
    // cursor and by the threads that fix it up.
    node: Pin<&'c TreeWalkCursorNode>,

    /// Whenever the cursor is valid, then `cur_locked` is a `LockedPtr` to the `cur` of `node`.
    /// This lock is only dropped internally when walking between nodes. Storing this internally,
    /// instead of returning it to the user on successful calls to `next_child` or `next_sibling`
    /// is merely to ensure that they do not release the lock at all, allowing us to make
    /// assumptions when resuming iteration.
    ///
    /// The lifetime is `'static` as nothing is borrowed for the lock hold: the node that is
    /// locked is live because it is alive and its lock is held (see [`LockedPtr`]).
    // Safety invariant: on entry to and return from every method of the cursor, a `cur_locked`
    // that is not empty holds the lock of the node that the `cur` of `node` points to, and `cur`
    // does not change while that lock is held, as changing it requires that lock. Within
    // `next_sibling`, `reset` and `update_cur_locked`, `cur_locked` may briefly hold the lock of
    // a node that the cursor has just left, or that has not yet been found to still be `cur`.
    #[pin]
    cur_locked: LockedPtr<'static>,
}

impl<'c> TreeWalkCursor<'c> {
    /// Returns an initializer for a cursor at the node whose lock `root_locked` holds, which
    /// becomes the root of the cursor. The initializer links `node` into the cursor lists of the
    /// root and moves the lock out of `root_locked`, which is left empty.
    ///
    /// # Safety
    ///
    /// * `root_locked` must hold the lock of a `VmCowPages` that is alive, and `node` must have
    ///   been initialized by [`TreeWalkCursorNode::new`] with a pointer to that `VmCowPages` and
    ///   not been used since.
    /// * The initialized cursor must be dropped, and not leaked, before `node` is destroyed.
    ///
    /// An empty `root_locked` is not a hazard: the initializer then panics in
    /// `LockedPtr::locked_mut`, before it links `node` or writes to the slot.
    #[inline]
    unsafe fn new(
        node: Pin<&'c TreeWalkCursorNode>,
        mut root_locked: Pin<&mut LockedPtr<'_>>,
    ) -> impl PinInit<Self> {
        // A closure rather than `pin_init!`, for the reason given in `LockedPtr::acquire_raw`:
        // `pin_init!` would move the lock into `cur_locked` through an out-of-line function.
        let init = move |slot: *mut Self| -> Result<(), Infallible> {
            {
                let (root, root_token) = root_locked.as_mut().locked_mut();
                debug_assert!(root.life_cycle_locked(root_token) == LifeCycle::Alive);
                // SAFETY: `root` is alive, per the `# Safety` of `new`, so it erases or moves the
                // cursor, which unlinks it from this list, before it completes its dead
                // transition, and the cursor is dropped, which erases it, before `node` is
                // destroyed. The entry made from this pointer is therefore not used after either
                // of the two is destroyed.
                let node_ptr = unsafe { UnmanagedCursorPtr::from_node(node.get_ref()) };
                // SAFETY: `root_token` is for the lock of `root`, which `root_locked` holds.
                let root_list = unsafe { root.root_cursor_list_locked_mut(root_token) };
                // SAFETY: `node` is live and in no list, per the `# Safety` of `new`. Its links
                // are not in use: no other thread has a pointer to it yet. From here on the lock
                // of `root` guards them. The list has no mutable element accessors
                // (`UnmanagedCursorPtr`).
                unsafe { root_list.push_back_raw(node_ptr) };
                // SAFETY: As for `root_cursor_list` above.
                let node_ptr = unsafe { UnmanagedCursorPtr::from_node(node.get_ref()) };
                // SAFETY: `root_token` is for the lock of `root`, which `root_locked` holds.
                let cur_list = unsafe { root.cur_cursor_list_locked_mut(root_token) };
                // SAFETY: As for `root_cursor_list` above.
                unsafe { cur_list.push_back_raw(node_ptr) };
            }
            // SAFETY: `slot` points to valid, pinned, uninitialized storage for `Self`, so it is
            // valid for writing its `node` field.
            unsafe { (&raw mut (*slot).node).write(node) };
            // SAFETY: `slot` is valid per above, so `cur_locked_slot` is valid, pinned,
            // uninitialized storage for its `cur_locked` field.
            let cur_locked_slot = unsafe { &raw mut (*slot).cur_locked };
            // SAFETY: `cur_locked_slot` is valid per above. The root is alive and cannot leave
            // the hierarchy or be destroyed while its lock is held, so it stays valid for as long
            // as the lock that is moved out of `root_locked` is held.
            let Ok(()) =
                unsafe { LockedPtr::take_unbounded(root_locked).__pinned_init(cur_locked_slot) };
            Ok(())
        };
        // SAFETY: `init` initializes both `node` and `cur_locked` in place before returning
        // `Ok(())`, and it cannot fail. It establishes the safety invariant of `node`: per
        // `# Safety`, the `root` and `cur` of `node` point to the node whose lock `root_locked`
        // holds, and `init` links `node` into both of the cursor lists of that node.
        unsafe { pin_init_from_closure(init) }
    }

    /// Calls `f` with a cursor whose root is `root`. This acquires the lock of `root`, which must
    /// not be held. Panics if `root` is not alive.
    #[inline(always)]
    pub(super) fn with<R>(
        root: &VmCowPages,
        f: impl FnOnce(Pin<&mut TreeWalkCursor<'_>>) -> R,
    ) -> R {
        ksync::lock!(let root_locked = LockedPtr::new(root));
        Self::with_locked(root_locked, f)
    }

    /// Calls `f` with a cursor whose root is the node whose lock `root_locked` holds. The lock is
    /// moved into the cursor, and `root_locked` is left empty. Panics if the root is not alive.
    #[inline(always)]
    pub(super) fn with_locked<R>(
        root_locked: Pin<&mut LockedPtr<'_>>,
        f: impl FnOnce(Pin<&mut TreeWalkCursor<'_>>) -> R,
    ) -> R {
        let (root, root_token) = root_locked.locked();
        // It is invalid to perform an iteration over a non-alive node / subtree: any cursors in
        // the cursor lists are processed (i.e. moved) during a dead transition, and the cursor
        // relies on this fact to allow it to safely store raw pointer backlinks, knowing they will
        // always be cleared in a dead transition prior to the pointer becoming invalid. The
        // soundness of the cursor depends on it, so this is checked in all builds.
        assert!(root.life_cycle_locked(root_token) == LifeCycle::Alive);
        stack_pin_init!(let node = TreeWalkCursorNode::new(TreeWalkCursorNode::backlink(root)));
        // No `&mut TreeWalkCursorNode` may exist while the node is in a cursor list, where other
        // threads use it.
        let node = node.into_ref();
        // SAFETY: `root_locked` holds the lock of `root`, which was just checked to be alive,
        // and `node` was just initialized with a pointer to it. `cursor` is declared after
        // `node` and is not leaked, so it is dropped before `node` is.
        stack_pin_init!(let cursor = unsafe { TreeWalkCursor::new(node, root_locked) });
        f(cursor)
    }

    /// Move the cursor to the next un-visited child, or if no children the next sibling. Returns
    /// false if iteration has completed and the cursor is now invalid. This may not be called on
    /// an invalid cursor.
    pub(super) fn next_child(mut self: Pin<&mut Self>) -> bool {
        debug_assert!(self.cur_locked.is_some());
        loop {
            let this = self.as_mut().project();
            let node = this.node.get_ref();
            let mut cur_locked = this.cur_locked;

            // To acquire the child lock we need to release the current lock, so first take a
            // refptr to the child.
            let child_ref = {
                let (cur, cur_token) = cur_locked.locked();
                // If no child then find a sibling instead.
                if cur.children_list_len_locked(cur_token) == 0 {
                    return self.next_sibling();
                }
                // SAFETY: `cur_token` is for the lock of `cur`, which `cur_locked` holds.
                let child = unsafe { cur.first_child_locked(cur_token) }
                    .expect("a node with a non-zero child count has a first child");
                let child = child.as_raw().cast::<VmCowPages>();
                // SAFETY: `child` is in the child list of `cur`, whose lock is held, so it is live
                // for the duration of the call. It is a `VmCowPages`, a reference-counted object
                // that `VmCowPages::recycle` frees. `as_raw` gives a pointer to the whole object.
                unsafe { RefPtr::make_ref_ptr_upgrade_from_raw(child) }
                    .expect("a child in the child list of its parent must be live")
            };
            node.debug_set_has_cur_locked(false);
            cur_locked.as_mut().release();

            // As in `TreeWalkCursorNode::move_to_next_sibling_impl`, the block that holds the locks
            // has one exit and a value, rather than a `return true` inside it, so that the code
            // that releases the locks, and `child_ref` after it, exists once.
            let moved_to_child = {
                // `acquire_raw` with the pointer stored in the `RefPtr`, rather than
                // `LockedPtr::with_order(&child_ref, ..)`: the lock may be moved into
                // `cur_locked`, whose lifetime is `'static`, so the `LockedPtr` cannot borrow
                // `child_ref`.
                // SAFETY: A `RefPtr` is never null.
                let child_ptr =
                    unsafe { NonNull::new_unchecked(RefPtr::as_ptr(&child_ref).cast_mut()) };
                // SAFETY: `child_ref` keeps the child live until the lock is acquired, and for as
                // long as this `LockedPtr` holds it. If the lock is moved to `cur_locked` below,
                // the child is alive and is the current node of the cursor, and stays live for as
                // long as its lock is held (see `LockedPtr`). The cursor holds no `VmCowPages`
                // lock here, as it released the lock of its current node above, and its user holds
                // none that a walk of the subtree acquires, which is what using a cursor requires,
                // as acquiring a lock with `LockedPtr::new` does.
                ksync::lock!(let child = unsafe {
                    LockedPtr::acquire_raw(child_ptr, child_ref.lock_order())
                });
                let (child_cow, child_token) = child.as_mut().locked_mut();
                // While the locks were dropped things could have changed, so check that the child
                // still has a parent before attempting to acquire the parents lock. The
                // initializer for the lock of the parent borrows `child_token`, so it is consumed
                // whole here, leaving `parent` empty if there is no parent, rather than matched on.
                // SAFETY: This function never releases a reference to a parent. The only
                // `VmCowPages` lock that the cursor holds is that of `child_cow`, which has a
                // lower lock order than its parent.
                ksync::lock!(let parent = LockedPtr::init_or_empty(unsafe {
                    child_cow.parent_lock_init_locked(child_token)
                }));
                if parent.is_some() {
                    let (parent_cow, parent_token) = parent.as_mut().locked_mut();
                    ksync::lock!(let guard = node.lock.lock());
                    let cursor_token = guard.as_mut().token_mut();
                    // If nothing raced then cur has not moved and the parent of child should still
                    // be cur.
                    // SAFETY: `cursor_token` is for the lock of `node`, which `guard` holds.
                    let raced = unsafe {
                        *node.cur_moved.get(&*cursor_token)
                            || !node.is_cur(cursor_token, parent_cow)
                    };
                    if raced {
                        core::hint::cold_path();
                        false
                    } else {
                        // Both cur and child must be in the alive state, otherwise cur would have
                        // been updated on a dead transition. The fact that a dead transition has
                        // not occurred, and that child lock must be acquired to perform said
                        // transition, is why it is safe for us to drop child_ref and store a raw
                        // LockedPtr of child.
                        debug_assert!(
                            parent_cow.life_cycle_locked(parent_token) == LifeCycle::Alive
                                && child_cow.life_cycle_locked(child_token) == LifeCycle::Alive
                        );

                        // SAFETY: `guard` holds `node.lock`, `parent_token` witnesses an exclusive
                        // hold on the lock of `parent_cow` (the current node of the cursor), and
                        // `child_token` witnesses an exclusive hold on the lock of `child_cow`,
                        // which is not `parent_cow` and is alive: it is still a child of the
                        // current node of the cursor, which is alive, and a node leaves the child
                        // list of its parent in its dead transition.
                        unsafe {
                            let new_offset = node.cumulative_parent_offset_locked(cursor_token)
                                + child_cow.parent_offset_locked(child_token);
                            let new_depth =
                                node.debug_depth.load(Ordering::Relaxed).wrapping_add(1);
                            node.move_cur_locked(
                                cursor_token,
                                (parent_cow, parent_token),
                                (child_cow, child_token),
                                new_offset,
                                new_depth,
                            );
                            // We are returning cur_locked directly without calling
                            // update_cur_locked, so clear cur_moved now that we hold the lock on
                            // the new cur.
                            *node.cur_moved.get_mut(cursor_token) = false;
                        }
                        node.debug_set_has_cur_locked(true);
                        // cur is updated and cur_locked holds a lock acquired with the correct
                        // order so we can directly return and do not need to use update_cur_locked
                        // to reacquire.
                        // SAFETY: `cur_locked` was released above, which left it empty (see the
                        // `# Safety-usable invariant` of `LockedPtr::release`), and nothing has
                        // moved a lock into it since.
                        unsafe { cur_locked.as_mut().move_into_empty(child.as_mut()) };
                        true
                    }
                } else {
                    core::hint::cold_path();
                    false
                }
            };
            // The reference is dropped once the lock of the child is either held by `cur_locked`,
            // or released.
            drop(child_ref);
            if moved_to_child {
                return true;
            }
            // We raced with a modification to the tree. This modification may have moved cur to a
            // new un-visited node (e.g. via a hidden parent merge or node removal) or deleted the
            // cursor. Re-acquire cur_locked via update_cur_locked to see what happened.
            match self.as_mut().update_cur_locked() {
                // Cursor was deleted, so iteration is complete.
                UpdateResult::Invalid => return false,
                // cur was re-homed onto a different, un-visited node while the lock was dropped.
                // Return true so the caller visits this node rather than advancing past it.
                UpdateResult::Moved => return true,
                // cur did not move (e.g. only its front child changed), so loop and check again
                // for a child.
                UpdateResult::Unchanged => {}
            }
        }
    }

    /// Move the cursor to the next un-visited sibling, skipping any children of the current node.
    /// Returns false if iteration has completed and the cursor is now invalid. This may not be
    /// called on an invalid cursor.
    pub(super) fn next_sibling(mut self: Pin<&mut Self>) -> bool {
        debug_assert!(self.cur_locked.is_some());
        {
            let this = self.as_mut().project();
            let node = this.node.get_ref();
            let mut cur_locked = this.cur_locked;
            // Due to the way the sibling lock gets acquired we always need to re-acquire it as a
            // first acquisition with its normal lock order. For this reason there is no point in
            // attempting to retain the lock of the updated cur, and so we use a common helper and
            // then re-read (and re-lock) cur.
            //
            // The lock stays in `cur_locked` for the call, rather than being moved to a local, as
            // other threads cannot observe `cur_locked`. It no longer counts as the `cur_locked`
            // of the cursor from here on.
            node.debug_set_has_cur_locked(false);
            let (cur, cur_token) = cur_locked.as_mut().locked_mut();
            // For the locking rules of the walk: the only `VmCowPages` lock that the cursor holds
            // is that of `cur`, and its user holds none that a walk of the subtree acquires, which
            // is what using a cursor requires, as acquiring a lock with `LockedPtr::new` does.
            // SAFETY: By the safety invariant of `cur_locked`, `cur` is the node that the `cur`
            // of `node` points to, so by the safety invariant of `node`, `node` is in the
            // `cur_cursor_list` of `cur`. `cur_token` is for the lock of `cur`.
            unsafe {
                TreeWalkCursorNode::move_to_next_sibling(NonNull::from(node), cur, cur_token)
            };
            cur_locked.as_mut().release();
        }
        self.update_cur_locked() != UpdateResult::Invalid
    }

    /// Retrieves the offset that projects an offset from the starting node into an offset in the
    /// current node. This does not imply that the current node can 'see' the content at that
    /// offset, just that if it could that is the offset that would do it.
    ///
    /// May only be called while the cursor is valid.
    #[inline]
    pub(super) fn current_offset(&self) -> u64 {
        // As long as we hold cur_locked then no one can be altering cur and so we own the offset.
        debug_assert!(self.cur_locked.is_some());
        // SAFETY: By the safety invariant of `cur_locked`, the token is for the lock of the node
        // that the `cur` of `node` points to (`locked_token` panics if `cur_locked` is empty),
        // which is one of the two locks that guard the offset.
        unsafe { *self.node.cumulative_parent_offset.get(self.cur_locked.locked_token()) }
    }

    /// Retrieve a reference to the current node, and the token for its lock.
    ///
    /// May only be called while the cursor is valid.
    #[inline]
    pub(super) fn cur<'s>(&'s self) -> (&'s VmCowPages, &'s LockToken<'s, VmCowPagesLockClass>) {
        self.cur_locked.locked()
    }

    /// Retrieve a reference to the current node, and the exclusive token for its lock.
    ///
    /// May only be called while the cursor is valid.
    #[inline]
    pub(super) fn cur_mut<'s>(
        self: Pin<&'s mut Self>,
    ) -> (&'s VmCowPages, &'s mut LockToken<'s, VmCowPagesLockClass>) {
        self.project().cur_locked.locked_mut()
    }

    /// Returns the approximate depth of the current node below the root.
    #[inline]
    pub(super) fn debug_depth(&self) -> i32 {
        self.node.debug_depth.load(Ordering::Relaxed)
    }

    /// Updates `cur_locked` to be what is in the `cur` of `node`. This is used to resolve
    /// scenarios where the lock to current needs to be dropped, and hence a racing deletion might
    /// move it.
    fn update_cur_locked(self: Pin<&mut Self>) -> UpdateResult {
        let this = self.project();
        let node = this.node.get_ref();
        // `cur_locked` is used directly while we are looping, rather than a local that is only
        // moved to `cur_locked` at the end once we are certain we have the correct lock: other
        // threads cannot observe `cur_locked`, only `has_cur_locked`, which is set at the end.
        let mut cur_locked = this.cur_locked;
        // Declared before `guard` so any `RefPtr<VmCowPages>` is dropped after `node.lock` is
        // released (and prior iterations' references are dropped inside `call_unlocked`), avoiding
        // running `~VmCowPages()` under `node.lock`.
        let mut cur_ref: Option<RefPtr<VmCowPages>> = None;
        let result = {
            // We must do this loop as the lock ordering is vmo->cursor and so in between dropping
            // the cursor lock to acquire cur_locked, cur could move again.
            ksync::lock!(let guard = node.lock.lock());
            let found = loop {
                // Clear any previous lock.
                cur_locked.as_mut().release();
                // SAFETY: `guard` holds the lock of `node`.
                let Some(cur) = (unsafe { node.cur_ptr(guard.token()) }) else {
                    // Cursor was deleted. Single-exit avoids duplicating `Mutex::release`.
                    break false;
                };
                // SAFETY: By the safety invariant of the `cur` of `node`, `cur` points to a live
                // `VmCowPages`, and it stays live for the call as the lock of `node` is held: its
                // dead transition takes that lock to move or erase the cursor. It is a
                // reference-counted object that `VmCowPages::recycle` frees.
                let next_ref =
                    unsafe { RefPtr::make_ref_ptr_upgrade_from_raw(cur.as_ptr().cast_const()) }
                        .expect("the current node of a cursor must be live");
                let order = next_ref.lock_order();
                let old_ref = cur_ref.replace(next_ref);
                guard.as_mut().call_unlocked(|| {
                    drop(old_ref);
                    // SAFETY: `cur_ref` keeps `cur` live until the lock is acquired, and for as
                    // long as `cur_locked` holds it within this function. If it is still held when
                    // this function returns, `cur` is the current node of the cursor, which is
                    // alive, and it stays live for as long as its lock is held (see `LockedPtr`).
                    // The cursor holds no `VmCowPages` lock here.
                    ksync::lock!(let locked = unsafe { LockedPtr::acquire_raw(cur, order) });
                    // SAFETY: `cur_locked` was released at the top of this iteration of the loop,
                    // which left it empty (see the `# Safety-usable invariant` of
                    // `LockedPtr::release`).
                    unsafe { cur_locked.as_mut().move_into_empty(locked) };
                });
                // SAFETY: `guard` holds the lock of `node`.
                if unsafe { node.cur_ptr(guard.token()) } == Some(cur) {
                    break true;
                } else {
                    core::hint::cold_path();
                }
            };
            if !found {
                UpdateResult::Invalid
            } else {
                // We have the lock to cur and so we safely drop the RefPtr, knowing that the object
                // cannot be destroyed without our backlink being updated, which would require
                // someone else to acquire the lock first. All this is only true if the object is
                // presently in the Alive state.
                debug_assert!({
                    let (cur, cur_token) = cur_locked.locked();
                    cur.life_cycle_locked(cur_token) == LifeCycle::Alive
                });
                // SAFETY: `guard` holds the lock of `node`, which guards `cur_moved`.
                let moved = mem::replace(
                    unsafe { node.cur_moved.get_mut(guard.as_mut().token_mut()) },
                    false,
                );
                node.debug_set_has_cur_locked(true);
                if moved { UpdateResult::Moved } else { UpdateResult::Unchanged }
            }
        };
        drop(cur_ref);
        result
    }

    /// Reset and invalidate the cursor. May only be called while the cursor is valid.
    /// `self.cur_locked` is empty when this returns.
    // Kept out of line: a walk normally runs until the cursor becomes invalid, so this is only
    // reached when a walk is abandoned early.
    #[cold]
    #[inline(never)]
    fn reset(self: Pin<&mut Self>) {
        let this = self.project();
        let node = this.node.get_ref();
        // The lock stays in `cur_locked` until the cursor is erased, rather than being moved to a
        // local, as other threads cannot observe `cur_locked`. It no longer counts as the
        // `cur_locked` of the cursor from here on.
        let mut cur_locked = this.cur_locked;
        node.debug_set_has_cur_locked(false);
        // Declared outside the lock scope so `root_ref` outlives `root_locked` and is never dropped
        // while `node.lock` is held (prior iterations' references are dropped inside
        // `call_unlocked`).
        let mut root_ref: Option<RefPtr<VmCowPages>> = None;
        {
            ksync::lock!(let guard = node.lock.lock());
            ksync::lock!(let root_locked = LockedPtr::empty());
            // We must do this loop as the lock ordering is vmo->cursor and so in between dropping
            // the cursor lock to acquire root_locked, root could move again.
            loop {
                root_locked.as_mut().release();
                let cursor_token = guard.token();
                // SAFETY: `cursor_token` is for the lock of `node`, which `guard` holds.
                let Some(root) = (unsafe { node.root_ptr(cursor_token) }) else {
                    break;
                };
                // SAFETY: `cursor_token` is for the lock of `node`, which `guard` holds.
                if unsafe { node.cur_ptr(cursor_token) } == Some(root) {
                    let (cur_cow, cur_token) = cur_locked.as_mut().locked_mut();
                    // SAFETY: `guard` holds `node.lock`, and `cur_token` is for the lock of
                    // `cur_cow`, which by the safety invariant of `cur_locked` is the current node
                    // of the cursor, and which was just found to be its root as well.
                    unsafe {
                        node.erase_same_locked(guard.as_mut().token_mut(), cur_cow, cur_token)
                    };
                    break;
                }
                // SAFETY: By the safety invariant of the `root` of `node`, `root` points to a live
                // `VmCowPages`, and it stays live for the call as the lock of `node` is held: its
                // dead transition takes that lock to move or erase the cursor. It is a
                // reference-counted object that `VmCowPages::recycle` frees.
                let next_ref =
                    unsafe { RefPtr::make_ref_ptr_upgrade_from_raw(root.as_ptr().cast_const()) }
                        .expect("the root of a cursor must be live");
                let order = next_ref.lock_order();
                let old_ref = root_ref.replace(next_ref);
                guard.as_mut().call_unlocked(|| {
                    drop(old_ref);
                    // SAFETY: `root_ref` keeps `root` live until the lock is acquired, and for as
                    // long as `root_locked` holds it, which is not past the end of this block
                    // (while `root_ref` outlives the block). The only `VmCowPages` lock that the
                    // cursor holds is that of its current node, which is a descendant of `root` and
                    // so has a lower lock order.
                    ksync::lock!(let locked = unsafe { LockedPtr::acquire_raw(root, order) });
                    // SAFETY: `root_locked` was released at the top of this iteration of the loop,
                    // which left it empty (see the `# Safety-usable invariant` of
                    // `LockedPtr::release`).
                    unsafe { root_locked.as_mut().move_into_empty(locked) };
                });
                // SAFETY: `guard` holds the lock of `node`.
                if unsafe { node.root_ptr(guard.token()) } == Some(root) {
                    let (cur_cow, cur_token) = cur_locked.as_mut().locked_mut();
                    let (root_cow, root_token) = root_locked.as_mut().locked_mut();
                    // SAFETY: `guard` holds `node.lock`, `cur_token` is for the lock of `cur_cow`
                    // (by the safety invariant of `cur_locked`, the current node of the cursor),
                    // and `root_token` is for the lock of `root_cow`, which was just found to
                    // still be the root of the cursor and not its current node.
                    unsafe {
                        node.erase_distinct_locked(
                            guard.as_mut().token_mut(),
                            cur_cow,
                            cur_token,
                            root_cow,
                            root_token,
                        )
                    };
                    break;
                }
            }
        }
        cur_locked.as_mut().release();
        drop(root_ref);
    }
}

#[pin_init::pinned_drop]
impl PinnedDrop for TreeWalkCursor<'_> {
    fn drop(mut self: Pin<&mut Self>) {
        // A cursor that holds no `cur_locked` is invalid: `update_cur_locked` found, with the
        // `lock` of `node` held, that it was erased. Checking `cur_locked`, which only this thread
        // accesses, rather than the `root` of `node`, avoids reading `root` without a lock.
        if self.cur_locked.is_some() {
            self.as_mut().reset();
        }
        // SAFETY: Either `cur_locked` was already empty (`!is_some()`), or `reset()` left it empty.
        unsafe { self.cur_locked.assert_empty_unchecked() };
    }
}
