// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::{OwnedWaitQueue, assume_locked, raw_lock};
use crate::kconcurrent::{
    ChainLockProof, ChainLockResult, ChainLockTransactionToken, ChainLocked,
    assert_transaction_active,
};
use crate::kernel::thread::{Thread, ThreadPtr};
use crate::kernel::wait_queue::WaitQueueBase;
use core::ffi::c_void;
use core::ptr::NonNull;

/// Behavior control for locking pi paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LockingBehavior {
    RefuseCycle,
    StopAtCycle,
}

/// A compile-time tag selecting a [`LockingBehavior`].
pub(super) trait LockingBehaviorTag {
    const BEHAVIOR: LockingBehavior;
}

/// [`ChainLockResult`] widened to 8 bytes so `Result<*const c_void, ChainLockResult64>` lowers to
/// a 16-byte `ScalarPair` instead of returning via a hidden `sret` slot.
#[repr(u64)]
#[derive(Clone, Copy)]
enum ChainLockResult64 {
    Ok,
    Retry,
    Backoff,
    Cycle,
}

impl From<ChainLockResult> for ChainLockResult64 {
    #[inline(always)]
    fn from(result: ChainLockResult) -> Self {
        match result {
            ChainLockResult::Ok => Self::Ok,
            ChainLockResult::Retry => Self::Retry,
            ChainLockResult::Backoff => Self::Backoff,
            ChainLockResult::Cycle => Self::Cycle,
        }
    }
}

impl From<ChainLockResult64> for ChainLockResult {
    #[inline(always)]
    fn from(result: ChainLockResult64) -> Self {
        match result {
            ChainLockResult64::Ok => Self::Ok,
            ChainLockResult64::Retry => Self::Retry,
            ChainLockResult64::Backoff => Self::Backoff,
            ChainLockResult64::Cycle => Self::Cycle,
        }
    }
}

/// Tag for [`LockingBehavior::RefuseCycle`].
pub(super) struct RefuseCycle;

impl LockingBehaviorTag for RefuseCycle {
    const BEHAVIOR: LockingBehavior = LockingBehavior::RefuseCycle;
}

/// Tag for [`LockingBehavior::StopAtCycle`].
pub(super) struct StopAtCycle;

impl LockingBehaviorTag for StopAtCycle {
    const BEHAVIOR: LockingBehavior = LockingBehavior::StopAtCycle;
}

/// A reference to the node at which a PI chain locking or unlocking operation starts.
#[derive(Clone, Copy)]
pub(crate) enum PiChainNodeRef<'a> {
    /// A [`Thread`] node.
    Thread(&'a Thread),
    /// A wait queue node. A raw pointer is used so that, for an [`OwnedWaitQueue`], it can carry
    /// provenance over the enclosing object (see [`OwnedWaitQueue::downcast_ptr`]).
    WaitQueue(NonNull<WaitQueueBase>),
}

impl PiChainNodeRef<'_> {
    /// Returns the address of the node, as an opaque PI chain stop point.
    #[inline]
    fn as_ptr(self) -> *const c_void {
        match self {
            Self::Thread(t) => core::ptr::from_ref(t).cast(),
            Self::WaitQueue(wq) => wq.as_ptr().cast_const().cast(),
        }
    }

    /// Returns `true` if the node's lock is held by the transaction `token` belongs to.
    ///
    /// # Safety
    ///
    /// The node must be live.
    #[inline]
    unsafe fn is_held(self, token: &ChainLockTransactionToken) -> bool {
        match self {
            Self::Thread(t) => t.lock().is_held(token),
            // SAFETY: The caller guarantees the node is live.
            Self::WaitQueue(wq) => unsafe { wq.as_ref() }.lock().is_held(token),
        }
    }
}

/// Implemented by the types at which a PI chain locking or unlocking operation may start.
///
/// # Safety
///
/// [`PiChainNode::pi_chain_node_ref`] must return a reference to `self`, whose lock is the one
/// returned by `self.lock()`; unsafe code relies on this to operate on the nodes whose locks its
/// callers hold.
pub(crate) unsafe trait PiChainNode: ChainLocked {
    /// Returns `self` as a [`PiChainNodeRef`].
    fn pi_chain_node_ref(&self) -> PiChainNodeRef<'_>;
}

