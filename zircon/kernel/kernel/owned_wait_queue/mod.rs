// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use crate::kconcurrent::{
    ChainLock, ChainLockProof, ChainLockTransactionToken, ChainLocked, ClassedChainLock,
};
use crate::kernel::scheduler::WaitQueueInheritedSchedulerState;
use crate::kernel::thread::{Thread, ThreadPtr, UnblockList};
use crate::kernel::wait_queue::{WaitQueueBase, WaitQueueCollection, WaitQueueLockClass};
use core::convert::Infallible;
use core::ffi::c_void;
use core::mem::{align_of, offset_of, size_of};
use core::ops::Deref;
use core::pin::Pin;
use core::ptr::NonNull;
use fbl::{DoublyLinkedListContainable, DoublyLinkedListNode};
use ksync::KCell;
use pin_init::{PinInit, pin_data, pinned_drop};
use zr::static_assert;

mod owner;
mod pi_chain;
mod propagate;
mod wake;
pub use owner::BAAOLockingDetails;
pub(crate) use pi_chain::PiChainNodeRef;
pub(crate) use propagate::REMOVE_SINGLE_EDGE_OP;
pub use wake::WakeOption;

#[cfg(ktest)]
mod unit_tests;

/// Magic value identifying an [`OwnedWaitQueue`].
pub const OWNED_MAGIC: u32 = fbl::magic(b"ownq");

/// Returns the raw [`ChainLock`] guarding `node`, for locking operations which cannot be expressed
/// with [`OwnerGuard`](crate::kconcurrent::OwnerGuard)s (such as walking and unwinding PI chains).
///
/// # Safety
///
/// The caller must not use the returned lock to release `node`'s lock while an
/// [`OwnerGuard`](crate::kconcurrent::OwnerGuard) or [`ChainLockProof`] for `node` is live (see
/// [`ClassedChainLock::as_chain_lock`]).
#[inline]
unsafe fn raw_lock<O: ChainLocked + ?Sized>(node: &O) -> &ChainLock {
    let lock: &ClassedChainLock<O::Class> = node.lock();
    // SAFETY: Forwarded from the caller.
    unsafe { lock.as_chain_lock() }
}

/// Mints a proof that `node`'s lock is held, for a lock which is held by the current execution
/// context but is not tracked by an [`OwnerGuard`](crate::kconcurrent::OwnerGuard) (such as the
/// locks of nodes in a PI chain).
///
/// # Safety
///
/// `node`'s lock must be held by the active transaction for the whole of `'a`, and while the
/// returned proof is live, no other proof or guard for `node` may be used to access the state
/// protected by `node`'s lock (see [`ChainLockProof::assume_held_unchecked`]).
#[inline]
unsafe fn assume_locked<'a, O: ChainLocked>(node: &'a O) -> ChainLockProof<'a, O> {
    // SAFETY: Forwarded from the caller.
    unsafe { ChainLockProof::assume_held_unchecked(node) }
}

/// Mints a read-only proof for `node` whose lock is *not* necessarily held, for read access to
/// fields which another held lock (or quiescence) keeps from changing.
///
/// This is used to read state which is guarded by `node`'s lock, but which cannot change because
/// of some other synchronization (for example, a blocked thread's wait queue state cannot change
/// while the thread remains in a wait queue whose lock is held).
///
/// # Safety
///
/// See [`ChainLockProof::assume_synchronized_read_only`].
#[inline]
unsafe fn assume_synchronized_read_only<'a, O: ChainLocked>(node: &'a O) -> ChainLockProof<'a, O> {
    // SAFETY: Forwarded from the caller.
    unsafe { ChainLockProof::assume_synchronized_read_only(node) }
}

/// Returns `true` if `a` and `b` refer to the same [`Thread`] (or are both `None`).
#[inline]
fn same_thread(a: Option<ThreadPtr>, b: Option<&Thread>) -> bool {
    a == b.map(ThreadPtr::from)
}

/// Returns the address of `t` (or null) as an opaque PI chain stop point.
#[inline]
fn thread_stop_point(t: Option<ThreadPtr>) -> *const c_void {
    t.map_or(core::ptr::null(), |t| t.as_ptr().cast())
}

