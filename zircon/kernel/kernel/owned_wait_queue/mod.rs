// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use crate::counters::define_kcounter;
use crate::kconcurrent::{
    Action, ChainLock, ChainLockProof, ChainLockResult, ChainLockTransaction,
    ChainLockTransactionToken, ChainLocked, ClassedChainLock, DONE,
    EAGER_RESCHED_DISABLE_AND_IRQ_SAVE_OPTION, IRQ_SAVE_OPTION, OwnerGuard,
    PREEMPT_DISABLE_AND_IRQ_SAVE_OPTION, TransactionResult, acquire_both_or_backoff,
    assert_no_transaction_active, assert_transaction_active, clt_tag, debug_assert_lock_not_held,
    debug_assert_no_transaction_active,
};
use crate::kernel::deadline::Deadline;
use crate::kernel::scheduler::{
    self, BaseProfile, EffectiveProfile, InheritedProfileValues, PiNode, PiNodeRef,
    SchedDiscipline, SchedDuration, SchedUtilization, SchedWeight,
    WaitQueueInheritedSchedulerState,
};
use crate::kernel::scheduler_state::ThreadStateKind;
use crate::kernel::thread::{PreemptDisabledToken, Thread, ThreadPtr, UnblockList};
use crate::kernel::wait_queue::{
    ForceInheritance, Interruptible, ResourceOwnership, WaitQueueBase, WaitQueueCollection,
    WaitQueueLockClass, assert_in_wait_queue,
};
use core::convert::Infallible;
use core::ffi::c_void;
use core::marker::PhantomData;
use core::mem::{align_of, offset_of, size_of};
use core::ops::Deref;
use core::pin::Pin;
use core::ptr::NonNull;
use fbl::{DoublyLinkedListContainable, DoublyLinkedListNode};
use ksync::KCell;
use pin_init::{PinInit, pin_data, pinned_drop};
use zr::static_assert;
use zx_status::Status;
use zx_types::ZX_ERR_INTERNAL_INTR_KILLED;

// The rest of this module lives in the files below. They were split out of this file
// without changing the code in them. Each is re-exported whole here, and each starts with
// `use super::*;`, so that the module keeps the single namespace it had as one file and
// paths used elsewhere in the kernel still resolve.
mod owner;
mod pi_chain;
mod propagate;
pub use owner::*;
pub(crate) use pi_chain::*;
pub use propagate::*;

#[cfg(ktest)]
mod unit_tests;

/// Magic value identifying an [`OwnedWaitQueue`].
pub const OWNED_MAGIC: u32 = fbl::magic(b"ownq");

/// Returns the raw [`ChainLock`] guarding `node`, for locking operations which cannot be expressed
/// with [`OwnerGuard`]s (such as walking and unwinding PI chains).
///
/// # Safety
///
/// The caller must not use the returned lock to release `node`'s lock while an [`OwnerGuard`] or
/// [`ChainLockProof`] for `node` is live (see [`ClassedChainLock::as_chain_lock`]).
#[inline]
unsafe fn raw_lock<O: ChainLocked + ?Sized>(node: &O) -> &ChainLock {
    let lock: &ClassedChainLock<O::Class> = node.lock();
    // SAFETY: Forwarded from the caller.
    unsafe { lock.as_chain_lock() }
}

/// Mints a proof that `node`'s lock is held, for a lock which is held by the current execution
/// context but is not tracked by an [`OwnerGuard`] (such as the locks of nodes in a PI chain).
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

/// The lists of locked threads selected for waking and requeueing during a
/// [`OwnedWaitQueue::wake_and_requeue`] operation.
#[pin_data]
struct WakeRequeueThreadDetails {
    #[pin]
    wake_threads: ThreadUnblockList,
    #[pin]
    requeue_threads: ThreadUnblockList,
}

impl WakeRequeueThreadDetails {
    #[inline]
    fn init() -> impl PinInit<Self, Infallible> {
        pin_init::pin_init!(Self {
            wake_threads <- ThreadUnblockList::init(),
            requeue_threads <- ThreadUnblockList::init(),
        })
    }
}

/// Details of the locking performed in order to prepare for a
/// [`OwnedWaitQueue::wake_and_requeue`] operation.
#[pin_data]
struct RequeueLockingDetails {
    /// The validated new owner (if any) of the requeue target.
    new_requeue_target_owner: Option<ThreadPtr>,
    /// Opaque identity of the node at which unlocking the new requeue target owner's PI chain
    /// stops; compared by address only and never dereferenced.
    new_requeue_target_owner_stop_point: *const c_void,
    /// Opaque identity of the node at which unlocking the wake queue's old owner's PI chain
    /// stops; compared by address only and never dereferenced.
    old_wake_queue_owner_stop_point: *const c_void,
    /// Opaque identity of the node at which unlocking the requeue target's old owner's PI chain
    /// stops; compared by address only and never dereferenced.
    old_requeue_target_owner_stop_point: *const c_void,
    #[pin]
    threads: WakeRequeueThreadDetails,
}

impl RequeueLockingDetails {
    #[inline]
    fn init() -> impl PinInit<Self, Infallible> {
        pin_init::pin_init!(Self {
            new_requeue_target_owner: None,
            new_requeue_target_owner_stop_point: core::ptr::null(),
            old_wake_queue_owner_stop_point: core::ptr::null(),
            old_requeue_target_owner_stop_point: core::ptr::null(),
            threads <- WakeRequeueThreadDetails::init(),
        })
    }
}

/// A structure which holds the state of the queue as observed just before the queue lock was
/// dropped. Used by futex and kernel mutex implementations to update their bookkeeping before
/// unwinding after a wake operation.
#[repr(C)]
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct WakeThreadsResult {
    /// The number of threads woken from the wait queue.
    pub woken: u32,
    /// The number of threads still waiting in the wait queue after the wake operation.
    pub still_waiting: u32,
    /// The owner of the wait queue as observed at the end of the wake operation.
    ///
    /// # Safety Note
    ///
    /// For [`OwnedWaitQueue::wake_threads`], [`OwnedWaitQueue::wake_thread_and_assign_owner`], and
    /// [`OwnedWaitQueue::wake_and_requeue`], the queue lock and [`ChainLockTransaction`] have
    /// already been released by the time [`WakeThreadsResult`] is returned. Consequently, `owner`
    /// is only a historical snapshot: the thread may have exited and been destroyed unless the
    /// caller independently guarantees it remains alive. Do not call [`ThreadPtr::as_ref`] on
    /// `owner` without an independent liveness guarantee.
    pub owner: Option<ThreadPtr>,
}

impl Default for WakeThreadsResult {
    #[inline]
    fn default() -> Self {
        Self { woken: 0, still_waiting: 0, owner: None }
    }
}

/// Behavior control for wake/requeue operations.
#[repr(i32)]
#[derive(Debug, Copy, Clone, Hash, PartialEq, Eq)]
pub enum WakeOption {
    None,
    AssignOwner,
}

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

/// The result of [`ChainLockProof::try_lock_one_waiter_locked`].
enum LockOneWaiterResult {
    /// The front waiter was approved by the wake hooks and its lock was acquired; it is still
    /// queued in the wait queue.
    Locked(ThreadPtr),
    /// The queue is empty, or the wake hooks rejected the front waiter.
    NoneToWake,
    /// Acquiring the front waiter's lock requires the transaction to back off.
    Backoff,
}

/// Holds the lock of an [`OwnedWaitQueue`] acquired by
/// [`OwnedWaitQueue::lock_for_wake_one_or_backoff`], until it is consumed by
/// [`OwnedWaitQueue::dequeue_one_and_release_locked`].
///
/// Dropping a `WakeOneGuard` without consuming it violates the contract of
/// [`OwnedWaitQueue::lock_for_wake_one_or_backoff`]: `Drop` releases only the queue's lock, and
/// leaks the locks of the queue's downstream PI chain and of the locked waiter (if any).
///
/// Unlike [`OwnerGuard<'a, OwnedWaitQueue>`], which stores `&'a OwnedWaitQueue`, this guard refers
/// to the queue through a raw pointer, so passing it by value into a function does not create a
/// `[fn entry]`-protected reference to the queue which would remain protected until that function
/// returns, after the queue's lock has been released and the queue may have been deallocated.
/// See "Memory model" on [`OwnedWaitQueue::dequeue_one_and_release_locked`].
///
/// The lifetime `'a` still ties the guard to the borrows of the queue and the transaction token
/// at compile time, as with [`OwnerGuard`].
#[must_use = "if unused, the queue's ChainLock will immediately be released"]
pub(crate) struct WakeOneGuard<'a> {
    // Safety invariant: `queue` points to a live `OwnedWaitQueue` whose lock is held by the
    // active transaction (associated with `clt_token`), and this guard is responsible for
    // releasing it.
    queue: NonNull<OwnedWaitQueue>,
    // A reference to a zero-sized token, so retagging it protects no memory.
    clt_token: &'a ChainLockTransactionToken,
    _queue: PhantomData<&'a OwnedWaitQueue>,
}

impl<'a> WakeOneGuard<'a> {
    /// Takes responsibility for releasing the queue's lock held by `guard`.
    #[inline(always)]
    fn new(
        guard: OwnerGuard<'a, OwnedWaitQueue>,
        clt_token: &'a ChainLockTransactionToken,
    ) -> Self {
        let queue: &'a OwnedWaitQueue = guard.into_unguarded();
        queue.lock().assert_held(clt_token);
        Self { queue: NonNull::from(queue), clt_token, _queue: PhantomData }
    }

    /// Consumes the guard without releasing the queue's lock, transferring responsibility for
    /// releasing it to the caller, and returns the queue.
    #[inline(always)]
    fn into_raw(self) -> NonNull<OwnedWaitQueue> {
        let queue = self.queue;
        // Skip `Drop`, which would release the lock.
        core::mem::forget(self);
        queue
    }
}

impl Drop for WakeOneGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        // SAFETY: Per the type's invariant, `self.queue`'s lock is held by the active transaction
        // and this guard is responsible for releasing it. `&mut self` refers to the guard rather
        // than the queue, and the queue is not accessed after this call.
        unsafe { OwnedWaitQueue::release_lock_raw(self.queue, self.clt_token) };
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