// SAFETY: `pi_chain_node_ref` returns `self` as a `PiChainNodeRef::Thread`.
unsafe impl PiChainNode for Thread {
    #[inline]
    fn pi_chain_node_ref(&self) -> PiChainNodeRef<'_> {
        PiChainNodeRef::Thread(self)
    }
}

// SAFETY: `pi_chain_node_ref` returns a pointer to `self` as a `PiChainNodeRef::WaitQueue`.
unsafe impl PiChainNode for WaitQueueBase {
    #[inline]
    fn pi_chain_node_ref(&self) -> PiChainNodeRef<'_> {
        PiChainNodeRef::WaitQueue(NonNull::from(self))
    }
}

impl OwnedWaitQueue {
    /// Returns the owner of the queue `wq` points to, if it is an [`OwnedWaitQueue`] which has an
    /// owner.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `wq`'s lock is held by the active transaction, that no other
    /// proof or guard for `wq` is used during the call, and that the requirements of
    /// [`Self::downcast_ptr`] are met.
    #[inline]
    unsafe fn get_queue_owner(
        wq: NonNull<WaitQueueBase>,
        clt_token: &ChainLockTransactionToken,
    ) -> Option<ThreadPtr> {
        assert_transaction_active(clt_token);
        // SAFETY: The caller guarantees the requirements of `downcast_ptr`.
        let owq = unsafe { Self::downcast_ptr(wq) };

        if let Some(owq) = owq {
            // `wq`'s lock is the same lock as `owq`'s, so holding it allows us to read `owq`'s
            // owner.
            // SAFETY: The caller guarantees `wq`'s (and so `owq`'s) lock is held, with no other
            // proof or guard for it in use; the proof is only used for this read.
            return unsafe { assume_locked(owq.as_ref()) }.owner_thread();
        }

        None
    }

    /// Attempts to lock the rest of a PI chain, starting from the (already locked) [`Thread`]
    /// node given by `start`.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    /// - The active transaction has not yet been finalized, and no downstream locks in
    ///   `start.owner()`'s PI chain are already held.
    /// - If this call returns [`ChainLockResult::Ok`], any downstream locks acquired in
    ///   `start.owner()`'s PI chain are properly unlocked before ending the transaction.
    #[inline]
    pub unsafe fn lock_pi_chain_from_thread(
        start: &mut ChainLockProof<'_, Thread>,
        clt_token: &ChainLockTransactionToken,
    ) -> ChainLockResult {
        assert_transaction_active(clt_token);
        let wq = start.wait_queue_state().blocking_wait_queue(start.token());

        let Some(wq) = wq else {
            return ChainLockResult::Ok;
        };

        // Note: If we refuse cycles, the only possible variant return type for
        // `lock_pi_chain_common` is `ChainLockResult`.
        let start = PiChainNodeRef::WaitQueue(wq);
        // SAFETY: `wq` is `start.owner()`'s blocking wait queue, which is live while the thread is
        // blocked in it and its lock is held, and which carries provenance over the enclosing
        // `OwnedWaitQueue` if its magic is `OWNED_MAGIC` (`blocking_wait_queue` safety
        // invariant). It is the first node downstream of `start.owner()`, so (per our caller) its
        // lock is not held, and neither are the locks downstream of it.
        unsafe { Self::lock_pi_chain_common_refuse_cycle(start, clt_token) }
    }

    /// Attempts to lock the rest of a PI chain, starting from the (already locked)
    /// [`WaitQueueBase`] node given by `start`.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    /// - The active transaction has not yet been finalized, and no downstream locks in
    ///   `start.owner()`'s PI chain are already held.
    /// - If `start.owner().magic() == OWNED_MAGIC`, `start.owner()` is the `base` subobject of a
    ///   live [`OwnedWaitQueue`] and was derived from a pointer with provenance over the
    ///   enclosing [`OwnedWaitQueue`] (see [`Self::downcast_to_owq`]; prefer
    ///   [`Self::lock_pi_chain`] for an `OwnedWaitQueue`).
    /// - If this call returns [`ChainLockResult::Ok`], any downstream locks acquired in
    ///   `start.owner()`'s PI chain are properly unlocked before ending the transaction.
    #[inline]
    pub unsafe fn lock_pi_chain_from_wait_queue(
        start: &mut ChainLockProof<'_, WaitQueueBase>,
        clt_token: &ChainLockTransactionToken,
    ) -> ChainLockResult {
        assert_transaction_active(clt_token);
        // SAFETY: `start` proves `start.owner().lock()` is held (and is not used during the
        // call), and the caller upholds the provenance requirements.
        let t = unsafe { Self::get_queue_owner(NonNull::from(start.owner()), clt_token) };

        let Some(t) = t else {
            return ChainLockResult::Ok;
        };
        // SAFETY: `t` owns `start.owner()`, whose lock is held (proven by `start`); a queue's
        // owner cannot exit (and so stays live) without first disowning the queue, which requires
        // that lock.
        let t: &Thread = unsafe { t.as_ref() };

        // SAFETY: `t` is the first node downstream of `start.owner()`, so (per our caller) its
        // lock is not held, and neither are the locks downstream of it.
        unsafe { Self::lock_pi_chain_common_refuse_cycle(PiChainNodeRef::Thread(t), clt_token) }
    }