/// Unlocks the PI chain starting from `owner` (if any), stopping at `stop`.
///
/// Do not unlock the old owner chain if the old owner is the same as the
/// stop point.  This can happen if the new owner chain intersects the old
/// owner chain start at the old owner itself. In this case, the new owner
/// chain is a superset of the old owner chain, and all of the locks will
/// be properly released as we finish propagation down the new owner chain.
///
/// # Safety
///
/// If `owner` is `Some` and is not `stop`, the chain starting from `owner` must be locked by the
/// active transaction up to `stop`, with no proofs or guards for its nodes live.
#[inline(always)]
unsafe fn unlock_owner_chain(
    owner: Option<ThreadPtr>,
    stop: *const c_void,
    clt_token: &ChainLockTransactionToken,
) {
    if let Some(owner) = owner.filter(|owner| thread_stop_point(Some(*owner)) != stop) {
        // SAFETY: The owner is a live thread whose lock is held (per the caller).
        let owner: &Thread = unsafe { owner.as_ref() };
        owner.lock().assert_acquired(clt_token);
        // SAFETY: Forwarded from the caller.
        unsafe { OwnedWaitQueue::unlock_pi_chain_common(owner, stop, clt_token) };
    }
}

/// Hook interface for injecting into wake and requeue operations to be used during thread
/// selection and to update external bookkeeping.
///
/// Instances of it are meant to be stack allocated and should always be destroyed in the scope
/// where they were created. They are never meant to be heap allocated or have their lifecycle
/// managed using an [`IWakeRequeueHook`] pointer.
///
/// # Execution Context / Panics
///
/// Both [`IWakeRequeueHook::allow`] and [`IWakeRequeueHook::on_wake_or_requeue`] are invoked with
/// interrupts disabled inside an active
/// [`ChainLockTransaction`](crate::kconcurrent::ChainLockTransaction) while holding the queue's
/// `ChainLock` (and, in [`IWakeRequeueHook::on_wake_or_requeue`], the target [`Thread`]'s
/// `ChainLock`). Implementations must not block, start a nested `ChainLockTransaction`, or
/// re-enter operations that require no active transaction (`TA_EXCL(chainlock_transaction_token)`),
/// such as [`OwnedWaitQueue::wake_threads`], [`OwnedWaitQueue::wake_thread_and_assign_owner`],
/// [`OwnedWaitQueue::wake_and_requeue`], or [`OwnedWaitQueue::block_and_assign_owner`]; doing so
/// will panic.
pub trait IWakeRequeueHook {
    /// The `allow` hook is called during the locking phase of a wake or a requeue operation. The
    /// locking code is holding the queue's lock at this point, but not the thread's lock yet. The
    /// thread is still a member of the queue, meaning we have read-only access to the thread's
    /// variables.
    ///
    /// The implementation may use this hook to decide if this thread should be woken or not,
    /// returning `true` if it should be and `false` otherwise. If `true` is returned, the locking
    /// operation will attempt to lock the thread in order to commit it to waking, backing off if
    /// needed. If `false` is returned, the thread will be left in the queue and the enumeration of
    /// threads in the queue ceases.
    ///
    /// `allow` may be called multiple times for the same thread during a locking operation if the
    /// code needs to back off and attempt to lock the set of threads to be woken multiple times.
    ///
    /// # Safety
    ///
    /// `t` must currently be blocked in a wait queue whose lock is held by the active
    /// `ChainLockTransaction` (providing synchronized read-only access to `t`'s wait-queue state,
    /// equivalent to C++ `TA_REQ_SHARED(t.get_lock())`).
    #[inline]
    unsafe fn allow(&mut self, _t: &Thread) -> bool {
        true
    }