/// Locked operations for an [`OwnedWaitQueue`] guarded by its lock.
impl ChainLockProof<'_, OwnedWaitQueue> {
    /// Attempts to obtain all of the thread/PI locks needed for a `wake_threads` operation while
    /// already holding this queue's lock.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    /// - The active transaction has not yet been finalized, and no locks in `self.owner()`'s
    ///   downstream PI chain or waiter threads are already held, and no proof or guard for any
    ///   node in that chain or any waiter thread in `self.owner()` is live.
    /// - `unblock_list` is empty.
    /// - If this call returns `true`, the caller must finalize the transaction and process
    ///   `unblock_list` via [`Self::wake_threads_locked`] on `self.owner()` before ending the
    ///   transaction (and must not drop `unblock_list` while non-empty).
    #[must_use]
    pub(crate) unsafe fn lock_for_wake_operation_locked<H: IWakeRequeueHook + ?Sized>(
        &mut self,
        max_wake: u32,
        wake_hooks: &mut H,
        unblock_list: Pin<&mut ThreadUnblockList>,
        clt_token: &ChainLockTransactionToken,
    ) -> bool {
        assert_transaction_active(clt_token);
        // TODO(https://fxbug.dev/333747818): Find a good way to assert that
        // `max_wake` is greater than zero while still supporting a zero count coming
        // from the futex APIs (zx_futex_wake and zx_futex_requeue).

        // If we have an owner, locking the path starting from it.  We are either going
        // to set the ownership of this queue to (singular) thread that we wake, or
        // we are going to be removing ownership entirely.  Either way, we need to
        // hold the locks along the path of the existing owner (if any).
        // SAFETY: Forwarded from the caller.
        let lock_res = unsafe { OwnedWaitQueue::lock_pi_chain(self, clt_token) };
        if lock_res == ChainLockResult::Backoff {
            return false;
        }
        debug_assert!(lock_res == ChainLockResult::Ok);

        // Lock as many threads as we can, moving them out of our wait collection
        // and onto a temporary unblock list as we go.
        // SAFETY: Forwarded from the caller.
        let locked = unsafe {
            self.lock_and_make_waiter_list_locked(max_wake, wake_hooks, unblock_list, clt_token)
        };

        // If we failed to lock the set of threads to wake, then we need to back off
        // and try again.  Drop the locks we obtained starting from our owner (if
        // any).
        if !locked {
            // SAFETY: The chain starting from `self.owner_thread()` was locked by `lock_pi_chain`
            // above.
            unsafe { self.unlock_owner_pi_chain_locked(clt_token) };
            return false;
        }

        // Success!  We now have all of the locks we need; the list of threads we have locked and
        // now need to wake has been populated.
        true
    }

    /// Unlocks the PI chain starting from `self.owner_thread()`, if any.
    ///
    /// # Safety
    ///
    /// The caller must ensure that the PI chain starting from `self.owner_thread()` (if `Some`) is
    /// locked by the active transaction, and that no [`ChainLockProof`] or [`OwnerGuard`] for any
    /// node in `self`'s downstream PI chain (other than `self`) is live or used during or after
    /// the call (as required by [`OwnedWaitQueue::unlock_pi_chain_common`]).
    #[inline(always)]
    unsafe fn unlock_owner_pi_chain_locked(&self, clt_token: &ChainLockTransactionToken) {
        if let Some(owner) = self.owner_thread() {
            // SAFETY: The owner of a queue is a live thread which cannot change while this
            // queue's lock is held.
            let owner: &Thread = unsafe { owner.as_ref() };
            owner.lock().assert_acquired(clt_token);
            // SAFETY: Forwarded from the caller.
            unsafe {
                OwnedWaitQueue::unlock_pi_chain_common(owner, core::ptr::null(), clt_token);
            }
        }
    }

    /// Tries to lock the single highest-priority waiter thread in place (without removing it from
    /// the collection) if `hooks.allow` permits waking it.
    ///
    /// Returns [`LockOneWaiterResult::Locked`] if a waiter was approved and locked,
    /// [`LockOneWaiterResult::NoneToWake`] if the queue is empty or `hooks.allow` rejected the
    /// front waiter, or [`LockOneWaiterResult::Backoff`] if acquiring the waiter's lock required
    /// backing off.
    ///
    /// # Safety
    ///
    /// The caller must ensure that the transaction is not finalized, that no waiter thread locks
    /// are currently held, and that no proof or guard for any waiter thread in `self` is live.
    #[inline(always)]
    unsafe fn try_lock_one_waiter_locked<H: IWakeRequeueHook + ?Sized>(
        &mut self,
        hooks: &mut H,
        clt_token: &ChainLockTransactionToken,
    ) -> LockOneWaiterResult {
        let Some(t_ptr) = self.peek_front() else {
            return LockOneWaiterResult::NoneToWake;
        };
        // SAFETY: `t_ptr` is blocked in this queue, and cannot exit while this queue's lock is
        // held.
        let t: &Thread = unsafe { t_ptr.as_ref() };

        let allow = {
            // SAFETY: `t`'s lock is not held. `t` is blocked in this queue, whose lock is held
            // (proven by `self`), and a blocked thread's wait queue state cannot change without
            // also holding that lock. `t_proof` is only used for those reads.
            let t_proof = unsafe { assume_synchronized_read_only(t) };
            assert_in_wait_queue(&t_proof, &self.as_base());
            // SAFETY: `t` is blocked in `self`, whose lock is held by the active transaction.
            unsafe { hooks.allow(t) }
        };
        if !allow {
            return LockOneWaiterResult::NoneToWake;
        }

        // SAFETY: No proof or guard for `t` is live (per the caller, and `t_proof` above has been
        // dropped).
        if !unsafe { raw_lock(t) }.acquire_or_backoff(clt_token) {
            core::hint::cold_path();
            return LockOneWaiterResult::Backoff;
        }

        LockOneWaiterResult::Locked(t_ptr)
    }

    /// Tries to lock a set of up to `max_count` threads to wake, placing them in `res` and back
    /// into the collection on success.
    ///
    /// # Safety
    ///
    /// The caller must ensure that the transaction is not finalized, that no waiter thread locks
    /// are held, that no proof or guard for any waiter thread in `self` is live, and that `res`
    /// is empty.
    unsafe fn lock_and_make_waiter_list_locked<H: IWakeRequeueHook + ?Sized>(
        &mut self,
        max_count: u32,
        hooks: &mut H,
        mut res: Pin<&mut ThreadUnblockList>,
        clt_token: &ChainLockTransactionToken,
    ) -> bool {
        debug_assert!(res.is_empty());
        if max_count == 0 {
            return true;
        }
        if max_count == 1 {
            // Fast path for waking a single thread: lock the front waiter in place without
            // removing it from and immediately reinserting it into the WAVL collection.
            // SAFETY: Forwarded from the caller.
            return match unsafe { self.try_lock_one_waiter_locked(hooks, clt_token) } {
                LockOneWaiterResult::Locked(t_ptr) => {
                    // SAFETY: `t_ptr` is live and locked by `try_lock_one_waiter_locked`, and is
                    // blocked in this queue so it is not in any unblock list.
                    unsafe { res.as_mut().push_back_ptr(t_ptr) };
                    true
                }
                LockOneWaiterResult::NoneToWake => true,
                LockOneWaiterResult::Backoff => false,
            };
        }

        // Try to lock a set of threads to wake.  If we succeeded, make sure we place
        // them back into the collection before returning.
        // SAFETY: Forwarded from the caller.
        let locked = unsafe {
            self.try_lock_and_make_waiter_list_locked(max_count, hooks, res.as_mut(), clt_token)
        };
        if locked {
            for t in res.iter() {
                // SAFETY: Every thread in `res` is live and was locked by
                // `try_lock_and_make_waiter_list_locked`.
                let t: &Thread = unsafe { t.as_ref() };
                t.lock().assert_held(clt_token);
                // SAFETY: `t` was removed from the collection by
                // `try_lock_and_make_waiter_list_locked` and is being put back.
                unsafe {
                    self.collection_mut().insert(&mut assume_locked(t));
                }
            }
        }

        locked
    }

    /// Tries to lock the sets of threads to wake and to requeue, placing them in `ret` and back
    /// into the collection on success.
    ///
    /// # Safety
    ///
    /// The caller must ensure that the transaction is not finalized, that no waiter thread locks
    /// are held, and that the lists in `ret` are empty.
    #[allow(clippy::too_many_arguments)]
    unsafe fn lock_and_make_wake_requeue_thread_lists_locked<
        WH: IWakeRequeueHook + ?Sized,
        RH: IWakeRequeueHook + ?Sized,
    >(
        &mut self,
        max_wake_count: u32,
        wake_hooks: &mut WH,
        max_requeue_count: u32,
        requeue_hooks: &mut RH,
        ret: Pin<&mut WakeRequeueThreadDetails>,
        clt_token: &ChainLockTransactionToken,
    ) -> bool {
        let mut ret = ret.project();
        // Start by trying to lock the set of threads to wake.
        // SAFETY: Forwarded from the caller.
        if !unsafe {
            self.try_lock_and_make_waiter_list_locked(
                max_wake_count,
                wake_hooks,
                ret.wake_threads.as_mut(),
                clt_token,
            )
        } {
            return false;
        }

        // Success!  The threads we have selected for waking have been temporarily
        // removed from the wake-queue, allowing us to now select the set of threads
        // to requeue.  If we fail, make sure we unlock the threads we selected for
        // wake and return them to the collection.
        // SAFETY: Forwarded from the caller.
        if !unsafe {
            self.try_lock_and_make_waiter_list_locked(
                max_requeue_count,
                requeue_hooks,
                ret.requeue_threads.as_mut(),
                clt_token,
            )
        } {
            // SAFETY: The threads in `ret.wake_threads` were locked and removed from the
            // collection above.
            unsafe {
                self.unlock_and_clear_waiter_list_locked(ret.wake_threads.as_mut(), clt_token)
            };
            return false;
        }

        // Success, we have managed to lock both sets of threads.  Add them back to
        // the collection before proceeding.
        for list in [ret.wake_threads.as_ref(), ret.requeue_threads.as_ref()] {
            for t in list.iter() {
                // SAFETY: Every thread in `list` is live and was locked above.
                let t: &Thread = unsafe { t.as_ref() };
                t.lock().assert_held(clt_token);
                // SAFETY: `t` was removed from the collection above and is being put back.
                unsafe {
                    self.collection_mut().insert(&mut assume_locked(t));
                }
            }
        }

        true
    }

    /// Tries to lock up to `max_count` threads, removing them from the collection and placing them
    /// on `list`. On failure, every thread this call placed on `list` is unlocked and returned to
    /// the collection, and `list` is left empty.
    ///
    /// # Safety
    ///
    /// The caller must ensure that the transaction is not finalized, that no waiter thread locks
    /// are held, that `list` is empty on entry, and that on success, the threads moved onto `list`
    /// are returned to the collection before this queue's lock is released.
    unsafe fn try_lock_and_make_waiter_list_locked<H: IWakeRequeueHook + ?Sized>(
        &mut self,
        max_count: u32,
        hooks: &mut H,
        mut list: Pin<&mut ThreadUnblockList>,
        clt_token: &ChainLockTransactionToken,
    ) -> bool {
        debug_assert!(list.is_empty());
        // Lock as many threads as we can, placing them on a temporary unblock list as
        // we go.  We remove the threads from the collection as we go, but we do not
        // remove the bookkeeping (see the note on optimization below).

        // TODO(johngro): Figure out a way to optimize this.
        //
        // We need to go over the wait queue and select the "next N best threads to
        // wake up".  The total order of the wait queue, however, is complicated.
        // Which thread is the "best" thread depends on what time it is, if there are
        // deadline threads in the queue, and whether or not that thread's deadline is
        // in the future or the past.
        //
        // The queue is arranged to make it easy to find the "best thread to wake"
        // quickly, but is not arranged to easily iterate in the proper order (best to
        // worst to wake) based on a given time.
        //
        // One way around this is to simply remove the threads from the collection as
        // we lock then, and then peek again using the same `now` time as before.
        // There are two annoying issues with this, however.  If we fail to grab the
        // locks, we now have to drop all of the locks and put the threads back into
        // the collection as we unwind.  This is a lot of pointless re-balancing of
        // the tree structure for no good reason.
        //
        // The second issue is currently that OWQ code involved in waking and
        // requeueing threads expects those threads to be a proper member of the
        // collection, right up until the point that the threads are actually woken or
        // transferred to another queue.  This allows for some optimizations ("I don't
        // need to propagate X because there are now no more waiters") as well as some
        // heavy-duty debug checks (I can add up the IPVs of all the threads in the
        // queue, and it should equal my current IPV totals) which become confused if
        // we have speculatively removed threads from the collection before actually
        // removing them and their bookkeeping (something which requires all of the
        // locks to be held).
        //
        // So, for now, we have a solution which is basically the worst-of-all-worlds.
        // During the locking, we _do_ actually remove the threads from the wait queue
        // collection as we add them into our temporary unblock list.  If we fail and
        // need to unwind, we need to unlock and put the threads back into the
        // collection. But, _additionally_, if we succeed, we need to go over the list
        // again and put the threads back into the collection, only so the rest of the
        // OWQ can take them back out again at the proper point in time.
        //
        // Ideally, we would find an efficient wait to optimize the iteration of the
        // queue given a specific time so that we didn't have to fall back on such
        // heavy handed approaches.  Failing that, it might be best to special case
        // various scenarios.  The most common scenarios are ones where we wake either
        // a single thread (in which case the search works fine), or all of the
        // threads, in which case the enumeration order is less important, although
        // could cause some scheduler thrash if done in the wrong order.
        // Additionally, the total order is just the enumeration order of the tree if
        // all of the deadline threads have absolute deadlines in the future (this
        // includes where there are no deadline threads in the queue), so that is a
        // simple case as well.  The only tricky case is when there exist deadline
        // threads in the queue whose deadline is in the past, and we want to wake
        // more than one thread.
        //
        for _count in 0..max_count {
            let Some(t) = self.peek_front() else {
                break;
            };
            // SAFETY: `t` is blocked in this queue, and cannot exit while this queue's lock is
            // held.
            let t: &Thread = unsafe { t.as_ref() };

            // Does our caller approve of this thread?  If not, stop here.
            let stop = {
                // This lock is not actually held, but the wait queue state of `t` cannot change
                // while it is a member of this queue and this queue's lock is held, which allows
                // read-only access (for `assert_in_wait_queue` and `hooks.allow`).
                // SAFETY: `t`'s lock is not held. `t` is blocked in this queue, whose lock is
                // held (proven by `self`), and a blocked thread's wait queue state cannot change
                // without also holding that lock. `t_proof` is only used for those reads.
                let t_proof = unsafe { assume_synchronized_read_only(t) };
                assert_in_wait_queue(&t_proof, &self.as_base());
                // SAFETY: `t` is blocked in `self`, whose lock is held by the active transaction.
                !unsafe { hooks.allow(t) }
            };

            if stop {
                break;
            }

            // We need to back off.  Drop any locks we have acquired so far.
            // SAFETY: No proof or guard for `t` is live.
            if !unsafe { raw_lock(t) }.acquire_or_backoff(clt_token) {
                if !list.is_empty() {
                    // SAFETY: The threads in `list` were locked and removed from the collection
                    // by this call.
                    unsafe { self.unlock_and_clear_waiter_list_locked(list.as_mut(), clt_token) };
                }
                return false;
            }

            // Cycles should be impossible at this point, and we now hold the lock; add the
            // thread to the list of threads we have locked.  Then, move on to locking more
            // threads if we need to.
            // SAFETY: `t`'s lock was just acquired, and `t` is a member of the collection. It is
            // returned to the collection before this queue's lock is released, either by this call
            // (on failure) or by the caller (on success), which the `OwnedWaitQueue` storage
            // invariant permits. `t` is not in any unblock list while it is blocked in this queue.
            unsafe {
                self.collection_mut().remove(&mut assume_locked(t));
                list.as_mut().push_back(t);
            }
        }

        // Success!  Do not attempt to put our threads back just yet.  If we are
        // making two lists for a `wake_and_requeue` operation, we need to keep the
        // threads we have selected for wake out of the collection while we select the
        // threads for requeue.
        true
    }

    /// Unlocks each thread on `list`, placing it back into the collection and clearing the list.
    ///
    /// # Safety
    ///
    /// The caller must ensure that every thread on `list` was locked and removed from this queue's
    /// collection by [`Self::try_lock_and_make_waiter_list_locked`].
    unsafe fn unlock_and_clear_waiter_list_locked(
        &mut self,
        mut list: Pin<&mut ThreadUnblockList>,
        clt_token: &ChainLockTransactionToken,
    ) {
        // If we encountered a back-off error, we need to unlock each thread we had on
        // our list, placing threads back into the collection and clearing the list as
        // we go.
        while let Some(t) = list.as_mut().pop_front() {
            // SAFETY: Every thread on the list is live and locked (per the caller).
            let t: &Thread = unsafe { t.as_ref() };
            t.lock().assert_acquired(clt_token);
            // SAFETY: `t` is locked and was removed from the collection (per the caller).
            unsafe {
                self.collection_mut().insert(&mut assume_locked(t));
            }
            // SAFETY: `t`'s lock is held and no proof or guard for it is live.
            unsafe { raw_lock(t) }.release(clt_token);
        }
    }

    /// Dequeues a locked waiter `t` from `self`, propagates the PI removal, and assigns `t` as the
    /// new owner of `self` if `option == WakeOption::AssignOwner` and waiters remain.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `t` is live, locked by the finalized transaction `clt_token`
    /// with no other proof, guard, or scheduler/storage borrow for `t` or `self.owner()` live, and
    /// blocked in `self.owner()`, that `self.owner_thread()` is `None`, and that interrupts and
    /// preemption are disabled with no scheduler `queue_lock_` held on the current CPU.
    #[inline(always)]
    unsafe fn dequeue_waiter_and_update_pi_locked<H: IWakeRequeueHook + ?Sized>(
        &mut self,
        t: &Thread,
        wake_hooks: &mut H,
        option: WakeOption,
        force_inheritance: ForceInheritance,
        clt_token: &ChainLockTransactionToken,
        preempt_disabled_token: &PreemptDisabledToken,
    ) {
        t.lock().assert_acquired(clt_token);
        {
            // SAFETY: `t`'s lock is held and no other proof or guard for it is live.
            let mut t_proof = unsafe { assume_locked(t) };

            // Call the user's hook, allowing them to maintain any internal bookkeeping
            // they need to maintain.
            wake_hooks.on_wake_or_requeue(&mut t_proof);

            // Remove this thread from our collection, then remove its contributions to
            // our IPVs.
            let old_target_ep = self.has_deadline_pressure().then(|| self.get_effective_profile());
            // SAFETY: `t` is blocked in this queue, and the storage is updated below.
            unsafe { self.as_base().dequeue(&mut t_proof, Ok(())) };
            // SAFETY: `t` was just removed from this queue. Per `# Safety`,
            // `self.owner_thread().is_none()`, so `self` has no downstream PI chain: there are no
            // further nodes downstream of `self` whose locks must be held, and the locks of `t`
            // and `self` are proven held by `t_proof` and `self`.
            unsafe {
                OwnedWaitQueue::begin_propagate_thread_owq(
                    &mut t_proof,
                    self,
                    REMOVE_SINGLE_EDGE_OP,
                    force_inheritance,
                    old_target_ep.as_ref(),
                    clt_token,
                    preempt_disabled_token,
                );
            }
            // SAFETY: `t` was just removed from this queue's collection.
            unsafe { self.update_sched_state_storage_thread_removed(&mut t_proof) };
        }

        // If we still have blocked threads, and we are supposed to make this thread
        // our owner, do so now.  We removed our existing owner at the start of this
        // operation, and it is illegal to attempt to wake multiple threads and make
        // them each our owner, so our owner should still be `None`.
        //
        // TODO(johngro): We may need a tweak to the propagation.  Our thread is in
        // an intermediate state right now.  It has been removed from its wait
        // queue, but its state is still blocked since it has not been through
        // `scheduler::unblock` yet.  The easiest thing to do might be to just
        // directly assign our IPVs from our current wait queue stats and set owner
        // directly.
        //
        // Note that when `t` is woken by `OwnedWaitQueue::wake_one_and_release_locked` (e.g. via
        // `wake_thread_and_assign_owner`), this intermediate state (`t` owns `self` while still
        // blocked) persists after `self`'s lock is released, until `scheduler::unblock` releases
        // `t`'s lock. This is safe: any operation which walks or modifies the PI chain through
        // `t` must acquire `t`'s lock, which the finalized transaction holds until then.
        if !self.is_empty() && (option == WakeOption::AssignOwner) {
            debug_assert!(self.owner_thread().is_none());
            // SAFETY: `t`'s lock is held, and it is not blocked in any queue, so it has no
            // downstream PI chain.
            unsafe { self.assign_owner_internal(Some(t), clt_token, preempt_disabled_token) };
        }
    }

    /// Validates post-wake ownership and scheduler state storage invariants and returns the
    /// [`WakeThreadsResult`].
    #[inline(always)]
    fn finish_wake_locked(&mut self, woken: u32, option: WakeOption) -> WakeThreadsResult {
        // If our `WakeOption` was `None`, we should no longer have an owner.  Otherwise,
        // it was `AssignOwner`, in which case we should only have an owner if we still
        // have blocked threads.
        debug_assert!(
            ((option == WakeOption::None) && self.owner_thread().is_none())
                || ((option == WakeOption::AssignOwner)
                    && (!self.is_empty() || self.owner_thread().is_none()))
        );

        self.validate_sched_state_storage();
        WakeThreadsResult { woken, still_waiting: self.count(), owner: self.owner_thread() }
    }

    /// Wakes the locked `threads` from this wait queue while already holding the queue lock.
    ///
    /// The PI-chain locks and the locks of the threads in `threads` are released as the threads
    /// are unblocked, while `self.owner().lock()` remains held.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    /// - Every thread in `threads` is live, locked by the active transaction, and blocked in
    ///   `self.owner()`'s collection, and the PI chain downstream of `self.owner()` (starting from
    ///   its current owner, if any) is locked by the active transaction. This is the state
    ///   produced by a successful [`OwnedWaitQueue::lock_for_wake_operation_or_backoff`] or
    ///   [`Self::lock_for_wake_operation_locked`] on `self.owner()` in the current transaction
    ///   (or, for its wake list, by `OwnedWaitQueue::lock_for_requeue_operation_or_backoff`), with
    ///   no intervening modifications to `self.owner()`, `threads`, or the acquired locks.
    /// - For every thread in `threads`, no `&mut Thread`, [`ChainLockProof<'_, Thread>`], or
    ///   [`OwnerGuard<'_, Thread>`] is live across this call, and no `&Thread` is live across this
    ///   call unless the caller otherwise keeps that thread alive.
    /// - No [`ThreadPtr`] to a woken thread (including [`WakeThreadsResult::owner`] when
    ///   `option == WakeOption::AssignOwner`) is dereferenced after this call unless the caller
    ///   otherwise keeps that thread alive.
    /// - The active transaction has been finalized via
    ///   [`ChainLockTransaction::finalize`](crate::kconcurrent::ChainLockTransaction::finalize),
    ///   interrupts and preemption are disabled, no scheduler `queue_lock_` is held on the current
    ///   CPU, and no conflicting borrow of `SchedulerState`, `inherited_scheduler_state_storage`
    ///   `KCell`, or `WaitQueueInheritedSchedulerState` exists across the call for `self.owner()`,
    ///   its downstream PI chain, or `threads`.
    /// - If `option == WakeOption::AssignOwner`, `threads` contains at most one thread.
    pub(crate) unsafe fn wake_threads_locked<H: IWakeRequeueHook + ?Sized>(
        &mut self,
        mut threads: Pin<&mut ThreadUnblockList>,
        wake_hooks: &mut H,
        option: WakeOption,
        force_inheritance: ForceInheritance,
        clt_token: &ChainLockTransactionToken,
        preempt_disabled_token: &PreemptDisabledToken,
    ) -> WakeThreadsResult {
        assert_transaction_active(clt_token);
        preempt_disabled_token.assert_held();
        debug_assert!(self.owner().magic() == OWNED_MAGIC);
        debug_assert!(option != WakeOption::AssignOwner || threads.iter().nth(1).is_none());
        let mut woken: u32 = 0;

        // Start by removing any existing owner.  We will either wake a thread and make
        // it the new owner, or we are simply going to remove the owner entirely.
        // SAFETY: Forwarded from the caller.
        unsafe { self.clear_and_unlock_owner_locked(clt_token, preempt_disabled_token) };

        // Now wake all of the threads we had selected
        while let Some(t) = threads.as_mut().pop_front() {
            // SAFETY: `t` is live, locked by the finalized transaction, and blocked in
            // `self.owner()` with no other proof or guard for it live (per the caller).
            // `self.owner_thread()` is `None`: `clear_and_unlock_owner_locked` cleared it above,
            // and it stays `None` on every iteration, since `dequeue_waiter_and_update_pi_locked`
            // only assigns an owner when `option == WakeOption::AssignOwner`, in which case
            // `threads` contains at most one thread (per the caller, and debug-asserted above).
            // The temporary `&Thread` ends when `dequeue_waiter_and_update_pi_locked` returns,
            // before `scheduler::unblock` releases `t`'s lock below.
            unsafe {
                self.dequeue_waiter_and_update_pi_locked(
                    t.as_ref(),
                    wake_hooks,
                    option,
                    force_inheritance,
                    clt_token,
                    preempt_disabled_token,
                );
            }

            // Finally, unblock the thread, drop its lock in the process.
            // SAFETY: `t` is non-idle (it was blocked in this queue) and was dequeued above with
            // its lock held by the active, finalized transaction `clt_token` and no conflicting
            // reference, guard, or proof live (per the caller); interrupts are disabled by the
            // active transaction `clt_token` and local preemption is disabled by
            // `preempt_disabled_token`; and `t` is not dereferenced after this call (unless
            // independently kept alive by the caller).
            unsafe { scheduler::unblock(t, clt_token) };
            woken += 1;
        }

        self.finish_wake_locked(woken, option)
    }
}