    /// Attempts to lock the rest of a PI chain, starting from the (already locked)
    /// [`OwnedWaitQueue`] node given by `start`.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    /// - The active transaction has not yet been finalized, and no downstream locks in
    ///   `start.owner()`'s PI chain are already held.
    /// - If this call returns [`ChainLockResult::Ok`], any downstream locks acquired in
    ///   `start.owner()`'s PI chain are properly unlocked before ending the transaction.
    #[inline]
    pub unsafe fn lock_pi_chain(
        start: &mut ChainLockProof<'_, Self>,
        clt_token: &ChainLockTransactionToken,
    ) -> ChainLockResult {
        assert_transaction_active(clt_token);
        // The owner is read directly through `start` (rather than by downcasting a
        // `WaitQueueBase`), which is equivalent to `lock_pi_chain_from_wait_queue` for an
        // `OwnedWaitQueue`.
        let Some(t) = start.owner_thread() else {
            return ChainLockResult::Ok;
        };
        // SAFETY: `t` owns `start.owner()`, whose lock is held (proven by `start`); a queue's
        // owner cannot exit (and so stays live) without first disowning the queue, which requires
        // that lock.
        let t: &Thread = unsafe { t.as_ref() };

        // SAFETY: `t` is the first node downstream of `start.owner()`, so (per our caller) its
        // lock is not held, and neither are the locks downstream of it.
        unsafe { Self::lock_pi_chain_common_refuse_cycle(PiChainNodeRef::Thread(t), clt_token) }
    }

    /// Common handler for PI chain locking, starting from (and including) the node `start`.
    ///
    /// Returns `Err(ChainLockResult::Ok)` if the entire chain was locked, `Err(result)` if the
    /// operation failed (after unlocking any locks obtained by this call), or `Ok(stop_point)` if
    /// `B` is [`StopAtCycle`] and a cycle was detected at `stop_point` (leaving the path up to
    /// `stop_point` locked).
    ///
    /// # Safety
    ///
    /// See [`Self::lock_pi_chain_from_node`].
    #[inline(always)]
    pub(super) unsafe fn lock_pi_chain_common<B: LockingBehaviorTag, S: PiChainNode>(
        start: &S,
        clt_token: &ChainLockTransactionToken,
    ) -> Result<*const c_void, ChainLockResult> {
        // SAFETY: Forwarded from the caller (`pi_chain_node_ref` returns `start` itself, per the
        // `PiChainNode` safety requirements).
        unsafe { Self::lock_pi_chain_from_node::<B>(start.pi_chain_node_ref(), clt_token) }
            .map_err(ChainLockResult::from)
    }