    /// `on_wake_or_requeue` is called in the second phase of a wake/requeue operation. At this
    /// point, all of the threads to wake have been identified and successfully locked. This hook
    /// is called _just_ before the thread is removed from its queue, and either unblocked (wake
    /// operation) or moved to a different queue (requeue).
    #[inline]
    fn on_wake_or_requeue(&mut self, _t: &mut ChainLockProof<'_, Thread>) {}
}

/// Default no-op [`IWakeRequeueHook`] implementation.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct DefaultWakeHooks;

impl IWakeRequeueHook for DefaultWakeHooks {}

/// Pinned wrapper around [`UnblockList`] (`DoublyLinkedList<NonNull<Thread>, UnblockListTag>`).
///
/// [`UnblockList`] (and C++ `Thread::UnblockList`, which shares its single-word sentinel-encoded
/// head pointer layout over `Thread::unblock_list_node`) is self-referential: its end sentinel
/// encodes the address of the list object itself (`(uintptr_t)this | 1`). Consequently,
/// `ThreadUnblockList` is pinned in place via [`ThreadUnblockList::init`] and structurally pins
/// `list` so it remains `!Unpin`.
#[repr(C)]
#[pin_data]
pub struct ThreadUnblockList {
    // Safety invariant: Every linked `NonNull<Thread>` is a valid, live `Thread` (relied upon by
    // `ThreadPtr::from_raw` in `front_ptr` and `pop_front`) that may have concurrent shared
    // `&Thread` references.
    #[pin]
    list: UnblockList,
}

static_assert!(size_of::<ThreadUnblockList>() == size_of::<UnblockList>());
static_assert!(align_of::<ThreadUnblockList>() == align_of::<UnblockList>());
static_assert!(size_of::<UnblockList>() == size_of::<*mut Thread>());
static_assert!(align_of::<UnblockList>() == align_of::<*mut Thread>());

impl ThreadUnblockList {
    /// Returns an in-place pinned initializer for a new, empty `ThreadUnblockList`.
    #[inline]
    pub fn init() -> impl PinInit<Self, Infallible> {
        pin_init::pin_init!(Self { list <- UnblockList::new() })
    }

    /// Views the list as the underlying [`UnblockList`].
    ///
    /// # Safety
    ///
    /// - Any element inserted through the returned [`UnblockList`] must point to a valid, live
    ///   [`Thread`] that is not currently in any unblock list and remains alive while linked in
    ///   this list.
    /// - Because linked [`Thread`]s may have concurrent shared `&Thread` references (for example,
    ///   threads pushed via [`Self::push_back`]), the caller must not invoke mutable element
    ///   accessors (such as `front_mut`, `back_mut`, `iter_mut`, `forward_iter_mut`,
    ///   `reverse_iter_mut`, or `CursorMut::get_mut`) on the returned [`UnblockList`] unless
    ///   exclusive access to the accessed [`Thread`] is independently guaranteed for the lifetime
    ///   of the `Pin<&mut Thread>` borrow (and the [`Thread`] satisfies [`Pin`]'s drop guarantee).
    #[inline]
    pub(crate) unsafe fn as_list(self: Pin<&mut Self>) -> Pin<&mut UnblockList> {
        self.project().list
    }

    /// Views the list as the underlying [`UnblockList`], shared.
    #[inline]
    pub fn as_list_ref(&self) -> &UnblockList {
        &self.list
    }

    /// Returns whether the list is empty.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    /// Removes all [`Thread`]s from the list.
    #[inline]
    pub fn clear(self: Pin<&mut Self>) {
        self.project().list.clear();
    }

    /// Returns the [`Thread`] at the front of the list, if any, without materializing a `&Thread`
    /// reference.
    #[inline]
    pub fn front_ptr(&self) -> Option<ThreadPtr> {
        if self.is_empty() {
            None
        } else {
            // SAFETY: `fbl::DoublyLinkedList` (`UnblockList`) is defined `#[repr(C)]` with
            // `head: *mut Thread` at offset 0 followed only by zero-sized fields (whose overall
            // pointer size and alignment are asserted above), and `self` is non-empty so `head`
            // holds a raw element pointer rather than the sentinel.
            let head = unsafe { *core::ptr::from_ref(&self.list).cast::<*mut Thread>() };
            // SAFETY: By the `list` safety invariant, every linked element is a valid, live
            // `Thread`.
            unsafe { ThreadPtr::from_raw(head) }
        }
    }

    /// Adds `thread` to the back of the list.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `thread` is not currently a member of any unblock list, and
    /// that it remains alive while it is a member of this list.
    #[inline]
    pub unsafe fn push_back(self: Pin<&mut Self>, thread: &Thread) {
        // SAFETY: Forwarded from the caller (`thread` is a live `Thread` not in any unblock list
        // that remains alive while in `self.list`, preserving the `list` safety invariant; mutable
        // element accessors on `UnblockList` are gated behind `Self::as_list`'s `# Safety`
        // contract).
        unsafe { self.project().list.push_back_raw(NonNull::from(thread)) }
    }