impl OwnedWaitQueue {
    /// Obtains all of the locks needed for a `wake_threads` operation.
    ///
    /// On success, populates `unblock_list` and returns `Some(self_guard)`.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    /// - The active transaction has not yet been finalized, and neither `self.lock()` nor any lock
    ///   in `self`'s downstream PI chain or waiter threads is currently held, and no proof or
    ///   guard for any node in that chain or any waiter thread in `self` is live.
    /// - `unblock_list` is empty.
    /// - If this call returns `Some`, the caller must finalize the transaction and process
    ///   `unblock_list` via [`ChainLockProof::wake_threads_locked`] on `self` and release the
    ///   returned [`OwnerGuard`] before ending the transaction (and must not drop `unblock_list`
    ///   while non-empty).
    #[inline]
    pub(crate) unsafe fn lock_for_wake_operation_or_backoff<'a, H: IWakeRequeueHook + ?Sized>(
        &'a self,
        max_wake: u32,
        wake_hooks: &mut H,
        unblock_list: Pin<&mut ThreadUnblockList>,
        clt_token: &'a ChainLockTransactionToken,
    ) -> Option<OwnerGuard<'a, Self>> {
        assert_transaction_active(clt_token);
        debug_assert_lock_not_held(self.lock());
        // Grab our lock first.
        let mut guard = OwnerGuard::new(self, clt_token);

        // Try to lock all of the other things we need to lock.
        // SAFETY: Forwarded from the caller.
        if !unsafe {
            guard.proof().lock_for_wake_operation_locked(
                max_wake,
                wake_hooks,
                unblock_list,
                clt_token,
            )
        } {
            // Failure; unlock, back off, and try again.
            guard.release();
            return None;
        }

        // Success!  The list of locked threads ready to be woken has been populated.
        Some(guard)
    }

    /// Obtains all of the locks needed to wake at most one thread from `self` without constructing
    /// a [`ThreadUnblockList`] or mutating the WAVL collection during locking.
    ///
    /// On success, returns `Some((self_guard, waiter))` where `self_guard` holds `self.lock()` and
    /// `waiter` (if `Some`) is locked by the active transaction and still queued in `self`.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    /// - The active transaction has not yet been finalized, and neither `self.lock()` nor any lock
    ///   in `self`'s downstream PI chain or waiter threads is currently held, and no proof or
    ///   guard for any node in `self`'s downstream PI chain or any waiter thread in `self` is
    ///   live.
    /// - If this call returns `Some((guard, waiter))`, the caller must finalize the transaction and
    ///   consume `(guard, waiter)` via [`Self::dequeue_one_and_release_locked`] or
    ///   [`Self::wake_one_and_release_locked`] before ending the transaction.
    #[inline]
    pub(crate) unsafe fn lock_for_wake_one_or_backoff<'a, H: IWakeRequeueHook + ?Sized>(
        &'a self,
        wake_hooks: &mut H,
        clt_token: &'a ChainLockTransactionToken,
    ) -> Option<(WakeOneGuard<'a>, Option<ThreadPtr>)> {
        // `OwnerGuard::new` (`ChainLock::acquire_first_in_chain`) checks that the transaction is
        // active and that `self.lock()` is not already held.
        let mut guard = OwnerGuard::new(self, clt_token);

        // SAFETY: Forwarded from the caller.
        let lock_res = unsafe { OwnedWaitQueue::lock_pi_chain(&mut guard.proof(), clt_token) };
        if lock_res == ChainLockResult::Backoff {
            core::hint::cold_path();
            guard.release();
            return None;
        }
        debug_assert!(lock_res == ChainLockResult::Ok);

        // SAFETY: The transaction is not finalized, no waiter thread locks are held, and no proof
        // or guard for any waiter thread in `self` is live (per the caller).
        let waiter =
            match unsafe { guard.proof().try_lock_one_waiter_locked(wake_hooks, clt_token) } {
                LockOneWaiterResult::Locked(t_ptr) => Some(t_ptr),
                LockOneWaiterResult::NoneToWake => None,
                LockOneWaiterResult::Backoff => {
                    core::hint::cold_path();
                    // SAFETY: The chain starting from `owner` was locked by `lock_pi_chain` above,
                    // and no proof or guard for any of its nodes is live.
                    unsafe { guard.proof().unlock_owner_pi_chain_locked(clt_token) };
                    guard.release();
                    return None;
                }
            };
        Some((WakeOneGuard::new(guard, clt_token), waiter))
    }

    /// Dequeues at most one locked waiter produced by [`Self::lock_for_wake_one_or_backoff`],
    /// updates PI bookkeeping, and releases `guard` (the queue's lock) without unblocking
    /// `thread`.
    ///
    /// Once the queue's lock is released, no reference to the queue is live or protected in this
    /// call (see "Memory model" below), so the queue may be deallocated by another CPU as soon as
    /// its lock is released (for example, when it is embedded in a `ThreadDispatcher` that is
    /// destroyed once a waiter observes the release), and the caller may subsequently call
    /// [`scheduler::unblock`] on `thread` even when the queue is embedded in `thread`'s
    /// `ThreadDispatcher`. The caller must not access the queue after this call.
    ///
    /// # Memory model
    ///
    /// Under Stacked Borrows and Tree Borrows, every reference passed into a function, including
    /// a reference stored in a field of a by-value aggregate argument such as
    /// `OwnerGuard { owner: &'a OwnedWaitQueue, .. }`, is retagged with a `[fn entry]` protector
    /// which lasts until that function returns, even if the aggregate is consumed or dropped
    /// earlier in the body. Deallocating protected memory while the protector is active is
    /// undefined behavior. These semantics are defined on the abstract machine (MIR), so neither
    /// `#[inline]` nor `#[inline(always)]` changes them: inlining only affects which LLVM
    /// attributes are visible to the optimizer, not whether the program has undefined behavior.
    ///
    /// This function therefore never receives a reference to the queue:
    /// - `guard` is a [`WakeOneGuard`], which refers to the queue through `NonNull` and
    ///   `PhantomData<&'a _>`. Lifetimes are a compile-time construct, raw pointers and
    ///   `PhantomData` carry no tag, and so nothing in `guard` is retagged or protected.
    /// - The `&OwnedWaitQueue` and the [`ChainLockProof`] used for the PI updates are locals of a
    ///   block that ends (along with the `[fn entry]` protectors of every callee that received
    ///   them) before the lock is released. Locals are never protected.
    /// - The lock is released through [`Self::release_lock_raw`], which releases the raw
    ///   [`ChainLock`] directly instead of calling `OwnerGuard::release(self)`, which would itself
    ///   hold a protected `&OwnedWaitQueue` (its by-value `self.owner`) across the unlock.
    ///
    /// The only reference which remains live across the unlock is the `&ChainLock` receiver of
    /// `ChainLock::release` itself. This is the same unavoidable window as in every `&self`-based
    /// unlock (e.g. `OwnerGuard::release` and `Event::signal_worker`; cf. rust-lang/rust#55005),
    /// and is mitigated by `ChainLock::release` not accessing the lock after the releasing store.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    /// - `(guard, thread)` is the unmodified state produced by a successful
    ///   [`Self::lock_for_wake_one_or_backoff`] in the current transaction (if `thread` is `Some`,
    ///   it is live, locked by the active transaction, and blocked in the queue, and the PI chain
    ///   downstream of the queue is locked by the active transaction).
    /// - No [`ChainLockProof`] or [`OwnerGuard`] for the queue, for any node in its downstream PI
    ///   chain, or for `thread` is live across this call, and if `thread` is `Some`, no
    ///   `&mut Thread` for it is live across this call.
    /// - If `thread` is `Some(t)`, the caller must subsequently unblock `t` via
    ///   [`scheduler::unblock`] before ending the transaction.
    /// - The active transaction has been finalized via [`ChainLockTransaction::finalize`],
    ///   interrupts and preemption are disabled, no scheduler `queue_lock_` is held on the current
    ///   CPU, and no borrow of `SchedulerState`, `inherited_scheduler_state_storage` `KCell`, or
    ///   `WaitQueueInheritedSchedulerState` for the queue, its downstream PI chain, or `thread` is
    ///   live across this call.
    #[inline]
    pub(crate) unsafe fn dequeue_one_and_release_locked<H: IWakeRequeueHook + ?Sized>(
        guard: WakeOneGuard<'_>,
        thread: Option<ThreadPtr>,
        wake_hooks: &mut H,
        option: WakeOption,
        force_inheritance: ForceInheritance,
        clt_token: &ChainLockTransactionToken,
        preempt_disabled_token: &PreemptDisabledToken,
    ) -> WakeThreadsResult {
        assert_transaction_active(clt_token);
        preempt_disabled_token.assert_held();
        // Take responsibility for releasing the queue's lock from `guard`.
        let queue = guard.into_raw();
        let res = {
            // SAFETY: The queue's lock is held by the active transaction (per `guard`), so the
            // queue is live until it is released below, and no other proof or guard for it is
            // live (per the caller). `self_proof` (and the `&OwnedWaitQueue` it holds) is a
            // local which ends with this block, before the lock is released.
            let mut self_proof = unsafe { assume_locked(queue.as_ref()) };
            debug_assert!(self_proof.owner().magic() == OWNED_MAGIC);
            // SAFETY: The transaction is finalized, the PI chain downstream of the queue is
            // locked, and no proof or guard for any of its nodes is live (per the caller).
            unsafe { self_proof.clear_and_unlock_owner_locked(clt_token, preempt_disabled_token) };
            let woken = if let Some(t_ptr) = thread {
                // SAFETY: `t_ptr` is live and locked by the active transaction (per the caller).
                let t: &Thread = unsafe { t_ptr.as_ref() };
                // SAFETY: `self_proof.owner_thread()` was cleared above; `t` is live, locked by
                // the finalized transaction with no other proof or guard live, and blocked in
                // the queue (per the caller).
                unsafe {
                    self_proof.dequeue_waiter_and_update_pi_locked(
                        t,
                        wake_hooks,
                        option,
                        force_inheritance,
                        clt_token,
                        preempt_disabled_token,
                    );
                }
                1
            } else {
                0
            };
            self_proof.finish_wake_locked(woken, option)
        };

        // SAFETY: The queue's lock is held by the active transaction, `self_proof` has ended, and
        // the queue is not accessed after this point.
        unsafe { Self::release_lock_raw(queue, clt_token) };
        res
    }

    /// Releases the lock of `queue` through its raw [`ChainLock`].
    ///
    /// No reference to the queue is passed into (and so protected for the duration of) the
    /// releasing call: the `&OwnedWaitQueue` formed here is only passed to [`raw_lock`], whose
    /// `[fn entry]` protector ends when it returns, before the lock is released. See "Memory
    /// model" on [`Self::dequeue_one_and_release_locked`].
    ///
    /// # Safety
    ///
    /// The caller must ensure that `queue` points to a live `OwnedWaitQueue` whose lock is held
    /// by the active transaction, that responsibility for releasing that lock has been taken from
    /// any guard, that no proof or guard for the queue is live, and that the queue is not
    /// accessed after this call (since another CPU may deallocate it as soon as its lock is
    /// released).
    #[inline(always)]
    unsafe fn release_lock_raw(queue: NonNull<Self>, clt_token: &ChainLockTransactionToken) {
        // SAFETY: `queue` is live while its lock is held, and no proof or guard for it is live
        // (per the caller).
        let lock: &ChainLock = unsafe { raw_lock(queue.as_ref()) };
        // `ChainLock::release` checks (in debug builds) that the lock is held by this transaction.
        lock.release(clt_token);
    }

    /// Dequeues at most one locked waiter produced by [`Self::lock_for_wake_one_or_backoff`],
    /// updates PI bookkeeping, releases `guard` (the queue's lock), and then unblocks `thread` (if
    /// `Some`).
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    /// - `(guard, thread)` is the unmodified state produced by a successful
    ///   [`Self::lock_for_wake_one_or_backoff`] in the current transaction (if `thread` is `Some`,
    ///   it is live, locked by the active transaction, and blocked in the queue, and the PI chain
    ///   downstream of the queue is locked by the active transaction).
    /// - No [`ChainLockProof`] or [`OwnerGuard`] for the queue, for any node in its downstream PI
    ///   chain, or for `thread` is live across this call, and if `thread` is `Some`, no
    ///   `&mut Thread` for it is live across this call and no `&Thread` for it is live across this
    ///   call unless the caller otherwise keeps the thread alive.
    /// - Neither `thread` nor [`WakeThreadsResult::owner`] (when
    ///   `option == WakeOption::AssignOwner`) is dereferenced after this call unless the caller
    ///   otherwise keeps the thread alive.
    /// - The active transaction has been finalized via [`ChainLockTransaction::finalize`],
    ///   interrupts and preemption are disabled, no scheduler `queue_lock_` is held on the current
    ///   CPU, and no borrow of `SchedulerState`, `inherited_scheduler_state_storage` `KCell`, or
    ///   `WaitQueueInheritedSchedulerState` for the queue, its downstream PI chain, or `thread` is
    ///   live across this call.
    #[inline]
    unsafe fn wake_one_and_release_locked<H: IWakeRequeueHook + ?Sized>(
        guard: WakeOneGuard<'_>,
        thread: Option<ThreadPtr>,
        wake_hooks: &mut H,
        option: WakeOption,
        force_inheritance: ForceInheritance,
        clt_token: &ChainLockTransactionToken,
        preempt_disabled_token: &PreemptDisabledToken,
    ) -> WakeThreadsResult {
        // SAFETY: Forwarded from the caller; `thread` (if `Some`) is unblocked immediately below.
        let res = unsafe {
            Self::dequeue_one_and_release_locked(
                guard,
                thread,
                wake_hooks,
                option,
                force_inheritance,
                clt_token,
                preempt_disabled_token,
            )
        };

        if let Some(t_ptr) = thread {
            // SAFETY: `t_ptr` is non-idle (it was blocked in the wait queue) and was dequeued
            // above with its lock held by the active, finalized transaction `clt_token` and no
            // conflicting reference, guard, or proof live (per the caller); interrupts are
            // disabled by the active transaction `clt_token` and local preemption is disabled by
            // `preempt_disabled_token`; and `t_ptr` is not dereferenced after this call (unless
            // independently kept alive by the caller).
            unsafe { scheduler::unblock(t_ptr, clt_token) };
        }

        res
    }

    /// Obtains all of the locks needed for a `wake_and_requeue` operation.
    ///
    /// # Safety
    ///
    /// The caller must ensure that the active transaction is not finalized, that no locks are
    /// held, that `requeue_locking_details_out` is freshly initialized (by
    /// [`RequeueLockingDetails::init`]: empty lists, no new owner, and null stop points), and that
    /// on success the transaction is finalized and the locks are released via
    /// [`Self::wake_and_requeue_internal`]. On failure (`None`), the contents of
    /// `requeue_locking_details_out` are unspecified (but its lists are empty).
    #[allow(clippy::too_many_arguments)]
    unsafe fn lock_for_requeue_operation_or_backoff<
        'a,
        WH: IWakeRequeueHook + ?Sized,
        RH: IWakeRequeueHook + ?Sized,
    >(
        &'a self,
        requeue_target: &'a OwnedWaitQueue,
        new_requeue_target_owner: Option<&Thread>,
        max_wake: u32,
        max_requeue: u32,
        wake_hooks: &mut WH,
        requeue_hooks: &mut RH,
        requeue_locking_details_out: Pin<&mut RequeueLockingDetails>,
        clt_token: &'a ChainLockTransactionToken,
    ) -> Option<(OwnerGuard<'a, Self>, OwnerGuard<'a, Self>)> {
        // Helpers which will release the locks for the threads we just locked,
        // taking them off their unblock lists in the process, if we have to backoff
        // and retry.
        //
        // # Safety
        //
        // Every thread on `list` must be locked by the active transaction.
        unsafe fn unlock_and_clear_thread_list(
            mut list: Pin<&mut ThreadUnblockList>,
            clt_token: &ChainLockTransactionToken,
        ) {
            while let Some(t) = list.as_mut().pop_front() {
                // SAFETY: Every thread on the list is live and locked (per the caller).
                let t: &Thread = unsafe { t.as_ref() };
                t.lock().assert_acquired(clt_token);
                // SAFETY: `t`'s lock is held and no proof or guard for it is live.
                unsafe { raw_lock(t) }.release(clt_token);
            }
        }

        // # Safety
        //
        // Every thread on the lists in `threads` must be locked by the active transaction.
        unsafe fn unlock_locked_threads(
            threads: Pin<&mut WakeRequeueThreadDetails>,
            clt_token: &ChainLockTransactionToken,
        ) {
            let threads = threads.project();
            // SAFETY: Forwarded from the caller.
            unsafe {
                unlock_and_clear_thread_list(threads.wake_threads, clt_token);
                unlock_and_clear_thread_list(threads.requeue_threads, clt_token);
            }
        }

        // A helper which we can use to unlock owner chains we may be holding during
        // a backoff situation.
        //
        // # Safety
        //
        // If `owner` is `Some` and is not `stop`, the chain starting from `owner` must be locked
        // up to `stop`.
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

        // Start by locking the this queue and the requeue target.
        // SAFETY: No proof or guard for either queue is live.
        if !acquire_both_or_backoff(
            unsafe { raw_lock(self) },
            unsafe { raw_lock(requeue_target) },
            clt_token,
        ) {
            return None;
        }
        // SAFETY: Both locks were just acquired by the active transaction, and no other proof or
        // guard for either queue is live.
        let (mut guard, mut requeue_target_guard) = unsafe {
            (
                OwnerGuard::adopt_unchecked(self, clt_token),
                OwnerGuard::adopt_unchecked(requeue_target, clt_token),
            )
        };

        // Next, the threads we plan to wake/requeue, placing them on two different lists.
        let mut res = requeue_locking_details_out.project();
        debug_assert!(res.new_requeue_target_owner.is_none());
        debug_assert!(res.new_requeue_target_owner_stop_point.is_null());
        debug_assert!(res.old_wake_queue_owner_stop_point.is_null());
        debug_assert!(res.old_requeue_target_owner_stop_point.is_null());
        {
            // SAFETY: Forwarded from the caller.
            let locked = unsafe {
                guard.proof().lock_and_make_wake_requeue_thread_lists_locked(
                    max_wake,
                    wake_hooks,
                    max_requeue,
                    requeue_hooks,
                    res.threads.as_mut(),
                    clt_token,
                )
            };

            if !locked {
                guard.release();
                requeue_target_guard.release();
                return None;
            }
        }

        // Next, lock the proposed new owner of the requeue target (if any),
        // validating the choice of owner in the process.  We need to reject this
        // new owner selection if it is not allowed to own wait queues (in the
        // process of exiting) or if it would form a cycle after this operation.  A
        // cycle can be formed if the new owner chain passes through a thread
        // already in the requeue target (stopping at the requeue target queue
        // itself), or if it passes through any of the threads we intend to requeue.
        if let Some(new_requeue_target_owner) = new_requeue_target_owner {
            let new_owner_ptr = Some(ThreadPtr::from(new_requeue_target_owner));
            // SAFETY: The proposed new owner is a live thread and the transaction is not
            // finalized. With `StopAtCycle`, any lock in its chain which is already held (one of
            // the queues or the threads locked above) is reported as the stop point.
            let result = unsafe {
                Self::lock_pi_chain_common::<StopAtCycle, Thread>(
                    new_requeue_target_owner,
                    clt_token,
                )
            };

            // Since we chose the "StopAtCycle" behavior, if we got a `ChainLockResult` back,
            // then we either succeeded locking the chain, or we need to back off.
            match result {
                Err(lock_res) => {
                    if lock_res == ChainLockResult::Backoff {
                        // SAFETY: The threads were locked above.
                        unsafe { unlock_locked_threads(res.threads.as_mut(), clt_token) };
                        guard.release();
                        requeue_target_guard.release();
                        return None;
                    }
                    *res.new_requeue_target_owner = new_owner_ptr;
                    debug_assert!(lock_res == ChainLockResult::Ok);
                }
                Ok(stop) => {
                    // if we found a stopping point, and that stopping point is not the
                    // wake-queue, or a thread we plan to wake, we need to deny the new
                    // owner, dropping the locks we just obtained in the process.
                    let accept = (|| {
                        // If we hit nothing, or we hit the wake-queue, we can accept this owner.
                        if stop.is_null() || core::ptr::addr_eq(stop, self) {
                            return true;
                        }

                        // If we anything in the set of threads to wake, we can accept this
                        // owner.
                        for t in res.threads.as_ref().get_ref().wake_threads.iter() {
                            if core::ptr::addr_eq(stop, t.as_ptr()) {
                                return true;
                            }
                        }

                        // We hit a lock we already hold, but it was not the wake-queue or a
                        // thread to be woken.  It must have been either a thread being
                        // requeued or the requeue target itself, and we cannot accept this
                        // new requeue owner.
                        false
                    })();

                    // If we can accept this new owner, stash it and its stop point in the
                    // result we plan to return.  Otherwise, unlock what we have locked and
                    // stash nothing.  Note: We don't want to unlock anything if the stop
                    // point is the same as the proposed new owner.  This can happen if the
                    // proposed new owner is one of the threads which is being requeued.
                    if accept {
                        *res.new_requeue_target_owner = new_owner_ptr;
                        *res.new_requeue_target_owner_stop_point = stop;
                    } else {
                        // SAFETY: The chain starting from the new owner was locked up to `stop`.
                        unsafe { unlock_owner_chain(new_owner_ptr, stop, clt_token) };
                    }
                }
            }

            // Reject the proposed new owner if it isn't allowed to own wait queues.
            if let Some(owner) = *res.new_requeue_target_owner {
                // SAFETY: The proposed new owner is a live thread (per the caller).
                let owner: &Thread = unsafe { owner.as_ref() };
                owner.lock().assert_held(clt_token);
                // SAFETY: `owner`'s lock is held, and only read here.
                if !unsafe { assume_locked(owner) }.can_own_wait_queues() {
                    // SAFETY: The chain starting from the new owner was locked up to its stop
                    // point.
                    unsafe {
                        unlock_owner_chain(
                            *res.new_requeue_target_owner,
                            *res.new_requeue_target_owner_stop_point,
                            clt_token,
                        );
                    }
                    *res.new_requeue_target_owner = None;
                    *res.new_requeue_target_owner_stop_point = core::ptr::null();
                }
            }
        }

        // Now, if the requeue-target has a current owner, and that owner is
        // changing, lock its chain. It is OK if this chain hits any of the locks we
        // already hold.
        let requeue_target_owner = requeue_target_guard.proof().owner_thread();
        let locked_current_requeue_target_owner = requeue_target_owner.is_some()
            && (requeue_target_owner != *res.new_requeue_target_owner);
        if let Some(owner) = requeue_target_owner.filter(|_| locked_current_requeue_target_owner) {
            // SAFETY: The owner of a queue is a live thread which cannot change while the queue's
            // lock is held, and the transaction is not finalized. With `StopAtCycle`, any lock in
            // its chain which is already held is reported as the stop point.
            let result = unsafe {
                Self::lock_pi_chain_common::<StopAtCycle, Thread>(owner.as_ref(), clt_token)
            };

            // If we have a result, we either succeeded or need to back off.
            match result {
                Err(lock_res) => {
                    if lock_res == ChainLockResult::Backoff {
                        // SAFETY: The chain starting from the new owner and the threads were
                        // locked above.
                        unsafe {
                            unlock_owner_chain(
                                *res.new_requeue_target_owner,
                                *res.new_requeue_target_owner_stop_point,
                                clt_token,
                            );
                            unlock_locked_threads(res.threads.as_mut(), clt_token);
                        }
                        guard.release();
                        requeue_target_guard.release();
                        return None;
                    }
                    debug_assert!(lock_res == ChainLockResult::Ok);
                }
                Ok(stop) => {
                    // Record the stopping point.
                    *res.old_requeue_target_owner_stop_point = stop;
                }
            }
        }

        // Finally, lock the exiting owner chain for the wake-queue.  It is OK if
        // this chain hits any of the locks we already hold.
        if let Some(owner) = guard.proof().owner_thread() {
            // SAFETY: The owner of a queue is a live thread which cannot change while the queue's
            // lock is held, and the transaction is not finalized. With `StopAtCycle`, any lock in
            // its chain which is already held is reported as the stop point.
            let result = unsafe {
                Self::lock_pi_chain_common::<StopAtCycle, Thread>(owner.as_ref(), clt_token)
            };

            // If we have a result, we either succeeded or need to back off.
            match result {
                Err(lock_res) => {
                    if lock_res == ChainLockResult::Backoff {
                        // SAFETY: The chains and threads unlocked here were locked above.
                        unsafe {
                            if locked_current_requeue_target_owner {
                                unlock_owner_chain(
                                    requeue_target_guard.proof().owner_thread(),
                                    *res.old_requeue_target_owner_stop_point,
                                    clt_token,
                                );
                            }
                            unlock_owner_chain(
                                *res.new_requeue_target_owner,
                                *res.new_requeue_target_owner_stop_point,
                                clt_token,
                            );
                            unlock_locked_threads(res.threads.as_mut(), clt_token);
                        }
                        guard.release();
                        requeue_target_guard.release();
                        return None;
                    }
                    debug_assert!(lock_res == ChainLockResult::Ok);
                }
                Ok(stop) => {
                    // Record the stopping point.
                    *res.old_wake_queue_owner_stop_point = stop;
                }
            }
        }

        // Success!
        Some((guard, requeue_target_guard))
    }

    /// Wakes up to the specified number of threads from the wait queue, removing any current queue
    /// owner in the process.
    #[inline]
    pub fn wake_threads<H: IWakeRequeueHook + ?Sized>(
        &self,
        wake_count: u32,
        wake_hooks: &mut H,
    ) -> WakeThreadsResult {
        if wake_count == 1 {
            return self.wake_single_thread(wake_hooks, WakeOption::None);
        }
        self.wake_multiple_threads(wake_count, wake_hooks)
    }

    fn wake_multiple_threads<H: IWakeRequeueHook + ?Sized>(
        &self,
        wake_count: u32,
        wake_hooks: &mut H,
    ) -> WakeThreadsResult {
        assert_no_transaction_active();
        let mut result = WakeThreadsResult::default();
        let do_transaction = |token: &ChainLockTransactionToken| -> TransactionResult<()> {
            // SAFETY: `PREEMPT_DISABLE_AND_IRQ_SAVE_OPTION` disables preemption for the duration
            // of this transaction.
            let preempt_disabled = unsafe { PreemptDisabledToken::new() };
            pin_init::stack_pin_init!(let threads = ThreadUnblockList::init());
            // SAFETY: The transaction holds no locks, no proof or guard for any node in `self`'s
            // downstream PI chain or any waiter thread in `self` is live, and `threads` is empty.
            // On success, the locks are processed by `wake_threads_locked` and `guard.release()`.
            if let Some(mut guard) = unsafe {
                self.lock_for_wake_operation_or_backoff(
                    wake_count,
                    wake_hooks,
                    threads.as_mut(),
                    token,
                )
            } {
                ChainLockTransaction::finalize(token);
                // SAFETY: `threads` was populated by `lock_for_wake_operation_or_backoff` and the
                // transaction is finalized.
                result = unsafe {
                    guard.proof().wake_threads_locked(
                        threads.as_mut(),
                        wake_hooks,
                        WakeOption::None,
                        ForceInheritance::No,
                        token,
                        &preempt_disabled,
                    )
                };
                guard.release();
                return DONE.into();
            }
            Action::Backoff.into()
        };
        ChainLockTransaction::until_done(
            PREEMPT_DISABLE_AND_IRQ_SAVE_OPTION,
            clt_tag!("OwnedWaitQueue::WakeThreadsResult"),
            do_transaction,
        );
        result
    }

    /// Attempts to wake exactly one thread, and assigns ownership of the queue to the woken thread
    /// (if any).
    #[inline]
    pub fn wake_thread_and_assign_owner<H: IWakeRequeueHook + ?Sized>(
        &self,
        wake_hooks: &mut H,
    ) -> WakeThreadsResult {
        self.wake_single_thread(wake_hooks, WakeOption::AssignOwner)
    }

    /// Wakes at most one thread from `self` using [`Self::lock_for_wake_one_or_backoff`] and
    /// [`Self::wake_one_and_release_locked`].
    fn wake_single_thread<H: IWakeRequeueHook + ?Sized>(
        &self,
        wake_hooks: &mut H,
        option: WakeOption,
    ) -> WakeThreadsResult {
        assert_no_transaction_active();
        let mut result = WakeThreadsResult::default();
        let do_transaction = |token: &ChainLockTransactionToken| -> TransactionResult<()> {
            // SAFETY: `PREEMPT_DISABLE_AND_IRQ_SAVE_OPTION` disables preemption for the duration
            // of this transaction.
            let preempt_disabled = unsafe { PreemptDisabledToken::new() };
            // SAFETY: The transaction holds no locks, and no proof or guard for any node in
            // `self`'s downstream PI chain or any waiter thread in `self` is live. On success,
            // `(guard, waiter)` are consumed by `wake_one_and_release_locked`.
            if let Some((guard, waiter)) =
                unsafe { self.lock_for_wake_one_or_backoff(wake_hooks, token) }
            {
                ChainLockTransaction::finalize(token);
                // SAFETY: `(guard, waiter)` was produced by `lock_for_wake_one_or_backoff` in this
                // transaction and is unmodified, the transaction is finalized, and no proof or
                // guard for `self`, its downstream PI chain, or `waiter` is live. This discharges
                // all preconditions of `wake_one_and_release_locked`. (Since `WakeOneGuard` holds
                // no reference to `self`, that call does not require `self` to remain allocated
                // after its lock is released, although it does here: `&self` is valid for the
                // entire `wake_single_thread` call.)
                result = unsafe {
                    Self::wake_one_and_release_locked(
                        guard,
                        waiter,
                        wake_hooks,
                        option,
                        ForceInheritance::No,
                        token,
                        &preempt_disabled,
                    )
                };
                return DONE.into();
            }
            core::hint::cold_path();
            Action::Backoff.into()
        };
        ChainLockTransaction::until_done(
            PREEMPT_DISABLE_AND_IRQ_SAVE_OPTION,
            clt_tag!("OwnedWaitQueue::WakeThreadsResult"),
            do_transaction,
        );
        result
    }

    /// Wakes up to `wake_count` threads from this queue and moves up to `requeue_count` threads to
    /// `requeue_target`, updating ownership bookkeeping according to `wake_option` and
    /// `new_requeue_owner`.
    ///
    /// This is used by futexes in order to implement futex_requeue. See
    /// [`Self::wake_and_requeue_internal`] for why it is a single specialized operation.
    ///
    /// Note, if `new_requeue_owner` exists, but is dead or dying, it will not be permitted to
    /// become the new owner of `requeue_target`. Any existing owner will be replaced with no owner
    /// in this situation.
    ///
    /// # Panics
    ///
    /// Panics if a [`ChainLockTransaction`](crate::kconcurrent::ChainLockTransaction) is already
    /// active on the current CPU, or if either of the following preconditions is violated:
    /// - `self` and `requeue_target` must be distinct queues. Otherwise both `OwnerGuard`s (and
    ///   the mutable proofs minted from them) would alias the same queue and lock, which would be
    ///   undefined behavior (and the second acquisition would be detected as a cycle).
    /// - `wake_option == WakeOption::AssignOwner` implies `wake_count <= 1`. Assigning ownership
    ///   to each of several woken threads would modify the `owned_wait_queues_` list of a woken
    ///   thread after its lock has already been released by `scheduler::unblock`, which would be
    ///   a data race (and violates the safety contract of `wake_threads_locked`).
    #[allow(clippy::too_many_arguments)]
    pub fn wake_and_requeue<WH: IWakeRequeueHook + ?Sized, RH: IWakeRequeueHook + ?Sized>(
        &self,
        requeue_target: &OwnedWaitQueue,
        new_requeue_owner: Option<&Thread>,
        wake_count: u32,
        requeue_count: u32,
        wake_hooks: &mut WH,
        requeue_hooks: &mut RH,
        wake_option: WakeOption,
    ) -> WakeThreadsResult {
        assert_no_transaction_active();
        assert!(
            !core::ptr::eq(self, requeue_target),
            "wake_and_requeue: self and requeue_target must be distinct queues"
        );
        assert!(
            wake_option != WakeOption::AssignOwner || wake_count <= 1,
            "wake_and_requeue: cannot specify WakeOption::AssignOwner when wake_count > 1"
        );
        let mut result = WakeThreadsResult::default();
        let do_transaction = |token: &ChainLockTransactionToken| -> TransactionResult<()> {
            // SAFETY: `PREEMPT_DISABLE_AND_IRQ_SAVE_OPTION` disables preemption for the duration
            // of this transaction.
            let preempt_disabled = unsafe { PreemptDisabledToken::new() };
            pin_init::stack_pin_init!(let details = RequeueLockingDetails::init());
            // SAFETY: The transaction holds no locks and the lists in `details` are empty. On
            // success, the locks are released by `wake_and_requeue_internal`.
            if let Some((guard, requeue_target_guard)) = unsafe {
                self.lock_for_requeue_operation_or_backoff(
                    requeue_target,
                    new_requeue_owner,
                    wake_count,
                    requeue_count,
                    wake_hooks,
                    requeue_hooks,
                    details.as_mut(),
                    token,
                )
            } {
                ChainLockTransaction::finalize(token);
                // SAFETY: `details`, `guard`, and `requeue_target_guard` were produced by
                // `lock_for_requeue_operation_or_backoff`, and the transaction is finalized.
                result = unsafe {
                    Self::wake_and_requeue_internal(
                        guard,
                        requeue_target_guard,
                        details.as_mut(),
                        wake_hooks,
                        requeue_hooks,
                        wake_option,
                        token,
                        &preempt_disabled,
                    )
                };
                return DONE.into();
            }
            Action::Backoff.into()
        };
        ChainLockTransaction::until_done(
            PREEMPT_DISABLE_AND_IRQ_SAVE_OPTION,
            clt_tag!("OwnedWaitQueue::WakeAndRequeue"),
            do_transaction,
        );
        result
    }

    /// A specialization of `wake_threads` which will...
    ///
    /// 1) Wake the number of threads indicated by `wake_count`
    /// 2) Move the number of threads indicated by `requeue_count` to the `requeue_target`.
    /// 3) Update ownership bookkeeping as indicated by `wake_option` and
    ///    `details.new_requeue_target_owner`.
    ///
    /// This method is used by futexes in order to implement futex_requeue.  It
    /// is wrapped up into a specialized form instead of broken into individual
    /// parts in order to minimize any thrash in re-computing effective
    /// profiles for PI purposes.  We don't want to re-evaluate ownership or PI
    /// pressure until after all of the changes to wait queue have taken place.
    ///
    /// Note, if the `details.new_requeue_target_owner` exists, but is dead or dying, it will not
    /// be permitted to become the new owner of the `requeue_target`.  Any existing
    /// owner will be replaced with no owner in this situation.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `details`, `guard`, and `requeue_target_guard` were produced by
    /// a preceding successful call to [`Self::lock_for_requeue_operation_or_backoff`] in the
    /// current transaction, with no intervening mutations, that the transaction is finalized with
    /// interrupts and preemption disabled and no scheduler `queue_lock_` held on the current CPU,
    /// and that no conflicting proof, guard, or scheduler/storage borrow exists across the call
    /// for the queues, locked threads, or locked PI chains.
    #[allow(clippy::too_many_arguments)]
    unsafe fn wake_and_requeue_internal<
        WH: IWakeRequeueHook + ?Sized,
        RH: IWakeRequeueHook + ?Sized,
    >(
        mut guard: OwnerGuard<'_, Self>,
        mut requeue_target_guard: OwnerGuard<'_, Self>,
        details: Pin<&mut RequeueLockingDetails>,
        wake_hooks: &mut WH,
        requeue_hooks: &mut RH,
        wake_option: WakeOption,
        clt_token: &ChainLockTransactionToken,
        preempt_disabled_token: &PreemptDisabledToken,
    ) -> WakeThreadsResult {
        let this = guard.owner();
        let requeue_target = requeue_target_guard.owner();
        debug_assert!(this.magic() == OWNED_MAGIC);
        debug_assert!(requeue_target.magic() == OWNED_MAGIC);
        let details = details.project();

        // Step 1, remove the target of the wait-queue (this) and unlock its chain,
        // assuming that it has any unique nodes in it.
        if let Some(old_owner) = guard.proof().owner_thread() {
            // SAFETY: Forwarded from the caller.
            unsafe {
                guard.proof().assign_owner_internal(None, clt_token, preempt_disabled_token);
            }

            // Don't attempt to unlock this chain if the old owner of the wake-queue is
            // the same as the old owner stop-point.  The implication here is that the
            // old-wake-queue-owner locking chain overlaps 100% with one of the other
            // chains currently held, but which has yet to be dealt with.  For example,
            // the old owner of the wake-queue could be the same as the old owner of the
            // requeue-target, or the proposed new owner of the requeue-target.  We need
            // to keep holding those chains until later on in the process (after we have
            // dealt with their effects).
            if thread_stop_point(Some(old_owner)) != *details.old_wake_queue_owner_stop_point {
                // SAFETY: The old owner's chain is still locked, so it is live.
                let old_owner: &Thread = unsafe { old_owner.as_ref() };
                old_owner.lock().assert_acquired(clt_token);
                // SAFETY: The old owner's chain is locked up to its stop point.
                unsafe {
                    Self::unlock_pi_chain_common(
                        old_owner,
                        *details.old_wake_queue_owner_stop_point,
                        clt_token,
                    );
                }
            }
        }

        // Step 2: If the requeue target has an owner, and that owner is changing,
        // remove the existing owner and unlock the unique nodes in its chain.
        let requeue_owner_changed =
            requeue_target_guard.proof().owner_thread() != *details.new_requeue_target_owner;
        if let Some(old_requeue_owner) =
            requeue_target_guard.proof().owner_thread().filter(|_| requeue_owner_changed)
        {
            // SAFETY: Forwarded from the caller.
            unsafe {
                requeue_target_guard.proof().assign_owner_internal(
                    None,
                    clt_token,
                    preempt_disabled_token,
                );
            }
            if thread_stop_point(Some(old_requeue_owner))
                != *details.old_requeue_target_owner_stop_point
            {
                // SAFETY: The old requeue owner's chain is still locked, so it is live.
                let old_requeue_owner: &Thread = unsafe { old_requeue_owner.as_ref() };
                old_requeue_owner.lock().assert_acquired(clt_token);
                // SAFETY: The old requeue owner's chain is locked up to its stop point.
                unsafe {
                    Self::unlock_pi_chain_common(
                        old_requeue_owner,
                        *details.old_requeue_target_owner_stop_point,
                        clt_token,
                    );
                }
            }
        }

        // Step #3, take any of the threads we need to requeue and move them over into
        // the requeue target, transferring the bookkeeping from the wake queue over
        // to the requeue_target, and dropping each of the threads' locks, in the
        // process.
        let threads = details.threads.project();
        let mut requeue_threads = threads.requeue_threads;
        let wake_threads = threads.wake_threads;
        while let Some(t) = requeue_threads.as_mut().pop_front() {
            // SAFETY: Every thread in the requeue list is live and locked (per the caller).
            let t: &Thread = unsafe { t.as_ref() };
            t.lock().assert_acquired(clt_token);

            {
                // SAFETY: `t`'s lock is held and no other proof or guard for it is live.
                let mut t_proof = unsafe { assume_locked(t) };

                // Call the user's hook, allowing them to maintain any internal bookkeeping
                // they need to maintain.
                requeue_hooks.on_wake_or_requeue(&mut t_proof);

                // Actually move the thread from this to the requeue_target.
                let old_target_ep = {
                    let proof = guard.proof();
                    proof.has_deadline_pressure().then(|| proof.get_effective_profile())
                };
                // SAFETY: `t` is blocked in this queue, and the storage is updated below.
                unsafe { guard.proof().collection_mut().remove(&mut t_proof) };
                // SAFETY: `t` was just removed from this queue's collection.
                unsafe {
                    t_proof.wait_queue_state().set_blocking_wait_queue(None, t_proof.token_mut())
                };
                // SAFETY: `t` was just removed from this queue, and the caller guarantees that the
                // PI chain downstream of this queue is locked by the finalized transaction.
                unsafe {
                    Self::begin_propagate_thread_owq(
                        &mut t_proof,
                        &mut guard.proof(),
                        REMOVE_SINGLE_EDGE_OP,
                        ForceInheritance::No,
                        old_target_ep.as_ref(),
                        clt_token,
                        preempt_disabled_token,
                    );
                }
                // SAFETY: `t` was just removed from this queue's collection.
                unsafe { guard.proof().update_sched_state_storage_thread_removed(&mut t_proof) };

                // SAFETY: `t` is not in any wait queue collection, and the storage is updated
                // below.
                unsafe { requeue_target_guard.proof().collection_mut().insert(&mut t_proof) };
                // Derive the pointer from `&OwnedWaitQueue`, so that it carries provenance over
                // the whole `OwnedWaitQueue`, as the `blocking_wait_queue` invariant requires.
                let requeue_target_ptr = NonNull::from(requeue_target).cast::<WaitQueueBase>();
                // SAFETY: `t` was just inserted into `requeue_target`'s collection, which stays
                // live while `t` is blocked in it (per the caller of `wake_and_requeue`), and
                // `requeue_target_ptr` carries provenance over the enclosing `OwnedWaitQueue`.
                unsafe {
                    t_proof
                        .wait_queue_state()
                        .set_blocking_wait_queue(Some(requeue_target_ptr), t_proof.token_mut());
                }
                // SAFETY: `t` was just added to the requeue target's collection.
                unsafe {
                    requeue_target_guard
                        .proof()
                        .update_sched_state_storage_thread_added(&mut t_proof);
                }
                // SAFETY: `t` was just added to the requeue target, and the caller guarantees
                // that the PI chain downstream of the requeue target is locked by the finalized
                // transaction.
                unsafe {
                    Self::begin_propagate_thread_owq(
                        &mut t_proof,
                        &mut requeue_target_guard.proof(),
                        ADD_SINGLE_EDGE_OP,
                        ForceInheritance::No,
                        None,
                        clt_token,
                        preempt_disabled_token,
                    );
                }
            }

            // SAFETY: `t`'s lock is held and no proof or guard for it is live.
            unsafe { raw_lock(t) }.release(clt_token);
        }

        // Step #4, if we have a new owner for the requeue target, assign it now and
        // drop the locking chain starting from the new owner.  Otherwise, if our
        // owner didn't change, we still need to drop the locking chain starting from
        // the old owner (we had been holding it in order to propagate the PI
        // consequences of adding the newly requeued threads).
        if requeue_owner_changed {
            debug_assert!(requeue_target_guard.proof().owner_thread().is_none());
            if let Some(new_requeue_target_owner) = *details.new_requeue_target_owner {
                // SAFETY: The new requeue owner's chain is locked, so it is live.
                let new_owner: &Thread = unsafe { new_requeue_target_owner.as_ref() };
                // If there is no one waiting in the requeue target, then it is not
                // allowed to have an owner.
                if !requeue_target_guard.proof().is_empty() {
                    new_owner.lock().assert_held(clt_token);
                    // SAFETY: The new requeue owner's chain is locked (per the caller).
                    unsafe {
                        requeue_target_guard.proof().assign_owner_internal(
                            Some(new_owner),
                            clt_token,
                            preempt_disabled_token,
                        );
                    }
                }

                // Only unlock the new requeue-target owner chain if the new owner != the
                // chain's unlock stopping point.  This can happen when the new requeue
                // target owner specified is a thread which already exists in the
                // wake-queue.  These threads (and the wake queue itself) are already
                // locked, and the locks will be dropped during the final wake operation
                // (below).
                if thread_stop_point(Some(new_requeue_target_owner))
                    != *details.new_requeue_target_owner_stop_point
                {
                    new_owner.lock().assert_acquired(clt_token);
                    // SAFETY: The new requeue owner's chain is locked up to its stop point.
                    unsafe {
                        Self::unlock_pi_chain_common(
                            new_owner,
                            *details.new_requeue_target_owner_stop_point,
                            clt_token,
                        );
                    }
                }
            }
        } else if let Some(owner) = requeue_target_guard.proof().owner_thread() {
            // The owner did not change, so it is the (validated) new requeue target owner.
            debug_assert!(Some(owner) == *details.new_requeue_target_owner);
            // SAFETY: The requeue owner's chain is locked, so it is live.
            let new_owner: &Thread = unsafe { owner.as_ref() };
            new_owner.lock().assert_acquired(clt_token);
            // SAFETY: The requeue owner's chain is locked up to its stop point.
            unsafe {
                Self::unlock_pi_chain_common(
                    new_owner,
                    *details.new_requeue_target_owner_stop_point,
                    clt_token,
                );
            }
        }

        // We are finished with the requeue target and can drop its lock now.
        requeue_target_guard.proof().validate_sched_state_storage();
        requeue_target_guard.release();

        // Finally, step #5.  Wake the threads we identified as needing to be woken
        // during the locking operation, dealing with ownership assignment in the
        // process.
        // SAFETY: `wake_threads` was populated by the locking operation, and the transaction is
        // finalized.
        let wtr = unsafe {
            guard.proof().wake_threads_locked(
                wake_threads,
                wake_hooks,
                wake_option,
                ForceInheritance::No,
                clt_token,
                preempt_disabled_token,
            )
        };
        guard.release();
        wtr
    }
}