    /// Common handler for PI chain locking, starting from (and including) the node `start`. See
    /// [`Self::lock_pi_chain_common`].
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    /// - The active transaction has not been finalized.
    /// - `start` is live, and is the first node this call attempts to lock. If `B` is
    ///   [`RefuseCycle`], `start`'s lock must *not* be held by the active transaction
    ///   (encountering a held lock downstream of it fails with [`ChainLockResult64::Cycle`], after
    ///   releasing every lock this call acquired). If `B` is [`StopAtCycle`], the lock of `start`
    ///   or of any node downstream of it may already be held by the active transaction: the walk
    ///   stops at the first such node (without acquiring it), and returns it as the stop point.
    /// - If `start` is a wait queue whose magic is [`OWNED_MAGIC`](super::OWNED_MAGIC), its pointer
    ///   meets the requirements of [`Self::downcast_ptr`].
    /// - No proofs or guards for the nodes in `start`'s PI chain are used during the call.
    /// - If this returns `Err(ChainLockResult64::Ok)`, or `Ok(stop_point)`, the caller owns the
    ///   locks acquired by this call (the path from `start` up to, but excluding, `stop_point`),
    ///   and must eventually release them (for example, with [`Self::unlock_pi_chain_common`])
    ///   before the transaction ends.
    unsafe fn lock_pi_chain_from_node<B: LockingBehaviorTag>(
        start: PiChainNodeRef<'_>,
        clt_token: &ChainLockTransactionToken,
    ) -> Result<*const c_void, ChainLockResult64> {
        let stop_at_cycle = B::BEHAVIOR == LockingBehavior::StopAtCycle;
        let mut next_thread: Option<&Thread> = None;
        let mut next_wq: Option<NonNull<WaitQueueBase>> = None;
        let mut skip_thread_lock = false;

        match start {
            PiChainNodeRef::Thread(start) => next_thread = Some(start),
            PiChainNodeRef::WaitQueue(start) => {
                next_wq = Some(start);
                skip_thread_lock = true;
            }
        }

        loop {
            if !skip_thread_lock {
                // If we hit the end of the chain, we are done.
                let Some(thread) = next_thread else {
                    return Err(ChainLockResult64::Ok);
                };

                // Try to lock the next thread; if we fail, implement the specified locking
                // behavior.  We always propagate Backoff error codes.  In the case of a
                // detected cycle, we either propagate the error, or we leave the current
                // path locked and report the location of the cycle in our return code.
                // SAFETY: No proof or guard for `thread` is live.
                if let Err(result) = unsafe { raw_lock(thread) }.acquire_or_result(clt_token) {
                    if stop_at_cycle && result == ChainLockResult::Cycle {
                        return Ok(core::ptr::from_ref(thread).cast());
                    }

                    // SAFETY: `start` is live (per our caller).
                    if unsafe { start.is_held(clt_token) } {
                        // SAFETY: `start`'s lock and the path up to `thread` are held, and
                        // `start` meets the provenance requirements (per our caller).
                        unsafe {
                            Self::unlock_pi_chain_from_node(
                                start,
                                core::ptr::from_ref(thread).cast(),
                                clt_token,
                            );
                        }
                    }

                    return Err(result.into());
                }
                // We just checked for success, and now hold the thread's lock.
                // SAFETY: `thread`'s lock was just acquired.
                let thread_proof = unsafe { assume_locked(thread) };
                let state = thread_proof.wait_queue_state();
                next_wq = state.blocking_wait_queue(thread_proof.token());
            }
            skip_thread_lock = false;

            // If we hit the end of the chain, we are done.
            let Some(wq) = next_wq else {
                return Err(ChainLockResult64::Ok);
            };
            let wq_stop_point: *const c_void = wq.as_ptr().cast_const().cast();

            // SAFETY: `wq` is either `start` (live, per our caller) or the blocking wait queue of
            // the previous (locked) thread, which is live while that thread is blocked in it.
            let wq_ref: &WaitQueueBase = unsafe { wq.as_ref() };
            // SAFETY: No proof or guard for `wq` is live.
            if let Err(result) = unsafe { raw_lock(wq_ref) }.acquire_or_result(clt_token) {
                if stop_at_cycle && result == ChainLockResult::Cycle {
                    return Ok(wq_stop_point);
                }

                // SAFETY: `start` is live (per our caller).
                if unsafe { start.is_held(clt_token) } {
                    // SAFETY: `start`'s lock and the path up to `wq` are held, and `start` meets
                    // the provenance requirements (per our caller).
                    unsafe { Self::unlock_pi_chain_from_node(start, wq_stop_point, clt_token) };
                }

                return Err(result.into());
            }

            // SAFETY: `wq`'s lock was just acquired, and it is either `start` (which meets the
            // provenance requirements, per our caller) or a blocking wait queue (which carries
            // provenance over the enclosing `OwnedWaitQueue`, per the `blocking_wait_queue` safety
            // invariant).
            let owner = unsafe { Self::get_queue_owner(wq, clt_token) };
            // SAFETY: The owner of `wq` stays live while `wq`'s lock (just acquired, and held
            // until the chain is unlocked) is held, since an owner must disown the queue (which
            // requires that lock) before exiting.
            next_thread = owner.map(|t| unsafe { t.as_ref() });
            next_wq = None;
        }
    }