    /// Adds the [`Thread`] pointed to by `thread` to the back of the list.
    ///
    /// Equivalent to [`Self::push_back`], but takes the [`ThreadPtr`] directly, avoiding a
    /// `NonNull<Thread> -> &Thread -> NonNull<Thread>` round-trip.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `thread` points to a live [`Thread`] which is not currently a
    /// member of any unblock list, and that it remains alive while it is a member of this list.
    #[inline]
    pub unsafe fn push_back_ptr(self: Pin<&mut Self>, thread: ThreadPtr) {
        // SAFETY: A `ThreadPtr` wraps a `NonNull<Thread>`, so `thread.as_raw()` is non-null.
        let thread = unsafe { NonNull::new_unchecked(thread.as_raw()) };
        // SAFETY: Forwarded from the caller (`thread` points to a live `Thread` not in any unblock
        // list that remains alive while in `self.list`, preserving the `list` safety invariant;
        // mutable element accessors on `UnblockList` are gated behind `Self::as_list`'s `# Safety`
        // contract).
        unsafe { self.project().list.push_back_raw(thread) }
    }

    /// Removes and returns the [`Thread`] at the front of the list, if any.
    #[inline]
    pub fn pop_front(self: Pin<&mut Self>) -> Option<ThreadPtr> {
        // SAFETY: By the `list` safety invariant, every linked element is a valid, live `Thread`.
        self.project().list.pop_front().and_then(|p| unsafe { ThreadPtr::from_raw(p.as_ptr()) })
    }

    /// Returns an iterator over the [`Thread`]s in the list.
    #[inline]
    pub fn iter(&self) -> impl Iterator<Item = ThreadPtr> + '_ {
        self.list.iter().map(ThreadPtr::from)
    }
}

/// Owned wait queues are an extension of wait queues which adds the concept of
/// ownership for use when profile inheritance semantics are needed.
///
/// An owned wait queue maintains an unmanaged pointer to a `Thread` in order to
/// track who owns it at any point in time. In addition, it contains node state
/// which can be used by the owning thread in order to track the wait queues that
/// the thread is currently an owner of. This also makes use of unmanaged
/// pointer.
///
/// It should be an error for any thread to destruct while it owns an
/// `OwnedWaitQueue`. Likewise, it should be an error for any wait queue to
/// destruct while it has an owner. These invariants are enforced in the
/// destructor for `OwnedWaitQueue` and `Thread`. This enforcement is considered
/// to be the reasoning why holding unmanaged pointers is considered to be safe.
///
/// Every byte of an `OwnedWaitQueue` is interior-mutable (`UnsafeCell`, `KCell`, or the
/// `!Freeze` `WaitQueueBase`), which `&OwnedWaitQueue` references held across the release of the
/// queue's own lock rely on (as with `WaitQueueBase::magic`). Do not add a `Freeze` field.
#[repr(C)]
#[derive(DoublyLinkedListContainable)]
#[pin_data(PinnedDrop)]
pub struct OwnedWaitQueue {
    // Safety invariant: Initialized as the `WaitQueueBase` subobject of this `OwnedWaitQueue`
    // with `magic == OWNED_MAGIC`.
    #[pin]
    base: WaitQueueBase,
    // Safety invariant: Linked into the owning `Thread`'s `owned_wait_queues_` list if and only
    // if `owner` is `Some(...)`; guarded by `base`'s `ChainLock` and the owning `Thread`'s
    // `ChainLock`.
    #[pin]
    #[dll_node]
    dll_node: DoublyLinkedListNode<OwnedWaitQueue>,
    // Safety invariant: Either `None` or points to a live `Thread` that currently owns this queue.
    // Must be `None` when dropped. Accessed only through
    // `ChainLockProof<'_, OwnedWaitQueue>::{owner_thread, owner_thread_mut}`.
    owner: KCell<Option<ThreadPtr>, WaitQueueLockClass>,
    /// A pointer to a thread (which _must_ be a current member of this owned wait queue's)
    /// collection which holds the current inherited scheduler state storage for
    /// this wait queue.
    ///
    /// Anytime that a thread is added to this queue, if the collection was
    /// empty, then the thread added becomes the new location for the storage.
    ///
    /// Anytime that a thread is removed from this queue, if the thread being
    /// removed was the active location of the storage, then a new thread needs to
    /// be selected and the values moved into the new storage location.
    ///
    /// The primary purpose of this indirection is to keep the `OwnedWaitQueue` object
    /// relatively-lightweight. The only time that a wait queue has defined
    /// inherited scheduler state is when there are one or more threads blocked in
    /// the queue, so storing this bookkeeping in a blocked thread object seems
    /// reasonable.
    ///
    /// TODO(johngro): An alternative approach would be to copy the token-ante
    /// system used by Theads and FutexContext.
    ///
    /// Pros: Easier to reason about code and reduced risk of accidental
    ///       use-after-free.  Also, no need to copy bookkeeping from one thread to
    ///       another when the currently active thread leaves the OwnedWaitQueue.
    /// Cons: Storage of the free tokens would require some central pool system
    ///       which would act as a central choke point, which might become a
    ///       scalability issue on systems where the processor count is high.
    // Safety invariant: `None` when `base`'s collection is empty, or points to the
    // `inherited_scheduler_state_storage` of a `Thread` currently blocked in `base`'s collection,
    // whenever `base`'s lock is not held. While the lock is held, it may transiently point to the
    // storage of a thread which was just removed from the collection: between that thread's
    // removal and the matching `update_sched_state_storage_thread_removed` call, and while wake
    // and requeue locking operations have temporarily removed locked waiters from the collection
    // (they return the waiters before releasing the lock). Accessed only through
    // `ChainLockProof<'_, OwnedWaitQueue>::inherited_scheduler_state_storage{,_mut}`.
    inherited_scheduler_state_storage:
        KCell<Option<NonNull<WaitQueueInheritedSchedulerState>>, WaitQueueLockClass>,
}

// `WaitQueueBase` downcasts to `OwnedWaitQueue` via pointer cast when `magic == OWNED_MAGIC`,
// relying on `base` residing at offset 0.
static_assert!(offset_of!(OwnedWaitQueue, base) == 0);

// SAFETY: `OwnedWaitQueue` has no thread-local ownership invariants: its `ThreadPtr` and `NonNull`
// fields refer to kernel-global objects which are not tied to the creating CPU or thread, so
// ownership of a pinned `OwnedWaitQueue` can be transferred across threads.
unsafe impl Send for OwnedWaitQueue {}
// SAFETY: All interior mutations to `OwnedWaitQueue` fields (`base.collection`, `dll_node`,
// `owner`, and `inherited_scheduler_state_storage`) through shared references occur inside
// `UnsafeCell`s (`KCell` or `DoublyLinkedListNode`) and are synchronized by the embedded
// `WaitQueueBase`'s `ChainLock` (and, for `dll_node`, the owning `Thread`'s `ChainLock`).
unsafe impl Sync for OwnedWaitQueue {}

impl Deref for OwnedWaitQueue {
    type Target = WaitQueueBase;

    #[inline]
    fn deref(&self) -> &Self::Target {
        // SAFETY: `OwnedWaitQueue` is `#[repr(C)]` with `base: WaitQueueBase` at offset 0.
        // Note: under Stacked Borrows, the returned reference only has provenance over the
        // `WaitQueueBase` bytes, however it is derived, so downcasting it back to an
        // `OwnedWaitQueue` relies on Tree Borrows-style `container_of` semantics. Code which needs
        // to downcast should keep a pointer derived from the `OwnedWaitQueue` (see
        // `OwnedWaitQueue::downcast_ptr`).
        unsafe { &*core::ptr::from_ref(self).cast::<WaitQueueBase>() }
    }
}

// SAFETY: `base.lock` guards `owner` and `inherited_scheduler_state_storage` (the
// `KCell<_, WaitQueueLockClass>` fields) as well as `base.collection`, and `base` is a plain
// field so the same instance is returned every time.
unsafe impl ChainLocked for OwnedWaitQueue {
    type Class = WaitQueueLockClass;

    /// Returns the lock guarding this wait queue (the embedded `WaitQueueBase`'s).
    fn lock(&self) -> &ClassedChainLock<WaitQueueLockClass> {
        self.base.lock()
    }
}

#[pinned_drop]
impl PinnedDrop for OwnedWaitQueue {
    fn drop(self: Pin<&mut Self>) {
        // SAFETY: `drop` has exclusive teardown access to `self`.
        unsafe {
            self.as_ref().get_ref().teardown();
        }
    }
}