    /// Locks the rest of the PI chain starting from (and including) `start`, refusing cycles.
    ///
    /// # Safety
    ///
    /// See [`Self::lock_pi_chain_from_node`].
    #[inline(always)]
    unsafe fn lock_pi_chain_common_refuse_cycle(
        start: PiChainNodeRef<'_>,
        clt_token: &ChainLockTransactionToken,
    ) -> ChainLockResult {
        // SAFETY: Forwarded from the caller.
        unsafe { Self::lock_pi_chain_from_node::<RefuseCycle>(start, clt_token) }
            .unwrap_err()
            .into()
    }

    /// Common handler for PI chain unlocking. Releases `start`'s lock, and the locks of the nodes
    /// downstream of `start` which are held, stopping at `stop_point` (if non-null).
    ///
    /// # Safety
    ///
    /// See [`Self::unlock_pi_chain_from_node`].
    #[inline]
    pub(crate) unsafe fn unlock_pi_chain_common<S: PiChainNode>(
        start: &S,
        stop_point: *const c_void,
        clt_token: &ChainLockTransactionToken,
    ) {
        let start = start.pi_chain_node_ref();
        // SAFETY: Forwarded from the caller (`pi_chain_node_ref` returns `start` itself, per the
        // `PiChainNode` safety requirements).
        unsafe { Self::unlock_pi_chain_from_node(start, stop_point, clt_token) }
    }