/// Accessors and locked operations for an [`OwnedWaitQueue`] guarded by its lock.
impl ChainLockProof<'_, OwnedWaitQueue> {
    /// Re-expresses this proof as one for the embedded [`WaitQueueBase`] (same lock instance).
    /// `self` is unusable while the returned proof lives.
    #[inline(always)]
    pub(crate) fn as_base(&mut self) -> ChainLockProof<'_, WaitQueueBase> {
        let base: &WaitQueueBase = self.owner();
        // SAFETY: `self` proves `self.owner().lock()` (which is `base.lock()`) is held, and the
        // unique borrow of `self` prevents concurrent use of `self` while the returned proof lives.
        unsafe { ChainLockProof::assume_held_unchecked(base) }
    }

    /// Returns the collection of blocked threads.
    #[inline(always)]
    pub(crate) fn collection(&self) -> &WaitQueueCollection {
        // SAFETY: `self` proves `owner().lock()` (which is `owner().base.lock()`) is held, and
        // that lock guards `base.collection`.
        unsafe { self.owner().base.collection.get(self.token()) }
    }

    /// Returns the collection of blocked threads mutably.
    ///
    /// # Safety
    ///
    /// The caller must maintain the [`OwnedWaitQueue`] safety invariants between
    /// `base.collection` and `inherited_scheduler_state_storage` (including restoring them
    /// before this queue's lock is released, after the transient states which that invariant
    /// permits).
    #[inline(always)]
    pub(crate) unsafe fn collection_mut(&mut self) -> Pin<&mut WaitQueueCollection> {
        let (queue, token) = self.split_mut();
        // SAFETY: As in `collection`; the unique borrow of `self` ensures no other reference to
        // `base.collection` is live. `base.collection` is a `#[pin]` field of the `!Unpin`
        // `WaitQueueBase`, which is only ever constructed in place (`init_with_magic`) and never
        // moved, so the collection stays pinned.
        unsafe { queue.base.collection.get_pinned_mut_locked(token) }
    }

    /// Returns the current owner of this queue, if any.
    #[inline(always)]
    pub(crate) fn owner_thread(&self) -> Option<ThreadPtr> {
        // SAFETY: `self` proves `owner().lock()` is held, and that lock guards `owner`.
        *unsafe { self.owner().owner.get(self.token()) }
    }

    /// Returns the current owner of this queue mutably.
    ///
    /// # Safety
    ///
    /// The caller must maintain the [`OwnedWaitQueue`] safety invariants for `owner` and
    /// `dll_node`:
    /// - Any owner stored must point to a live [`Thread`] whose `owned_wait_queues_` list
    ///   contains this queue.
    /// - `owner` must be `None` when the queue is dropped.
    #[inline(always)]
    pub(crate) unsafe fn owner_thread_mut(&mut self) -> &mut Option<ThreadPtr> {
        let (queue, token) = self.split_mut();
        // SAFETY: As in `owner_thread`; the unique borrow of `self` ensures no other reference to
        // `owner` is live.
        unsafe { queue.owner.get_mut(token) }
    }

    /// Returns the location of the inherited scheduler state storage, if any.
    #[inline(always)]
    pub(crate) fn inherited_scheduler_state_storage(
        &self,
    ) -> Option<NonNull<WaitQueueInheritedSchedulerState>> {
        // SAFETY: `self` proves `owner().lock()` is held, and that lock guards
        // `inherited_scheduler_state_storage`.
        *unsafe { self.owner().inherited_scheduler_state_storage.get(self.token()) }
    }

    /// Returns the location of the inherited scheduler state storage mutably.
    ///
    /// # Safety
    ///
    /// The caller must maintain the [`OwnedWaitQueue`] safety invariant for
    /// `inherited_scheduler_state_storage` (`None` when `base.collection` is empty, or pointing to
    /// the `inherited_scheduler_state_storage` of a [`Thread`] currently blocked in
    /// `base.collection`, apart from the transient states which that invariant permits while this
    /// queue's lock is held).
    #[inline(always)]
    pub(crate) unsafe fn inherited_scheduler_state_storage_mut(
        &mut self,
    ) -> &mut Option<NonNull<WaitQueueInheritedSchedulerState>> {
        let (queue, token) = self.split_mut();
        // SAFETY: `self` proves `owner().lock()` is held, and that lock guards
        // `inherited_scheduler_state_storage`; the unique borrow of `self` ensures no other
        // reference to it is live.
        unsafe { queue.inherited_scheduler_state_storage.get_mut(token) }
    }

    /// Returns `true` if no threads are currently blocked in this wait queue.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.collection().is_empty()
    }

    /// Returns the number of threads currently blocked in this wait queue.
    #[inline]
    pub fn count(&self) -> u32 {
        self.collection().count()
    }

    /// Peeks at the first [`Thread`] in the wait queue collection.
    #[inline]
    pub fn peek_front(&self) -> Option<ThreadPtr> {
        self.collection().peek_front()
    }

    /// Validates the internal invariants of this wait queue.
    #[inline]
    pub fn validate_queue(&self) {
        self.owner().base.debug_assert_magic_check();
        self.collection().validate();
    }

    /// Accessor for the queue's `owner` [`ThreadPtr`].
    #[inline]
    pub fn queue_owner(&self) -> Option<ThreadPtr> {
        self.owner_thread()
    }

    /// Sets the owner of this queue to `owner`.
    ///
    /// # Safety
    ///
    /// The caller must ensure that this queue is not destroyed while it has an owner (the
    /// `OwnedWaitQueue` ownership invariant, checked by `teardown`), since `owner`'s
    /// `owned_wait_queues_` list holds a raw pointer to it.
    #[inline]
    unsafe fn set_owner(&mut self, owner: &mut ChainLockProof<'_, Thread>) {
        // If we are adding an owner to this OWQ, we should be able to assert that
        // it does not currently have one.
        debug_assert!(self.owner_thread().is_none());
        // SAFETY: `self.owner()` is not in any list (it has no owner), and it remains alive while
        // it has an owner (per the caller).
        unsafe {
            owner.owned_wait_queues_mut().push_back_raw(NonNull::from_ref(self.owner()));
        }
        // SAFETY: `owner` now contains this queue in its `owned_wait_queues_` list.
        unsafe {
            *self.owner_thread_mut() = Some(ThreadPtr::from(owner.owner()));
        }
    }

    /// Resets the owner of this queue from `owner` to `None`. We need to be holding both the
    /// queue's lock and the owner's lock to do this.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `owner` is the current owner of this queue.
    #[inline]
    unsafe fn reset_owner(&mut self, owner: &mut ChainLockProof<'_, Thread>) {
        debug_assert!(same_thread(self.owner_thread(), Some(owner.owner())));
        // SAFETY: `self.owner()` is a member of `owner`'s `owned_wait_queues_` list (it is the
        // owner, per the caller).
        unsafe {
            owner.owned_wait_queues_mut().erase(self.owner());
        }
        // SAFETY: This queue has been removed from `owner`'s `owned_wait_queues_` list.
        unsafe {
            *self.owner_thread_mut() = None;
        }
    }
}

impl OwnedWaitQueue {
    pub const OWNED_MAGIC: u32 = OWNED_MAGIC;

    /// In-place pinned initializer for `OwnedWaitQueue`.
    pub fn init() -> impl PinInit<Self, Infallible> {
        pin_init::pin_init!(Self {
            // SAFETY: `OWNED_MAGIC` is the valid magic value for the `base` subobject of an
            // `OwnedWaitQueue`.
            base <- unsafe { WaitQueueBase::init_with_magic(OWNED_MAGIC) },
            dll_node: DoublyLinkedListNode::new(),
            owner: KCell::new(None),
            inherited_scheduler_state_storage: KCell::new(None),
        })
    }

    /// Returns a raw mutable pointer to this `OwnedWaitQueue` as `*mut c_void`.
    #[inline]
    pub fn as_ptr(&self) -> *mut c_void {
        core::ptr::from_ref(self).cast_mut().cast()
    }

    /// Returns a default no-op [`DefaultWakeHooks`] instance.
    #[inline]
    pub(crate) const fn default_wake_hooks() -> DefaultWakeHooks {
        DefaultWakeHooks
    }

    /// Tears down an owned wait queue.
    ///
    /// # Safety
    ///
    /// The caller must ensure that this wait queue is being destroyed with no concurrent accesses.
    unsafe fn teardown(&self) {
        // SAFETY: `self`'s lock is not held. The caller guarantees that `self` is quiescent
        // (being destroyed with no concurrent accesses), so `owner` cannot change while `proof`
        // is used to read it.
        let proof = unsafe { assume_synchronized_read_only(self) };
        // Something is very very wrong if we have been allowed to destruct while we
        // still have an owner.
        assert!(proof.owner_thread().is_none());
    }