    /// Common handler for PI chain unlocking. See [`Self::unlock_pi_chain_common`].
    ///
    /// # Safety
    ///
    /// The caller must ensure that `start` is live, that `start`'s lock, and the locks of the held
    /// nodes downstream of `start` (up to `stop_point`, if non-null), are held by the active
    /// transaction, that no proofs or guards for those nodes are used during or after the call,
    /// and that if `start` is a wait queue whose magic is [`OWNED_MAGIC`](super::OWNED_MAGIC), its
    /// pointer meets the requirements of [`Self::downcast_ptr`].
    pub(crate) unsafe fn unlock_pi_chain_from_node(
        start: PiChainNodeRef<'_>,
        stop_point: *const c_void,
        clt_token: &ChainLockTransactionToken,
    ) {
        let mut next_thread: Option<&Thread> = None;
        let mut next_wq: Option<NonNull<WaitQueueBase>>;

        let should_stop_thread = |t: Option<&Thread>| -> bool {
            if !stop_point.is_null() {
                let stop_point_match = t.is_some_and(|t| core::ptr::addr_eq(stop_point, t));
                debug_assert!(t.is_some());
                debug_assert!(stop_point_match || t.is_some_and(|t| t.lock().is_held(clt_token)));
                stop_point_match
            } else {
                t.is_none_or(|t| !t.lock().is_held(clt_token))
            }
        };

        // `wq` (if any) must be live: it is the blocking wait queue of a thread whose lock is
        // held, and this is called before that lock is released.
        let should_stop_wait_queue = |wq: Option<NonNull<WaitQueueBase>>| -> bool {
            // SAFETY: `wq` is live (see above); the reference is only used to read its lock.
            let wq: Option<&WaitQueueBase> = wq.map(|wq| unsafe { wq.as_ref() });
            if !stop_point.is_null() {
                let stop_point_match = wq.is_some_and(|wq| core::ptr::addr_eq(stop_point, wq));
                debug_assert!(wq.is_some());
                debug_assert!(
                    stop_point_match || wq.is_some_and(|wq| wq.lock().is_held(clt_token))
                );
                stop_point_match
            } else {
                wq.is_none_or(|wq| !wq.lock().is_held(clt_token))
            }
        };

        // Returns the blocking wait queue of `thread`.
        //
        // # Safety
        //
        // `thread`'s lock must be held by the active transaction, with no other proof or guard for
        // `thread` used during the call.
        #[inline]
        unsafe fn blocking_wait_queue_of(thread: &Thread) -> Option<NonNull<WaitQueueBase>> {
            // SAFETY: Forwarded from the caller.
            let thread_proof = unsafe { assume_locked(thread) };
            thread_proof.wait_queue_state().blocking_wait_queue(thread_proof.token())
        }

        // We must currently be holding the starting node's lock.  If we found our
        // stopping point, have no next node, or we are not currently holding the next
        // node's lock, we are done.
        debug_assert!(!core::ptr::addr_eq(start.as_ptr(), stop_point));
        match start {
            PiChainNodeRef::Thread(start_thread) => {
                // SAFETY: The caller guarantees `start`'s lock is held.
                next_wq = unsafe { blocking_wait_queue_of(start_thread) };

                // Make sure that we check our stop condition before drop our current node
                // lock (here and below).  Otherwise, it is possible that the next node is
                // not locked, and can go away as soon as we drop the lock on our upstream
                // node (here and below).
                let stop = should_stop_wait_queue(next_wq);
                // SAFETY: The caller guarantees `start`'s lock is held and unused elsewhere.
                unsafe { raw_lock(start_thread) }.release(clt_token);
                if stop {
                    return;
                }
            }
            PiChainNodeRef::WaitQueue(start_wq) => {
                // SAFETY: The caller guarantees `start_wq`'s lock is held and the requirements of
                // `downcast_ptr`.
                let owner = unsafe { Self::get_queue_owner(start_wq, clt_token) };
                // SAFETY: The owner is live while `start_wq`'s lock is held (an owner must disown
                // the queue, which requires that lock, before exiting). It is only used after
                // that lock is released if `should_stop_thread` found its own lock held.
                next_thread = owner.map(|t| unsafe { t.as_ref() });
                next_wq = None;
                let stop = should_stop_thread(next_thread);
                // SAFETY: The caller guarantees `start` is live, and that its lock is held and
                // unused elsewhere.
                unsafe { raw_lock(start_wq.as_ref()) }.release(clt_token);
                if stop {
                    return;
                }
            }
        }

        loop {
            // The first time entering the loop, the next thread may be `None` if the
            // initial node was a wait queue. After that, there should always be a next
            // thread, and it should be locked (as we always check `is_held` before
            // releasing the previous node's lock).
            if let Some(thread) = next_thread {
                // If we do not have a next node, or that next node is not locked, we can
                // drop the thread's lock and get out.  Note: it is important to make the
                // check to see if the next node is locked before dropping the thread's
                // lock.  Otherwise, it would be possible for us to realize that we have a
                // next node, drop the thread's lock, then have that next node destroyed
                // before we are able to check to see if we have it locked.
                // SAFETY: `thread`'s lock is held (checked before releasing the previous node's
                // lock).
                next_wq = unsafe { blocking_wait_queue_of(thread) };
                {
                    let stop = should_stop_wait_queue(next_wq);
                    // SAFETY: `thread`'s lock is held (checked before releasing the previous
                    // node's lock) and unused elsewhere.
                    unsafe { raw_lock(thread) }.release(clt_token);
                    if stop {
                        return;
                    }
                }
            }

            // At this point, there should always be a next wait queue, and it should
            // always be locked (as we always check `is_held` before releasing the
            // previous node's lock).
            let Some(wq) = next_wq else {
                unreachable!("PI chain unlock reached a thread with no blocking wait queue");
            };

            // See the note above, we need to check to see if there is a next node, and
            // that we have it locked _before_ dropping the locked WQ's lock.
            // SAFETY: `wq`'s lock is held, and blocking wait queues carry provenance over the
            // enclosing `OwnedWaitQueue` if their magic is `OWNED_MAGIC` (`blocking_wait_queue`
            // safety invariant).
            let owner = unsafe { Self::get_queue_owner(wq, clt_token) };
            // SAFETY: The owner is live while `wq`'s lock is held (an owner must disown the queue,
            // which requires that lock, before exiting). It is only used after that lock is
            // released if `should_stop_thread` found its own lock held.
            next_thread = owner.map(|t| unsafe { t.as_ref() });
            {
                let stop = should_stop_thread(next_thread);
                // SAFETY: `wq` is live and its lock is held (checked before releasing the
                // previous node's lock), and unused elsewhere.
                unsafe { raw_lock(wq.as_ref()) }.release(clt_token);
                next_wq = None;
                if stop {
                    return;
                }
            }
        }
    }
}