    /// Downcast from a [`WaitQueueBase`] to an [`OwnedWaitQueue`] if possible, using the magic
    /// number to detect the underlying nature of the object. Returns `None` if the object is not
    /// an [`OwnedWaitQueue`].
    ///
    /// The returned pointer is derived from `wq` without forming an intermediate reference, so
    /// it retains `wq`'s provenance.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `wq` points to a live [`WaitQueueBase`], and that if its magic
    /// is [`OWNED_MAGIC`], it is the `base` subobject of an [`OwnedWaitQueue`] and `wq` carries
    /// provenance over the enclosing [`OwnedWaitQueue`].
    #[inline]
    pub(crate) unsafe fn downcast_ptr(wq: NonNull<WaitQueueBase>) -> Option<NonNull<Self>> {
        // SAFETY: The caller guarantees `wq` points to a live `WaitQueueBase`. The temporary
        // reference used to read `magic` does not narrow the provenance of `wq` itself.
        let magic = unsafe { wq.as_ref() }.magic();
        // `base` is at offset 0 of `OwnedWaitQueue` (statically asserted), so for an
        // `OwnedWaitQueue`, `wq` also points to the enclosing object.
        (magic == OWNED_MAGIC).then(|| wq.cast())
    }

    /// Downcast from a [`WaitQueueBase`] to an [`OwnedWaitQueue`] if possible, using the magic
    /// number to detect the underlying nature of the object. Returns `None` if `wq` is `None`, or
    /// if the object is not an [`OwnedWaitQueue`].
    ///
    /// Prefer [`Self::downcast_ptr`] where a raw pointer to the queue is available. Under Stacked
    /// Borrows, a `&WaitQueueBase` only has provenance over the `WaitQueueBase` bytes (however it
    /// was derived), so this downcast relies on Tree Borrows-style `container_of` semantics.
    ///
    /// # Safety
    ///
    /// The caller must ensure that if `wq.magic() == OWNED_MAGIC`, `wq` is the `base` subobject
    /// of a live [`OwnedWaitQueue`] and was derived from a pointer with provenance over the
    /// enclosing [`OwnedWaitQueue`].
    #[inline]
    pub(crate) unsafe fn downcast_to_owq(wq: Option<&WaitQueueBase>) -> Option<&Self> {
        let wq = wq?;
        // SAFETY: `wq` is a live `WaitQueueBase`, and the caller guarantees the provenance
        // requirement if it is the base subobject of an `OwnedWaitQueue`.
        let owq = unsafe { Self::downcast_ptr(NonNull::from(wq)) }?;
        // SAFETY: `owq` is a downcast of the live `wq`, so it is live for the same lifetime.
        Some(unsafe { owq.as_ref() })
    }

    /// Debug assert wrapper which skips the thread analysis checks just to assert that a specific
    /// queue is unowned. Used by `FutexContext`.
    ///
    /// # Safety
    ///
    /// The caller must ensure that no concurrent mutations to `self.owner` can occur for the
    /// duration of this call (for example, `self.lock()` is held or the queue is quiescent in a
    /// pool with no active operations).
    #[inline]
    pub unsafe fn assert_not_owned(&self) {
        // SAFETY: `self`'s lock need not be held. The caller guarantees that `self.owner` cannot
        // be mutated for the duration of this call (`self.lock()` is held, or the queue is
        // quiescent in a pool), and `proof` is only used to read it.
        let proof = unsafe { assume_synchronized_read_only(self) };
        debug_assert!(proof.owner_thread().is_none());
    }

    /// Checks invariants before returning this wait queue to the pool.
    ///
    /// # Safety
    ///
    /// The caller must ensure that no concurrent mutations to `self` can occur for the duration of
    /// this call (for example, `self.lock()` is held or the queue is quiescent in a pool with no
    /// active operations).
    #[inline]
    pub unsafe fn assert_safe_for_pooling(&self) {
        // SAFETY: `self`'s lock need not be held. The caller guarantees that `self` cannot be
        // mutated for the duration of this call (`self.lock()` is held, or the queue is quiescent
        // in a pool), and `proof` is only used to read `owner` and the collection.
        let proof = unsafe { assume_synchronized_read_only(self) };
        debug_assert!(
            proof.owner_thread().is_none(),
            "Cannot recycle an OwnedWaitQueue that has an owner."
        );
        debug_assert!(proof.is_empty(), "Cannot recycle an OwnedWaitQueue that has waiters.");
        debug_assert!(
            !self.dll_node.in_container(),
            "Cannot recycle an OwnedWaitQueue that is owned by a thread."
        );
    }
}
