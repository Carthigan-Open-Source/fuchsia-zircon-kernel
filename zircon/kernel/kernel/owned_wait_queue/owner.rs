// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::pi_chain::{RefuseCycle, StopAtCycle};
use super::propagate::{ADD_SINGLE_EDGE_OP, REMOVE_SINGLE_EDGE_OP};
use super::{
    IWakeRequeueHook, OWNED_MAGIC, OwnedWaitQueue, assume_locked, assume_synchronized_read_only,
    raw_lock, same_thread, thread_stop_point, unlock_owner_chain,
};
use crate::kconcurrent::{
    Action, ChainLockProof, ChainLockResult, ChainLockTransaction, ChainLockTransactionToken,
    ChainLocked, DONE, EAGER_RESCHED_DISABLE_AND_IRQ_SAVE_OPTION, IRQ_SAVE_OPTION, OwnerGuard,
    TransactionResult, acquire_both_or_backoff, assert_no_transaction_active,
    assert_transaction_active, clt_tag, debug_assert_lock_not_held,
    debug_assert_no_transaction_active,
};
use crate::kernel::deadline::Deadline;
use crate::kernel::scheduler;
use crate::kernel::scheduler_state::ThreadStateKind;
use crate::kernel::thread::{PreemptDisabledToken, Thread, ThreadPtr};
use crate::kernel::wait_queue::{
    ForceInheritance, Interruptible, ResourceOwnership, WaitQueueBase, assert_in_wait_queue,
};
use core::ffi::c_void;
use core::ptr::NonNull;
use zx_status::Status;
use zx_types::ZX_ERR_INTERNAL_INTR_KILLED;

/// A small struct which contains details about the locking used in order to prepare for a
/// [`OwnedWaitQueue::block_and_assign_owner`] operation. See
/// [`OwnedWaitQueue::lock_for_baao_operation_or_backoff`] for details.
#[repr(C)]
#[must_use]
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct BAAOLockingDetails {
    /// The validated new owner (if any) of the queue.
    new_owner: Option<ThreadPtr>,
    /// Opaque identity of the PI-chain node at which unlocking stops; compared by address only
    /// and never dereferenced.
    stop_point: *const c_void,
}

impl BAAOLockingDetails {
    /// Creates a new `BAAOLockingDetails` with the given `initial_new_owner`.
    #[inline]
    const fn new(initial_new_owner: Option<ThreadPtr>) -> Self {
        Self { new_owner: initial_new_owner, stop_point: core::ptr::null() }
    }

    /// Returns the validated new owner recorded during the BAAO lock operation, if any.
    #[inline]
    pub const fn new_owner(&self) -> Option<ThreadPtr> {
        self.new_owner
    }
}

impl Default for BAAOLockingDetails {
    #[inline]
    fn default() -> Self {
        Self::new(None)
    }
}

/// Alias for [`BAAOLockingDetails`], used when locking for an owner replacement.
type ReplaceOwnerLockingDetails = BAAOLockingDetails;

/// Details of the locking performed in order to prepare for a fused wake-one +
/// block-and-assign-owner (`futex_swap`) operation. See
/// [`OwnedWaitQueue::lock_for_swap_operation_or_backoff`] for details.
#[must_use]
pub struct SwapLockingDetails<'a> {
    /// The waiter selected to be woken from the wake queue (if any).
    woken: Option<OwnerGuard<'a, Thread>>,
    /// The owner change of the wait queue.
    baao: BAAOLockingDetails,
    new_owner_stop_point: *const c_void,
    /// Opaque identity of the node at which unlocking the wake queue's old owner's PI chain
    /// stops; compared by address only and never dereferenced.
    old_wake_queue_owner_stop_point: *const c_void,
    /// The wake queue's guard, kept by [`OwnedWaitQueue::dequeue_swap_wake_waiter_locked`] while
    /// one of the wait queue's owner chains runs through the wake queue.
    wake_guard: Option<OwnerGuard<'a, OwnedWaitQueue>>,
}

impl SwapLockingDetails<'_> {
    /// Returns the validated new owner of the wait queue recorded during the swap lock operation,
    /// if any.
    #[inline]
    pub const fn new_owner(&self) -> Option<ThreadPtr> {
        self.baao.new_owner()
    }
}

/// The details and guards held after a successful
/// [`OwnedWaitQueue::lock_for_swap_operation_or_backoff`]: the locking details, and the guards of
/// the wake queue, of the wait queue, and of the blocking thread.
pub type SwapGuards<'a> = (
    SwapLockingDetails<'a>,
    OwnerGuard<'a, OwnedWaitQueue>,
    OwnerGuard<'a, OwnedWaitQueue>,
    OwnerGuard<'a, Thread>,
);

impl OwnedWaitQueue {
    /// Releases ownership of all wait queues currently owned by `t` and updates bookkeeping as
    /// appropriate. This is meant to be called from the thread itself and therefore it is assumed
    /// that the thread in question is not blocked on any other wait queues.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `t` is an exiting [`Thread`] in `THREAD_RUNNING` state with
    /// `can_own_wait_queues_` set to `false` and not blocked in any wait queue
    /// (`blocking_wait_queue_ == nullptr`).
    pub unsafe fn disown_all_queues(t: &Thread) {
        assert_no_transaction_active();
        let do_transaction = |token: &ChainLockTransactionToken| -> TransactionResult<()> {
            // We should have cleared the "can own wait queues" flag by now, which
            // should guarantee that we cannot possibly become the owner of any new
            // queues.  Our state, however, should still be "RUNNING".  Once we have
            // finally emptied the our list of owned queues, the exiting thread can
            // fully transition to the DEATH state.
            let mut guard = OwnerGuard::new(t, token);
            {
                let t_proof = guard.proof();
                debug_assert!(!t_proof.can_own_wait_queues());
                debug_assert!(t_proof.state() == ThreadStateKind::Running);
                debug_assert!(
                    t_proof.wait_queue_state().blocking_wait_queue(t_proof.token()).is_none()
                );
            }

            while let Some(queue) = guard.proof().owned_wait_queues().front().map(NonNull::from) {
                // SAFETY: `queue` is owned by `t`, and an `OwnedWaitQueue` cannot be destroyed
                // while it has an owner, which cannot change without holding `t`'s lock (held via
                // `guard`).
                let queue: &OwnedWaitQueue = unsafe { queue.as_ref() };

                let Some(mut queue_guard) = OwnerGuard::acquire_or_backoff(queue, token) else {
                    return Action::Backoff.into();
                };

                // SAFETY: `t` is `queue`'s current owner (`queue` is on `t`'s owned list).
                unsafe {
                    queue_guard.proof().reset_owner(&mut guard.proof());
                }
                queue_guard.release();
            }

            // Finalization is a bit strange here.  Typically, we obtain all of the
            // locks we will need for an operation, finalize our transaction, and then
            // actually perform the operation.  In other words, aside from gathering our
            // locks, we are doing no work in the pre-finalization stage.
            //
            // In this case, we are unlinking `t` from all of the queues is currently
            // owns; obtaining each queue lock as we go, doing the actual work of
            // unlinking the queue, and then dropping the queue lock before proceeding
            // to the next.  So, we are doing actual work in what would have otherwise
            // been the "pre-finalization" stage of things.
            //
            // So, when looking at lock contention statistics for this transaction,
            // users need to take into account that contention times include all of the
            // actual work done in the operation, not just the lock collection phase.
            ChainLockTransaction::finalize(token);

            DONE.into()
        };
        ChainLockTransaction::until_done(
            IRQ_SAVE_OPTION,
            clt_tag!("OwnedWaitQueue::DisownAllQueues"),
            do_transaction,
        );
    }
}

/// Locked operations for an [`OwnedWaitQueue`] guarded by its lock.
impl ChainLockProof<'_, OwnedWaitQueue> {
    /// Attempts to obtain all of the locks needed for a BAAO operation while already holding this
    /// queue's lock. On success, the current thread's lock will have been obtained in addition to
    /// any other locks in the PI chain which are needed, and the details of the locking operation
    /// will be returned along with `current_thread`'s [`OwnerGuard`]. On failure, returns `None`
    /// after dropping any locks which had been obtained (other than `self.owner().lock()`).
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    /// - The active transaction has not yet been finalized.
    /// - `current_thread` is the valid, currently executing [`Thread`] in `THREAD_RUNNING` state.
    /// - Neither `current_thread.lock()` nor any lock in `self.owner()`'s or `new_owner`'s
    ///   downstream PI chain is currently held.
    /// - If this call returns `Some`, the caller must finalize the transaction and subsequently
    ///   release the acquired locks via [`OwnedWaitQueue::block_and_assign_owner_locked`] or
    ///   [`OwnedWaitQueue::cancel_baao_operation_locked`] without intervening mutations to the
    ///   queue or locks.
    #[inline]
    pub(crate) unsafe fn try_lock_for_baao_operation_locked<'a>(
        &mut self,
        current_thread: &'a Thread,
        new_owner: Option<&Thread>,
        clt_token: &'a ChainLockTransactionToken,
    ) -> Option<(BAAOLockingDetails, OwnerGuard<'a, Thread>)> {
        assert_transaction_active(clt_token);
        debug_assert_lock_not_held(current_thread.lock());
        debug_assert!(core::ptr::eq(
            current_thread.as_raw(),
            // SAFETY: Multi-threading is initialized when blocking a thread.
            unsafe { ThreadPtr::current() }.as_raw()
        ));

        // Start by trying to obtain the current thread's lock.
        let current_thread_guard = OwnerGuard::acquire_or_backoff(current_thread, clt_token)?;

        // Now attempt to lock the rest of the old owner/new owner chain, backing
        // off if we have to.  This common code path with automatically deal with
        // nack'ing the proposed new owner when appropriate.
        // SAFETY: `self` proves this queue's lock is held, the transaction is not finalized, the
        // caller guarantees no other PI chain locks are held (`current_thread`, the blocking
        // thread, was just locked above), and `new_owner` is a live thread.
        let result = unsafe {
            self.lock_for_owner_replacement(
                new_owner,
                Some(ThreadPtr::from(current_thread)),
                false,
                false,
                clt_token,
            )
        };
        let details = match result {
            Err(lock_res) => {
                // The only valid lock result we can get back from this operation is
                // Backoff.  `lock_for_owner_replacement` should handle any cycles, and if the
                // locking operation succeeds, it is going to return locking details
                // instead of an "OK" `ChainLockResult`.
                debug_assert!(lock_res == ChainLockResult::Backoff);
                current_thread_guard.release();
                return None;
            }
            Ok(details) => details,
        };

        // Success, return the locking details.
        Some((details, current_thread_guard))
    }

    /// Obtains the locks needed to replace this queue's owner with `new_owner_in`, potentially
    /// rejecting (replacing with `None`) the proposed new owner if it would form a cycle or is not
    /// allowed to own wait queues.
    ///
    /// Returns:
    /// - `Ok(details)` on success, holding the locks of the PI chains of the validated new owner
    ///   (`details.new_owner`, which is `None` if the proposal was rejected) and of the current
    ///   owner (up to `details.stop_point`, if non-null). The caller must eventually release them.
    /// - `Err(ChainLockResult::Backoff)` if the transaction must back off, after releasing every
    ///   lock acquired by this call.
    /// - `Err(ChainLockResult::Cycle)` (only if `propagate_new_owner_cycle_error`) if the proposed
    ///   new owner would form a cycle, holding no locks acquired by this call.
    ///
    /// # Safety
    ///
    /// The caller must ensure that the active transaction is not finalized, and that no locks in
    /// the PI chains of this queue's current owner or `new_owner_in` are held (other than
    /// `new_owner_in`'s own lock if `new_owner_is_locked`, and `blocking_thread`'s lock, if any).
    unsafe fn lock_for_owner_replacement(
        &mut self,
        new_owner_in: Option<&Thread>,
        blocking_thread: Option<ThreadPtr>,
        propagate_new_owner_cycle_error: bool,
        new_owner_is_locked: bool,
        clt_token: &ChainLockTransactionToken,
    ) -> Result<ReplaceOwnerLockingDetails, ChainLockResult> {
        // We are holding the queue lock, and we have a proposed new owner.  We need
        // to hold all of appropriate locks, and potentially nak the new owner
        // proposal.
        //
        // Start with the most trivial reason we might disallow a chosen new owner.
        // The new owner of a wait queue cannot be the same as the thread who is
        // blocking as this would obviously generate an immediate cycle.  We can
        // trivially check for that and rule it out first thing.
        //
        // After that, we need to consider a few different special cases.
        //
        // In each of these cases, it is possible for us to detect a cycle which would
        // be created if the operation were allowed to proceed as requested.
        // Currently, we do not allow these operations to fail (users must always be
        // able to block their threads), and we do not have a defined job policy which
        // would allow us to terminate a process which attempts to create a PI cycle.
        // So, for now, instead we simply change the new owner to become "nothing",
        // preventing the cycle from forming in the first place.
        //
        // Case 1 : new owner == old owner
        //
        // If the old owner and the new owner are the same, we simply attempt to
        // lock the path starting from the current owner.  If this detects a cycle,
        // we will start again, but this time with new owner == None != old
        // owner.  This can happen if there is a thread blocking which the new owner
        // is currently blocked upstream from.  For example, in the diagram below, if
        // T3 attempts to block in Q1, declaring T1 to be the queue owner.
        //
        // +----+     +----+     +----+     +----+     +----+     +----+
        // | Q1 | --> | T1 | --> | Q2 | --> | T2 | --> | Q3 | --> | T3 |
        // +----+     +----+     +----+     +----+     +----+     +----+
        //
        // Case 2 : new owner != old owner && new owner != None
        //
        // We are either adding a new owner, or replacing an exiting owner with a
        // new one.  Start by locking the new owner path.  If this detects a cycle,
        // we set the newly proposed owner to None and start again.  Otherwise,
        // once the new owner path is locked, we proceed as in case #2 but with a
        // small modification.  If following the old owner path leads to a detected
        // cycle, it could be for one of two reasons.  If this is a BAAO operation, it
        // may be that the addition of the blocking thread to the target wait queue
        // would introduce a cycle (as in case #2), or it could be that the old owner
        // path converges with the new owner path.  Neither one of these cases is
        // illegal; we just need to stop locking the old path when we hit this
        // intersection point, and remember that when it comes time to unlock the old
        // path after removing the old owner, we need to stop when we encounter this
        // intersection point.
        //
        // Case 3 : new owner != old owner && new owner == None
        //
        // If we are removing an existing owner, then we can simply lock the old owner
        // path, tolerating any cycles we encounter (but marking where they are) in
        // the process.  If we end up detecting a cycle, it can only be because we are
        // involved in a BAAO operation, and the old owner is was blocked behind the
        // thread who is currently blocking.  All we need to do is assert this, and
        // make sure that when we are unlocking the old owner path that we stop at the
        // blocking thread and do not go any further.
        //
        // If we detect a cycle for any other reason, there must be something wrong.
        // The old owner cannot be involved in a path which does not pass through a
        // thread which is blocking.  If it were, it would imply that there was
        // already a cycle in the graph before the proposed BAAO operation (which
        // would violate the PI graph invariants).

        let mut details = ReplaceOwnerLockingDetails::new(new_owner_in.map(ThreadPtr::from));
        let new_owner = &mut details.new_owner;
        let old_owner = self.owner_thread();
        let old_owner_is_blocking = blocking_thread == old_owner;
        let this_ptr: *const c_void = core::ptr::from_ref(self.owner()).cast();

        // Disallow the trivial case of "the new owner cannot also be the blocking
        // thread" before getting in handling the more complicated cases.
        if *new_owner == blocking_thread {
            *new_owner = None;
        }

        // Case 1, try to validate our existing owner (if any)
        if *new_owner == old_owner {
            // If we have no owner, and we are not assigning a new owner, then we are
            // done.
            let Some(owner) = *new_owner else {
                return Ok(details);
            };
            // SAFETY: The owner of a queue is a live thread which cannot change while this
            // queue's lock is held.
            let owner: &Thread = unsafe { owner.as_ref() };
            // If the new owner is locked, then we are done.
            debug_assert!(!new_owner_is_locked);

            // Lock the chain starting from the current owner.  This is case 1 where the old
            // owner and proposed new owner are the same.  Since the new owner cannot be
            // the blocking thread, this means that we can be sure that the old owner is
            // also not the blocking thread.
            debug_assert!(!old_owner_is_blocking);
            // SAFETY: `owner` is live (see above), and the transaction is not finalized. With
            // `StopAtCycle`, any lock which is already held (such as the blocking thread's) is
            // reported as the stop point rather than acquired.
            let result = unsafe {
                OwnedWaitQueue::lock_pi_chain_common::<StopAtCycle, Thread>(owner, clt_token)
            };
            let mut stop_point: *const c_void = core::ptr::null();

            // If we didn't detect a cycle, and the existing owner is allowed to own
            // wait queues (not in the process of exiting) we are finished.  We either
            // succeeded and can simply get out holding the locks we have, or we failed
            // an need to back-off (which we can do immediately since we didn't obtain
            // any new locks).
            match result {
                Err(lock_res) => {
                    if lock_res != ChainLockResult::Ok {
                        debug_assert!(lock_res == ChainLockResult::Backoff);
                        return Err(lock_res);
                    }

                    owner.lock().assert_held(clt_token);
                    // SAFETY: `owner`'s lock was just acquired.
                    if unsafe { assume_locked(owner) }.can_own_wait_queues() {
                        return Ok(details);
                    }
                }
                Ok(cycle_stop_point) => {
                    // We found a cycle which would have been formed by attempting to block a
                    // thread who is currently downstream of this queue's owner.  Assert this,
                    // then drop the locks we acquired and force the new owner to be None in
                    // order to break the cycle.  Then proceed to the new_owner != old_owner
                    // logic (since, they no longer match).
                    //
                    // Note: we may not have locked anything at all.  It is possible that
                    // someone attempted to block this queue's current owner in the queue
                    // itself.  We need to make sure to check for this special case before
                    // calling `unlock_pi_chain_common`.
                    stop_point = cycle_stop_point;
                    debug_assert!(
                        stop_point == thread_stop_point(blocking_thread),
                        "Detected cycle point is not the blocking thread.  (BT {:?} this {:p} \
                         stop_point {:p})",
                        blocking_thread,
                        this_ptr,
                        stop_point
                    );
                }
            }

            // If we made it to this point, we either detected an unacceptable cycle, or
            // our new owner was rejected because it is exiting and is not allowed to
            // take ownership of the queue.  Unlock any locks that we held, reject the
            // new owner proposal, and fall into case 3.
            if owner.lock().is_held(clt_token) {
                // SAFETY: `owner`'s chain up to `stop_point` was locked above.
                unsafe { OwnedWaitQueue::unlock_pi_chain_common(owner, stop_point, clt_token) };
            }
            *new_owner = None;
        }

        // If we made it this far, we must be in case 2 or 3 (the owner is changing)
        debug_assert!(*new_owner != old_owner);

        // Case 2, we are replacing the old owner (if any) with a new one;
        if let Some(new_owner_ref) = new_owner_in.filter(|_| new_owner.is_some()) {
            // `new_owner` is only ever reset to `None`, so if it is `Some`, it is `new_owner_in`.
            debug_assert!(same_thread(*new_owner, Some(new_owner_ref)));
            // Start by attempting to lock the new owner path.
            let new_owner_lock_res = if !new_owner_is_locked {
                // SAFETY: `new_owner_ref` is live, the transaction is not finalized, and (per our
                // caller) its lock is not held, since `new_owner_is_locked` is false and it is not
                // the blocking thread (checked above).
                unsafe {
                    OwnedWaitQueue::lock_pi_chain_common::<RefuseCycle, Thread>(
                        new_owner_ref,
                        clt_token,
                    )
                }
                .unwrap_err()
            } else {
                ChainLockResult::Ok
            };

            if new_owner_lock_res == ChainLockResult::Ok {
                // Things went well and we got the locks.  Check to make sure that our new
                // owner is actually allowed to own wait queues before proceeding.
                let can_own_wait_queues = {
                    new_owner_ref.lock().assert_held(clt_token);
                    // SAFETY: `new_owner_ref`'s lock is held.
                    unsafe { assume_locked(new_owner_ref) }.can_own_wait_queues()
                };
                if !can_own_wait_queues {
                    // Our new owner is not allowed to own queues.  Unlock it, and reject the
                    // proposal.
                    if !new_owner_is_locked {
                        // SAFETY: `new_owner_ref`'s chain was locked above.
                        unsafe {
                            OwnedWaitQueue::unlock_pi_chain_common(
                                new_owner_ref,
                                core::ptr::null(),
                                clt_token,
                            );
                        }
                    }
                    *new_owner = None;
                    if old_owner.is_none() {
                        return Ok(details);
                    }
                }

                // We now either hold the new owner chain, or have rejected the new owned
                // because it is not allowed to own queues.  If there is no current owner
                // we are finished.
                let Some(old_owner_ptr) = old_owner else {
                    return Ok(details);
                };

                // If we didn't reject the new owner, we now need to lock the old owner
                // chain.
                if new_owner.is_some() {
                    // Lock the old owner path, but tolerate a detected cycle.  There are
                    // two special edge cases to consider here:
                    //
                    // First, the old owner may be the thread who is blocking (and is
                    // declaring a different owner in the process).  The blocking thread is
                    // currently running, and therefore cannot itself be blocked (there is
                    // nothing downstream of it), and we already hold its lock.  So, if the
                    // blocking thread is the same as the old owner, there are no new locks
                    // to obtain. We just need to specify the blocking thread as the unlock
                    // stopping point for the operation.
                    //
                    // Second, while locking the old_owner path (old owner != blocking
                    // thread), we may run into the blocking thread (as in case 2), or we
                    // may run into a node which is also on the new owner path.  Either is
                    // OK since we are replacing the old owner with a (now validated) new
                    // one, we just need to remember where to stop unlocking after we have
                    // replaced the old owner with a new one.
                    let result = if !old_owner_is_blocking {
                        // SAFETY: The owner of a queue is a live thread which cannot change while
                        // this queue's lock is held, and the transaction is not finalized. Its
                        // lock is not held (per our caller, since it is not the blocking thread),
                        // and with `StopAtCycle`, any held downstream lock (on the new owner path,
                        // or the blocking thread's) is reported as the stop point.
                        unsafe {
                            OwnedWaitQueue::lock_pi_chain_common::<StopAtCycle, Thread>(
                                old_owner_ptr.as_ref(),
                                clt_token,
                            )
                        }
                    } else {
                        Ok(thread_stop_point(blocking_thread))
                    };
                    match result {
                        Err(old_owner_lock_res) => {
                            // Since we chose StopAtCycle behavior for locking the old_owner path,
                            // we know the result cannot be Cycle.  It is either OK (and
                            // we are done) or Backoff (and we need to try again).
                            debug_assert!(old_owner_lock_res != ChainLockResult::Cycle);
                            if old_owner_lock_res == ChainLockResult::Ok {
                                // Things went well, we are done.
                                return Ok(details);
                            }

                            // Need to back off and try again.  Drop the locks we were holding
                            // before restarting.
                            debug_assert!(old_owner_lock_res == ChainLockResult::Backoff);
                            if !new_owner_is_locked {
                                new_owner_ref.lock().assert_acquired(clt_token);
                                // SAFETY: `new_owner_ref`'s chain was locked above.
                                unsafe {
                                    OwnedWaitQueue::unlock_pi_chain_common(
                                        new_owner_ref,
                                        core::ptr::null(),
                                        clt_token,
                                    );
                                }
                            }
                            return Err(old_owner_lock_res);
                        }
                        Ok(stop_point) => {
                            // Success (although our paths intersect in some way).  Record our
                            // stopping point and get out.
                            details.stop_point = stop_point;
                            debug_assert!(details.stop_point != this_ptr);
                            return Ok(details);
                        }
                    }
                }
            } else if new_owner_lock_res == ChainLockResult::Backoff {
                // Need to back off and try again.  We should not be holding any new
                // locks, so we can just propagate the error up and out.
                return Err(new_owner_lock_res);
            } else {
                // We found a cycle, so we have to nack this new owner.  If the caller asked us to
                // propagate the error up the stack, we can just do so now.  We are not holding
                // any extra locks (yet). Otherwise, reject the new owner proposal (storing None
                // in the details structure we are going to return) and proceed as if the caller
                // is going remove the current owner entirely, instead of replacing it. If we
                // don't have a current owner, then we are finished.  If we do, we can simply
                // drop into the Case 2 handler (below).
                debug_assert!(new_owner_lock_res == ChainLockResult::Cycle);
                if propagate_new_owner_cycle_error {
                    return Err(ChainLockResult::Cycle);
                }

                *new_owner = None;
                if old_owner.is_none() {
                    return Ok(details);
                }
            }
        }

        // The only option left is that we are now in case 3; we are removing the
        // existing owner. We either started in that situation, or managed to get
        // there via one of our cycle detection mitigations.  Check the old owner path
        // to see if there is a temporary cycle that we need to deal with.
        debug_assert!(new_owner.is_none());
        let old_owner_ptr = old_owner.expect("case 3 requires an existing owner");

        // See case 2 (above).  If the old owner is the blocking thread, there is
        // nothing more to lock, and we need to remember to stop unlocking at the old
        // owner during owner reassignment.
        let result = if !old_owner_is_blocking {
            // SAFETY: The owner of a queue is a live thread which cannot change while this queue's
            // lock is held, and the transaction is not finalized. Its lock is not held (per our
            // caller, since it is not the blocking thread), and with `StopAtCycle`, any held
            // downstream lock (the blocking thread's) is reported as the stop point.
            unsafe {
                OwnedWaitQueue::lock_pi_chain_common::<StopAtCycle, Thread>(
                    old_owner_ptr.as_ref(),
                    clt_token,
                )
            }
        } else {
            Ok(thread_stop_point(blocking_thread))
        };
        let stop_point = match result {
            Err(lock_res) => {
                // Since we chose StopAtCycle behavior for locking the old_owner path, we
                // know the result cannot be Cycle.  It is either OK (and we are
                // done) or Backoff (and we need to try again).
                debug_assert!(lock_res != ChainLockResult::Cycle);
                if lock_res == ChainLockResult::Ok {
                    // Things went well, we are done.
                    return Ok(details);
                }

                // Need to back off and try again.  We are not holding any new locks, so we
                // can just propagate the error.
                debug_assert!(lock_res == ChainLockResult::Backoff);
                return Err(lock_res);
            }
            Ok(stop_point) => stop_point,
        };

        // We must have found a cycle.  If we did, we successfully locked up until
        // the point in the graph where that cycle was detected, and marked that as
        // our stop point.  Since we are removing the old owner, we know that there
        // must be a blocking thread, and the cycle we detected must have been found
        // at that point.  Assert this, then Record our stop point in the results
        // and we are done.
        details.stop_point = stop_point;
        debug_assert!(
            details.stop_point == thread_stop_point(blocking_thread),
            "Detected cycle point is not the blocking thread.  (BT {:?} this {:p} stop_point \
             {:p})",
            blocking_thread,
            this_ptr,
            details.stop_point
        );
        Ok(details)
    }

    /// Common logic for [`OwnedWaitQueue::assign_owner`] and
    /// [`OwnedWaitQueue::assign_owner_locked`].
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    /// - The transaction is not finalized, and no locks in the PI chains of this queue's owner or
    ///   `new_owner` are held (other than `new_owner`'s own lock if `new_owner_is_locked`, in
    ///   which case `new_owner`'s downstream PI chain is acyclic without `self.owner()`).
    /// - Interrupts and preemption are disabled, and no scheduler `queue_lock_` is held on the
    ///   current CPU.
    /// - Other than `self`, no conflicting `ChainLockProof`, `OwnerGuard`, or live borrow of
    ///   `SchedulerState`, `inherited_scheduler_state_storage` `KCell`, or
    ///   `WaitQueueInheritedSchedulerState` exists across the call for `self.owner()` or any node
    ///   in the PI chains of this queue's owner or `new_owner`.
    unsafe fn assign_owner_common(
        &mut self,
        new_owner: Option<&Thread>,
        new_owner_is_locked: bool,
        clt_token: &ChainLockTransactionToken,
        preempt_disabled_token: &PreemptDisabledToken,
    ) -> TransactionResult<Result<(), Status>> {
        // If the owner is not changing, we are already done.
        if same_thread(self.owner_thread(), new_owner) {
            return TransactionResult::Value(Ok(()));
        }

        // Obtain the locks needed to change owner.  If, while obtaining locks, we
        // detect that the new owner proposal would generate a cycle, we nak the
        // entire operation with a BAD_STATE error and change nothing.
        // SAFETY: Forwarded from the caller (`new_owner` is a live thread).
        let result = unsafe {
            self.lock_for_owner_replacement(new_owner, None, true, new_owner_is_locked, clt_token)
        };
        let details = match result {
            Err(lock_res) => {
                if lock_res == ChainLockResult::Cycle {
                    return TransactionResult::Value(Err(Status::BAD_STATE));
                }

                // The only other option here is that we are supposed to back off and try
                // again.  If we had succeeded, we would have gotten back locking details
                // instead.
                debug_assert!(lock_res == ChainLockResult::Backoff);
                return Action::Backoff.into();
            }
            Ok(details) => details,
        };

        // Go ahead and perform the assignment.  Start by removing any current
        // owner we have, dropping the locks along that path immediately after we
        // are done.
        if let Some(old_owner_ptr) = self.owner_thread() {
            // SAFETY: The owner of a queue is a live thread which cannot change while this
            // queue's lock is held.
            let old_owner: &Thread = unsafe { old_owner_ptr.as_ref() };
            old_owner.lock().assert_held(clt_token);
            // SAFETY: `old_owner` is this queue's current owner, and the PI chain starting from
            // it was locked (up to `details.stop_point`) by `lock_for_owner_replacement`.
            unsafe {
                OwnedWaitQueue::begin_propagate_owq_thread(
                    self,
                    old_owner,
                    REMOVE_SINGLE_EDGE_OP,
                    clt_token,
                    preempt_disabled_token,
                );
            }
            // Do not unlock the old owner chain if `old_owner` itself is the stop point (it lies
            // on `new_owner`'s locked PI chain and will be unlocked along with `new_owner` below).
            if thread_stop_point(Some(old_owner_ptr)) != details.stop_point {
                // SAFETY: The chain starting from `old_owner` is still locked up to
                // `details.stop_point`, and no proofs or guards for its nodes are live.
                unsafe {
                    OwnedWaitQueue::unlock_pi_chain_common(
                        old_owner,
                        details.stop_point,
                        clt_token,
                    );
                }
            }
        }

        // Now, if we have a new owner to assign, perform the assignment, then
        // drop the locks along the new owner path.
        debug_assert!(same_thread(details.new_owner, new_owner));
        if let Some(new_owner) = new_owner {
            new_owner.lock().assert_held(clt_token);
            // SAFETY: This queue now has no owner, and the PI chain starting from `new_owner`
            // was locked by `lock_for_owner_replacement` (or `new_owner` was already locked by
            // the caller), with no proofs or guards for its nodes live.
            unsafe {
                OwnedWaitQueue::begin_propagate_owq_thread(
                    self,
                    new_owner,
                    ADD_SINGLE_EDGE_OP,
                    clt_token,
                    preempt_disabled_token,
                );
            }
            if !new_owner_is_locked {
                let stop: *const c_void = core::ptr::null();
                // SAFETY: The chain starting from `new_owner` is locked, and no proofs or guards
                // for its nodes are live.
                unsafe { OwnedWaitQueue::unlock_pi_chain_common(new_owner, stop, clt_token) };
            }
        }

        // We are finished.  We will drop our queue lock and re-enable preemption as
        // we unwind.
        TransactionResult::Value(Ok(()))
    }

    /// Note that the locks for the entire PI chain starting from this OWQ, as well
    /// as from the one starting from the new owner, need to be held at this point.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    /// - The locks of the acyclic PI chains starting from this queue and from `new_owner` (neither
    ///   containing `self.owner()` downstream) are held by the active (finalized) transaction.
    /// - Interrupts and preemption are disabled, and no scheduler `queue_lock_` is held on the
    ///   current CPU.
    /// - Other than `self`, no conflicting `ChainLockProof`, `OwnerGuard`, or live borrow of
    ///   `SchedulerState`, `inherited_scheduler_state_storage` `KCell`, or
    ///   `WaitQueueInheritedSchedulerState` exists across the call for `self.owner()` or any node
    ///   in those PI chains.
    pub(super) unsafe fn assign_owner_internal(
        &mut self,
        new_owner: Option<&Thread>,
        clt_token: &ChainLockTransactionToken,
        preempt_disabled_token: &PreemptDisabledToken,
    ) {
        // If there is no change, then we are done already.
        if same_thread(self.owner_thread(), new_owner) {
            return;
        }

        // Start by releasing the old owner (if any) and propagating the PI effects.
        if let Some(owner) = self.owner_thread() {
            // SAFETY: The owner of a queue is a live thread which cannot change while this
            // queue's lock is held.
            let owner: &Thread = unsafe { owner.as_ref() };
            owner.lock().assert_held(clt_token);
            // SAFETY: `owner` is this queue's current owner, and the caller guarantees that the
            // PI chain starting from it is locked by the finalized transaction.
            unsafe {
                OwnedWaitQueue::begin_propagate_owq_thread(
                    self,
                    owner,
                    REMOVE_SINGLE_EDGE_OP,
                    clt_token,
                    preempt_disabled_token,
                );
            }
        }

        // If there is a new owner to assign, do so now and propagate the PI effects.
        if let Some(new_owner) = new_owner {
            new_owner.lock().assert_held(clt_token);
            // SAFETY: `new_owner`'s lock is held (per the caller and asserted above), and the
            // proof is only used for this read.
            debug_assert!(unsafe { assume_locked(new_owner) }.can_own_wait_queues());
            // SAFETY: This queue now has no owner, and the caller guarantees that the PI chain
            // starting from `new_owner` is locked by the finalized transaction.
            unsafe {
                OwnedWaitQueue::begin_propagate_owq_thread(
                    self,
                    new_owner,
                    ADD_SINGLE_EDGE_OP,
                    clt_token,
                    preempt_disabled_token,
                );
            }
        }

        self.validate_sched_state_storage();
    }

    /// Removes this queue's owner (if any), then unlocks the old owner's PI chain up to
    /// `old_owner_stop_point` (see [`unlock_owner_chain`]). Returns the old owner.
    ///
    /// # Safety
    ///
    /// The caller must ensure that the active transaction is finalized, and that the PI chain
    /// starting from this queue's owner (if any) is locked by it up to `old_owner_stop_point`,
    /// with no proofs or guards for its nodes live.
    #[inline(always)]
    pub(super) unsafe fn remove_owner_and_unlock_chain_locked(
        &mut self,
        old_owner_stop_point: *const c_void,
        clt_token: &ChainLockTransactionToken,
        preempt_disabled_token: &PreemptDisabledToken,
    ) -> Option<ThreadPtr> {
        let old_owner = self.owner_thread()?;
        // SAFETY: Forwarded from the caller.
        unsafe {
            self.assign_owner_internal(None, clt_token, preempt_disabled_token);
            unlock_owner_chain(Some(old_owner), old_owner_stop_point, clt_token);
        }
        Some(old_owner)
    }

    /// Completes an owner change whose old owner (if `owner_changed`) has already been removed by
    /// [`Self::remove_owner_and_unlock_chain_locked`]: assigns `new_owner` (if `owner_changed`),
    /// then unlocks the PI chain of the (new) owner up to `new_owner_stop_point`.
    ///
    /// # Safety
    ///
    /// The caller must ensure that the active transaction is finalized, and that the PI chain
    /// starting from `new_owner` (if any) is locked by it up to `new_owner_stop_point`, with no
    /// proofs or guards for its nodes live.
    #[inline(always)]
    unsafe fn finish_owner_change_locked(
        &mut self,
        owner_changed: bool,
        new_owner: Option<ThreadPtr>,
        new_owner_stop_point: *const core::ffi::c_void,
        clt_token: &ChainLockTransactionToken,
        preempt_disabled_token: &PreemptDisabledToken,
    ) {
        if owner_changed {
            debug_assert!(self.owner_thread().is_none());
            if let Some(new_owner) = new_owner {
                // SAFETY: The new owner's chain is locked, so it is live.
                let new_owner: &Thread = unsafe { new_owner.as_ref() };
                new_owner.lock().assert_held(clt_token);
                // SAFETY: The new owner's chain is locked (per the caller).
                unsafe {
                    self.assign_owner_internal(Some(new_owner), clt_token, preempt_disabled_token)
                };
            }
        }

        // Whether or not it changed, the owner (if any) is now the validated new owner.
        debug_assert!(self.owner_thread() == new_owner);
        // SAFETY: Forwarded from the caller.
        unsafe { unlock_owner_chain(self.owner_thread(), new_owner_stop_point, clt_token) };
    }

    /// Clears any current owner of `self` and unlocks its downstream PI chain.
    ///
    /// # Safety
    ///
    /// The caller must ensure that the transaction is finalized, that interrupts and preemption
    /// are disabled with no scheduler `queue_lock_` held on the current CPU, that the acyclic PI
    /// chain starting from `self.owner_thread()` (if `Some`) is locked by the active transaction,
    /// and that no [`ChainLockProof`], [`OwnerGuard`], or scheduler/storage borrow for
    /// `self.owner()` or any node in `self`'s downstream PI chain (other than `self`) is live or
    /// used during or after the call (as required by [`Self::assign_owner_internal`] and
    /// [`OwnedWaitQueue::unlock_pi_chain_common`]).
    #[inline(always)]
    pub(super) unsafe fn clear_and_unlock_owner_locked(
        &mut self,
        clt_token: &ChainLockTransactionToken,
        preempt_disabled_token: &PreemptDisabledToken,
    ) {
        // SAFETY: Forwarded from the caller.
        unsafe {
            self.remove_owner_and_unlock_chain_locked(
                core::ptr::null(),
                clt_token,
                preempt_disabled_token,
            );
        }
    }
}

impl OwnedWaitQueue {
    /// Obtains all of the locks needed for a `block_and_assign_owner` operation, handling the
    /// special case of new+old owner which share a PI graph target.
    ///
    /// On success, returns `Some((details, self_guard, current_thread_guard))`.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    /// - The active transaction has not yet been finalized.
    /// - `current_thread` is the valid, currently executing [`Thread`] in `THREAD_RUNNING` state.
    /// - Neither `self.lock()`, `current_thread.lock()`, nor any lock in `self`'s or `new_owner`'s
    ///   downstream PI chain is currently held.
    /// - If this call returns `Some`, the caller must finalize the transaction and subsequently
    ///   release the acquired locks via [`Self::block_and_assign_owner_locked`] or
    ///   [`Self::cancel_baao_operation_locked`] without intervening mutations to the queue or
    ///   locks.
    #[inline]
    pub unsafe fn lock_for_baao_operation_or_backoff<'a>(
        &'a self,
        current_thread: &'a Thread,
        new_owner: Option<&Thread>,
        clt_token: &'a ChainLockTransactionToken,
    ) -> Option<(BAAOLockingDetails, OwnerGuard<'a, Self>, OwnerGuard<'a, Thread>)> {
        assert_transaction_active(clt_token);
        debug_assert_lock_not_held(self.lock());
        // Start by locking this queue (`try_lock_for_baao_operation_locked` checks `current_thread`
        // and its lock immediately afterwards).
        let mut guard = OwnerGuard::new(self, clt_token);

        // Now try to lock the rest of the things we need to lock, adjusting the
        // proposed owner as needed to prevent any cycles which might otherwise form.
        // If we got details back, then we are done.  We should be holding all of the
        // locks we need to hold (including the current thread's lock).
        // SAFETY: Forwarded from the caller.
        if let Some((details, current_thread_guard)) = unsafe {
            guard.proof().try_lock_for_baao_operation_locked(current_thread, new_owner, clt_token)
        } {
            return Some((details, guard, current_thread_guard));
        }

        // We encountered some form of backoff error.  Drop the queue lock and try again.
        guard.release();
        None
    }

    /// Assigns ownership of this wait queue to `new_owner`, or explicitly releases ownership if
    /// `new_owner` is `None`. No change is made to ownership if it would result in a cycle in the
    /// inheritance graph.
    ///
    /// Note, if the new owner exists, but is dead or dying, it will not be permitted to become the
    /// new owner of the wait queue. Any existing owner will be replaced with no owner in this
    /// situation.
    ///
    /// Returns `Err(Status::BAD_STATE)` if a cycle would have been produced, and `Ok(())`
    /// otherwise.
    pub fn assign_owner(&self, new_owner: Option<&Thread>) -> Result<(), Status> {
        assert_no_transaction_active();
        debug_assert!(self.magic() == OWNED_MAGIC);
        let do_transaction =
            |token: &ChainLockTransactionToken| -> TransactionResult<Result<(), Status>> {
                // SAFETY: `EAGER_RESCHED_DISABLE_AND_IRQ_SAVE_OPTION` disables preemption for the
                // duration of this transaction.
                let preempt_disabled = unsafe { PreemptDisabledToken::new() };
                let mut guard = OwnerGuard::new(self, token);
                // SAFETY: The transaction is not finalized and only this queue's lock is held.
                unsafe {
                    guard.proof().assign_owner_common(new_owner, false, token, &preempt_disabled)
                }
            };
        ChainLockTransaction::until_done(
            EAGER_RESCHED_DISABLE_AND_IRQ_SAVE_OPTION,
            clt_tag!("OwnedWaitQueue::AssignOwner"),
            do_transaction,
        )
    }

    /// Assigns ownership of this wait queue to an already-locked `new_owner`.
    ///
    /// Returns `Err(Status::SHOULD_WAIT)` if a back-off is required, and `Ok(())` otherwise. If
    /// `new_owner` is not allowed to own wait queues ([`ChainLockProof::can_own_wait_queues`] is
    /// `false`), any existing owner is replaced with no owner. Callers must not create a cycle:
    /// one is only detected by a `debug_assert!`, and returns `Err(Status::BAD_STATE)` (without
    /// changing the owner) in release builds.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    /// - The active transaction has not yet been finalized, `self.lock()` is not held by it,
    ///   interrupts and preemption are disabled, no scheduler `queue_lock_` is held on the current
    ///   CPU, and no conflicting proof, guard, or scheduler/storage borrow exists across the call
    ///   for `self`, its owner's PI chain, or `new_owner.owner()`'s PI chain (other than
    ///   `new_owner`).
    /// - `new_owner.owner()` has been started (`state != Initial`, so that
    ///   [`ChainLockProof::can_own_wait_queues`] is valid).
    /// - `new_owner.owner()`'s downstream PI chain is either empty (not blocked in any wait queue)
    ///   or already locked by the active
    ///   [`ChainLockTransaction`](crate::kconcurrent::ChainLockTransaction) without forming a
    ///   cycle with `self`.
    pub(crate) unsafe fn assign_owner_locked(
        &self,
        new_owner: &mut ChainLockProof<'_, Thread>,
        clt_token: &ChainLockTransactionToken,
        preempt_disabled_token: &PreemptDisabledToken,
    ) -> Result<(), Status> {
        assert_transaction_active(clt_token);
        debug_assert_lock_not_held(self.lock());
        preempt_disabled_token.assert_held();
        let Some(mut guard) = OwnerGuard::acquire_or_backoff(self, clt_token) else {
            return Err(Status::SHOULD_WAIT);
        };
        // SAFETY: Forwarded from the caller; `new_owner` is not used during the call.
        let result = unsafe {
            guard.proof().assign_owner_common(
                Some(new_owner.owner()),
                /*new_owner_is_locked=*/ true,
                clt_token,
                preempt_disabled_token,
            )
        };
        if result.is_action() {
            // If there is an action to perform, we expect to be Backoff.
            debug_assert!(result.action() == Action::Backoff);
            return Err(Status::SHOULD_WAIT);
        }
        // If there is a value, we expect `Ok(())`. Anything else suggests a cycle was detected.
        let result = result.take_value();
        debug_assert!(result == Ok(()));
        result
    }

    /// Resets the queue owner if there are no waiters currently queued.
    ///
    /// # Panics
    ///
    /// Panics if a [`ChainLockTransaction`](crate::kconcurrent::ChainLockTransaction) is already
    /// active on the current CPU.
    pub fn reset_owner_if_no_waiters(&self) {
        assert_no_transaction_active();
        debug_assert!(self.magic() == OWNED_MAGIC);
        let do_transaction = |token: &ChainLockTransactionToken| -> TransactionResult<()> {
            let mut guard = OwnerGuard::new(self, token);

            // If we have no owner, or we have waiters, we are finished.
            let owner = {
                let proof = guard.proof();
                proof.owner_thread().filter(|_| proof.is_empty())
            };
            let Some(owner) = owner else {
                guard.release();
                return DONE.into();
            };

            // We have an owner, but no waiters behind us.  We need to lock our owner in
            // order to clear out its bookkeeping, but there is nothing to propagate
            // down the PI chain since we are not inheriting anything.
            // SAFETY: The owner of a queue is a live thread which cannot change while the queue's
            // lock is held.
            let owner: &Thread = unsafe { owner.as_ref() };
            let Some(mut owner_guard) = OwnerGuard::acquire_or_backoff(owner, token) else {
                guard.release();
                return Action::Backoff.into();
            };

            ChainLockTransaction::finalize(token);

            // SAFETY: `owner` is this queue's current owner (read above under this queue's lock,
            // which has been held since).
            unsafe { guard.proof().reset_owner(&mut owner_guard.proof()) };
            owner_guard.release();
            guard.release();

            DONE.into()
        };
        ChainLockTransaction::until_done(
            EAGER_RESCHED_DISABLE_AND_IRQ_SAVE_OPTION,
            clt_tag!("OwnedWaitQueue::ResetOwnerIfNoWaiters"),
            do_transaction,
        );
    }

    /// Blocks the current thread on this wait queue, and re-assigns ownership to the specified
    /// thread (or removes ownership if `new_owner` is `None`). If assigning `new_owner` would
    /// produce a cycle, the proposed owner is rejected (and any existing owner is removed), but
    /// the current thread still blocks.
    ///
    /// Note, if the new owner exists, but is dead or dying, it will not be permitted to become the
    /// new owner of the wait queue. Any existing owner will be replaced with no owner in this
    /// situation.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    /// - No [`ChainLockTransaction`] is active on the current CPU.
    /// - The current thread is in a valid state to block (`THREAD_RUNNING` and not holding any
    ///   spinlocks).
    /// - `self` (and `new_owner`, if `Some`) remains alive and valid at its pinned address for the
    ///   entire duration that the current thread remains blocked in `self`, and remains allocated
    ///   until this call returns (even if it is no longer valid as a wait queue once the current
    ///   thread has been unblocked), since reference arguments must be dereferenceable for the
    ///   whole call.
    pub unsafe fn block_and_assign_owner(
        &self,
        deadline: &Deadline,
        new_owner: Option<&Thread>,
        resource_ownership: ResourceOwnership,
        interruptible: Interruptible,
        preempt_disabled_token: &PreemptDisabledToken,
    ) -> Result<(), Status> {
        debug_assert_no_transaction_active();
        preempt_disabled_token.assert_held();
        // SAFETY: Multi-threading is initialized when blocking a thread.
        let current_thread: &Thread = unsafe { ThreadPtr::current().as_ref() };
        let do_transaction =
            |token: &ChainLockTransactionToken| -> TransactionResult<Result<(), Status>> {
                preempt_disabled_token.assert_held();
                // SAFETY: The transaction holds no locks, and `current_thread` is the current
                // thread. On success, the locks are released by `block_and_assign_owner_locked`
                // and `current_thread_guard.release()`.
                if let Some((details, guard, mut current_thread_guard)) = unsafe {
                    self.lock_for_baao_operation_or_backoff(current_thread, new_owner, token)
                } {
                    ChainLockTransaction::finalize(token);
                    // SAFETY: The transaction is finalized with the BAAO locks held, and the
                    // caller upholds the blocking preconditions.
                    let result = unsafe {
                        Self::block_and_assign_owner_locked(
                            guard,
                            &mut current_thread_guard.proof(),
                            deadline,
                            &details,
                            resource_ownership,
                            interruptible,
                            ForceInheritance::No,
                            token,
                            preempt_disabled_token,
                        )
                    };
                    // After the block operation, our thread is going to be locked.  Make sure to
                    // drop the lock before exiting.
                    current_thread_guard.release();
                    return TransactionResult::Value(result);
                }
                Action::Backoff.into()
            };
        ChainLockTransaction::until_done(
            IRQ_SAVE_OPTION,
            clt_tag!("OwnedWaitQueue::BlockAndAssignOwner"),
            do_transaction,
        )
    }

    /// Blocks `current_thread` on this wait queue and assigns ownership according to `details`
    /// after locks have already been acquired via [`Self::lock_for_baao_operation_or_backoff`] or
    /// [`ChainLockProof::try_lock_for_baao_operation_locked`].
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    /// - `current_thread.owner()` is the valid, currently executing [`Thread`] in a valid state to
    ///   block (not holding any spinlocks, including any scheduler `queue_lock_`), with interrupts
    ///   and preemption disabled and no conflicting proof, guard, or scheduler/storage borrow live
    ///   across the call for `guard.owner()`, `current_thread.owner()`, or the locked PI chains
    ///   (other than `guard` and `current_thread`).
    /// - `guard.owner()` remains alive and valid at its pinned address for the entire duration
    ///   that `current_thread.owner()` remains blocked in `guard.owner()`, and remains allocated
    ///   until this call returns (even if it is no longer valid as a wait queue once
    ///   `current_thread.owner()` has been unblocked), since the reference held by `guard` must be
    ///   dereferenceable for the whole call.
    /// - `details` was populated by a preceding successful BAAO lock acquisition on
    ///   `guard.owner()` for `current_thread.owner()` in the current transaction with no
    ///   intervening mutations, and the active transaction is finalized with
    ///   `guard.owner().lock()`, `current_thread.owner().lock()`, and the PI-chain locks acquired
    ///   by that operation as the only held chain locks (`guard.owner().lock()` and the PI-chain
    ///   locks are released by this call, consuming `guard`, and must not be unlocked again by the
    ///   caller).
    #[allow(clippy::too_many_arguments)]
    #[inline(always)]
    pub unsafe fn block_and_assign_owner_locked(
        guard: OwnerGuard<'_, Self>,
        current_thread: &mut ChainLockProof<'_, Thread>,
        deadline: &Deadline,
        details: &BAAOLockingDetails,
        resource_ownership: ResourceOwnership,
        interruptible: Interruptible,
        force_inheritance: ForceInheritance,
        clt_token: &ChainLockTransactionToken,
        preempt_disabled_token: &PreemptDisabledToken,
    ) -> Result<(), Status> {
        // SAFETY: A single-queue BAAO is identical to a fused swap with no woken thread.
        unsafe {
            Self::block_and_assign_owner_common_locked(
                guard,
                current_thread,
                deadline,
                details,
                None,
                resource_ownership,
                interruptible,
                force_inheritance,
                clt_token,
                preempt_disabled_token,
            )
        }
    }

    /// Obtains all of the locks needed for a fused wake-one + block-and-assign-owner
    /// (`futex_swap`) operation, which wakes at most one waiter `W` of `wake_owq`, then blocks
    /// `current_thread` in `self` while assigning `new_owner` as `self`'s owner.
    ///
    /// This is a [`Self::lock_for_requeue_operation_or_backoff`] of `wake_owq` into `self`, which
    /// wakes at most one thread, requeues none, and locks `current_thread` as the blocking
    /// thread. As with a requeue, `new_owner` is rejected (replaced with no owner) if it cannot
    /// own wait queues, or if its PI chain runs into `self` or `current_thread`, since that would
    /// form a cycle once `current_thread` blocks in `self`. Its chain may run into `wake_owq` or
    /// `W`, which is about to be woken. In particular, `W` may be `new_owner` itself, in which
    /// case the PI edge lands on a runnable `W`.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    /// - The active transaction has not yet been finalized, and no locks are held.
    /// - `current_thread` is the valid, currently executing [`Thread`] in `THREAD_RUNNING` state.
    /// - `self` and `wake_owq` are distinct [`OwnedWaitQueue`] instances.
    /// - If this call returns `Some`, the caller finalizes the transaction, then calls
    ///   [`Self::dequeue_swap_wake_waiter_locked`] followed by
    ///   [`Self::block_and_assign_owner_for_swap_locked`] (and then releases the returned
    ///   `current_thread` guard) without intervening mutations to the queues or locks.
    pub unsafe fn lock_for_swap_operation_or_backoff<'a, H: IWakeRequeueHook + ?Sized>(
        &'a self,
        wake_owq: &'a OwnedWaitQueue,
        current_thread: &'a Thread,
        new_owner: Option<&Thread>,
        wake_hooks: &mut H,
        clt_token: &'a ChainLockTransactionToken,
    ) -> Option<SwapGuards<'a>> {
        debug_assert!(!core::ptr::eq(self, wake_owq));
        // SAFETY: No proof or guard for either queue is live.
        if !acquire_both_or_backoff(
            unsafe { raw_lock(wake_owq) },
            unsafe { raw_lock(self) },
            clt_token,
        ) {
            return None;
        }
        // SAFETY: Both queue locks were just acquired, and no other proof or guard is live.
        let (mut wake_guard, mut wait_guard) = unsafe {
            (
                OwnerGuard::adopt_unchecked(wake_owq, clt_token),
                OwnerGuard::adopt_unchecked(self, clt_token),
            )
        };
        let current_thread_guard = OwnerGuard::acquire_or_backoff(current_thread, clt_token)?;

        let woken = if let Some(w) = wake_guard.proof().peek_front() {
            // SAFETY: `w` is blocked in `wake_owq` whose lock is held.
            let w: &Thread = unsafe { w.as_ref() };
            assert_in_wait_queue(
                &unsafe { assume_synchronized_read_only(w) },
                &wake_guard.proof().as_base(),
            );
            // SAFETY: `w` is blocked in `wake_owq` whose lock is held by `wake_guard` in the active transaction.
            if unsafe { wake_hooks.allow(w) } {
                Some(OwnerGuard::acquire_or_backoff(w, clt_token)?)
            } else {
                None
            }
        } else {
            None
        };

        let lock_chain = |owner: Option<ThreadPtr>| -> Result<*const c_void, ()> {
            let Some(owner) = owner else { return Ok(core::ptr::null()) };
            // SAFETY: `owner` is a live thread (either `new_owner` or the owner of a locked queue)
            // and the transaction is not finalized.
            match unsafe {
                Self::lock_pi_chain_common::<StopAtCycle, Thread>(owner.as_ref(), clt_token)
            } {
                Err(ChainLockResult::Backoff) => Err(()),
                Err(lock_res) => {
                    debug_assert!(lock_res == ChainLockResult::Ok);
                    Ok(core::ptr::null())
                }
                Ok(stop) => Ok(stop),
            }
        };

        let mut validated_new_owner = new_owner.map(ThreadPtr::from);
        let mut new_owner_stop_point = lock_chain(validated_new_owner).ok()?;
        if let Some(new_owner) = new_owner {
            let woken_ptr = woken.as_ref().map(OwnerGuard::owner);
            let stop_ok = new_owner_stop_point.is_null()
                || core::ptr::addr_eq(new_owner_stop_point, wake_owq)
                || woken_ptr.is_some_and(|w| core::ptr::addr_eq(new_owner_stop_point, w));
            // SAFETY: When `stop_ok` is true, `new_owner`'s lock is held (`new_owner` is a thread,
            // so `new_owner != wake_owq`, and if `new_owner_stop_point == woken`, `woken`'s lock is
            // held).
            if !stop_ok || !unsafe { assume_locked(new_owner) }.can_own_wait_queues() {
                // SAFETY: The chain starting from `new_owner` was locked up to
                // `new_owner_stop_point`.
                unsafe {
                    unlock_owner_chain(validated_new_owner, new_owner_stop_point, clt_token);
                }
                validated_new_owner = None;
                new_owner_stop_point = core::ptr::null();
            }
        }

        let old_wait_owner =
            wait_guard.proof().owner_thread().filter(|&o| Some(o) != validated_new_owner);
        let Ok(old_owner_stop_point) = lock_chain(old_wait_owner) else {
            // SAFETY: `validated_new_owner`'s chain was locked above.
            unsafe { unlock_owner_chain(validated_new_owner, new_owner_stop_point, clt_token) };
            return None;
        };

        let Ok(old_wake_queue_owner_stop_point) = lock_chain(wake_guard.proof().owner_thread())
        else {
            // SAFETY: The owner chains unlocked here were locked above.
            unsafe {
                unlock_owner_chain(old_wait_owner, old_owner_stop_point, clt_token);
                unlock_owner_chain(validated_new_owner, new_owner_stop_point, clt_token);
            }
            return None;
        };

        let details = SwapLockingDetails {
            woken,
            baao: BAAOLockingDetails {
                new_owner: validated_new_owner,
                stop_point: old_owner_stop_point,
            },
            new_owner_stop_point,
            old_wake_queue_owner_stop_point,
            wake_guard: None,
        };
        Some((details, wake_guard, wait_guard, current_thread_guard))
    }

    /// Removes the owner of `wake_guard`'s queue and dequeues its waiter selected by
    /// [`Self::lock_for_swap_operation_or_backoff`] (if any), the same as a wake operation would,
    /// except that the waiter stays blocked (and locked, in `details`) for
    /// [`Self::block_and_assign_owner_for_swap_locked`] to unblock. Releases `wake_guard`, unless
    /// an owner chain of the wait queue runs through it. Returns the number of threads dequeued (0
    /// or 1).
    ///
    /// # Safety
    ///
    /// The caller must ensure that `wake_guard` and `details` were produced by a preceding
    /// successful [`Self::lock_for_swap_operation_or_backoff`] in the active transaction, which
    /// has since been finalized, with no intervening mutations.
    pub unsafe fn dequeue_swap_wake_waiter_locked<'a, H: IWakeRequeueHook + ?Sized>(
        mut wake_guard: OwnerGuard<'a, Self>,
        details: &mut SwapLockingDetails<'a>,
        wake_hooks: &mut H,
        clt_token: &ChainLockTransactionToken,
        preempt_disabled_token: &PreemptDisabledToken,
    ) -> u32 {
        assert_transaction_active(clt_token);
        preempt_disabled_token.assert_held();
        {
            let mut wake_owq = wake_guard.proof();
            debug_assert!(wake_owq.owner().magic() == OWNED_MAGIC);
            // SAFETY: The old owner's chain is locked up to its stop point (per the caller), and
            // the transaction is finalized.
            unsafe {
                wake_owq.remove_owner_and_unlock_chain_locked(
                    details.old_wake_queue_owner_stop_point,
                    clt_token,
                    preempt_disabled_token,
                );
            }
            if let Some(woken) = details.woken.as_mut() {
                // SAFETY: `woken` is blocked in this queue, which no longer has an owner (and so
                // no downstream PI chain), and the transaction is finalized.
                unsafe {
                    wake_owq.dequeue_waiter_locked(
                        &mut woken.proof(),
                        wake_hooks,
                        ForceInheritance::No,
                        clt_token,
                        preempt_disabled_token,
                    );
                }
            }
            wake_owq.validate_sched_state_storage();
        }

        // An owner chain of the wait queue which stops at this queue still needs this queue's
        // lock until the PI effects of the owner change have been propagated through it.
        let wake_owq_ptr: *const c_void = core::ptr::from_ref(wake_guard.owner()).cast();
        let old_owner_stop_point = details.baao.stop_point;
        let new_owner_stop_point = details.new_owner_stop_point;
        if old_owner_stop_point == wake_owq_ptr || new_owner_stop_point == wake_owq_ptr {
            details.wake_guard = Some(wake_guard);
        } else {
            wake_guard.release();
        }
        u32::from(details.woken.is_some())
    }

    /// Blocks `current_thread` in `wait_guard`'s queue while assigning the new owner validated by
    /// [`Self::lock_for_swap_operation_or_backoff`]. The waiter dequeued by
    /// [`Self::dequeue_swap_wake_waiter_locked`] (if any) is woken before `current_thread` blocks.
    ///
    /// The steps are those of [`Self::block_and_assign_owner_locked`] (see the comments there),
    /// applied to the owner change and the locks recorded in `details`.
    ///
    /// # Safety
    ///
    /// As [`Self::block_and_assign_owner_locked`], except that `wait_guard` and `details` must
    /// come from a preceding [`Self::lock_for_swap_operation_or_backoff`] and
    /// [`Self::dequeue_swap_wake_waiter_locked`] in the active (finalized) transaction, with no
    /// intervening mutations.
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn block_and_assign_owner_for_swap_locked(
        wait_guard: OwnerGuard<'_, Self>,
        current_thread: &mut ChainLockProof<'_, Thread>,
        deadline: &Deadline,
        details: &mut SwapLockingDetails<'_>,
        resource_ownership: ResourceOwnership,
        interruptible: Interruptible,
        force_inheritance: ForceInheritance,
        clt_token: &ChainLockTransactionToken,
        preempt_disabled_token: &PreemptDisabledToken,
    ) -> Result<(), Status> {
        let baao = details.baao;
        unsafe {
            Self::block_and_assign_owner_common_locked(
                wait_guard,
                current_thread,
                deadline,
                &baao,
                Some(details),
                resource_ownership,
                interruptible,
                force_inheritance,
                clt_token,
                preempt_disabled_token,
            )
        }
    }

    /// Shared implementation of [`Self::block_and_assign_owner_locked`] (`swap: None`)
    /// and [`Self::block_and_assign_owner_for_swap_locked`].
    #[allow(clippy::too_many_arguments)]
    #[inline(always)]
    unsafe fn block_and_assign_owner_common_locked(
        wait_guard: OwnerGuard<'_, Self>,
        current_thread: &mut ChainLockProof<'_, Thread>,
        deadline: &Deadline,
        details: &BAAOLockingDetails,
        mut swap: Option<&mut SwapLockingDetails<'_>>,
        resource_ownership: ResourceOwnership,
        interruptible: Interruptible,
        force_inheritance: ForceInheritance,
        clt_token: &ChainLockTransactionToken,
        preempt_disabled_token: &PreemptDisabledToken,
    ) -> Result<(), Status> {
        // `chain_guard` (if any) guards the wake queue, at which one of the owner chains for
        // `details` / `swap` stops, so it stays locked until those chains have been dealt with.
        // `successor` (if any) is the locked waiter dequeued from it.
        let chain_guard = swap.as_mut().and_then(|s| s.wake_guard.take());
        let successor = swap.as_mut().and_then(|s| s.woken.take());

        assert_transaction_active(clt_token);
        preempt_disabled_token.assert_held();
        debug_assert!(core::ptr::eq(
            current_thread.owner().as_raw(),
            // SAFETY: Multi-threading is initialized when blocking a thread.
            unsafe { ThreadPtr::current() }.as_raw()
        ));
        debug_assert!(wait_guard.owner().magic() == OWNED_MAGIC);
        debug_assert!(current_thread.state() == ThreadStateKind::Running);
        let active_clt =
            (!cfg!(lk_debuglevel = "0")).then(|| ChainLockTransaction::active_ref(clt_token));
        let current_thread_ptr = Some(ThreadPtr::from(current_thread.owner()));

        let this: *const WaitQueueBase = {
            let mut guard = wait_guard;

            // TODO(johngro):
            //
            // Locking for this is more tricky than it seems.  If we have an original
            // owner (A), and a new owner (B), and both of them are blocked, and both of
            // them share the same PI target, simply attempting to lock both PI chains
            // would result in deadlock detection.
            //
            // What really needs to happen here is that, as we lock for a BAAO operation
            // which involves changing owners, we need to lock the current owner chain
            // first (before the new owner chain) and remove the current existing owner.
            // Once that is finished, we can attempt to lock the new-owner chain (again,
            // if any).  If this fails, we need to be prepared to back-off and try again,
            // including the possibility that we might need to drop the queue lock, and
            // displace yet another new owner in the process.
            //
            // We should not need to check for any cycles at this point, locking should
            // have taken care of that for us. If the there is a change of owner
            // happening, start by releasing the current owner.  After this, the PI chain
            // starting from our previous owner (if any) should be released.
            let owner_changed = guard.proof().owner_thread() != details.new_owner;
            if owner_changed {
                // Remove our old owner, then release the locks which had been held on the
                // old owner path, stopping early if we need to do to (see
                // `lock_for_baao_operation_or_backoff` for details).  Note, if the old owner
                // being removed is the same as the thread which is currently blocking, there is
                // nothing to unlock.  We need to continue to hold the current thread's lock until
                // it blocks, and there cannot be anything downstream of the current thread
                // since it is currently running.
                // SAFETY: Forwarded from the caller; `current_thread` is not used during the
                // call.
                let old_owner = unsafe {
                    guard.proof().remove_owner_and_unlock_chain_locked(
                        details.stop_point,
                        clt_token,
                        preempt_disabled_token,
                    )
                };
                debug_assert!(
                    old_owner != current_thread_ptr
                        || details.stop_point == thread_stop_point(current_thread_ptr)
                );
            }

            // Perform the first half of the `block_etc` operation.  This will attempt to add
            // an edge between the thread which is blocking, and the OWQ it is blocking in
            // (this).  We know that this cannot produce a cycle in the graph because we
            // know that either this OWQ does not currently have an owner (if the owner
            // changed), or its existing owner's chain was validated to be cycle-free.
            //
            // If the block preamble fails, then the state of the actual wait queue is
            // unchanged and we can just get out now.
            // SAFETY: The caller upholds the blocking preconditions, `guard.owner()` is an
            // `OwnedWaitQueue` and `wq_ptr` (derived from `&OwnedWaitQueue`) carries provenance
            // over it, and the storage is updated below on success.
            let res = unsafe {
                let wq_ptr = NonNull::from(guard.owner()).cast::<WaitQueueBase>();
                guard.proof().as_base().block_etc_preamble_with_ptr(
                    wq_ptr,
                    current_thread,
                    deadline,
                    0,
                    resource_ownership,
                    interruptible,
                )
            };
            if let Err(res) = res {
                // There are only three reasons why the pre-wait operation should ever fail.
                //
                // 1) ZX_ERR_TIMED_OUT            : The timeout has already expired.
                // 2) ZX_ERR_INTERNAL_INTR_KILLED : The thread has been signaled for death.
                // 3) ZX_ERR_INTERNAL_INTR_RETRY  : The thread has been signaled for suspend.
                //
                // No matter what, we are not actually going to block in the wait queue.
                // Even so, however, we still need to assign the owner to what was
                // requested by the thread.  Just because we didn't manage to block does
                // not mean that ownership assignment gets skipped.
                debug_assert!(
                    (res == Status::TIMED_OUT)
                        || (res.into_raw() == ZX_ERR_INTERNAL_INTR_KILLED)
                        // `ZX_ERR_INTERNAL_INTR_RETRY` is `ZX_ERR_INTERRUPTED_RETRY` here.
                        || (res == Status::INTERRUPTED_RETRY)
                );

                // If the owner was changing, the existing owner should already be `None`
                // at this point.  If we have a new owner to assign, do so now, and unlock
                // the rest of the PI chain.
                //
                // Otherwise, if the owner has not changed, and we still have an old owner,
                // don't forget to unlock the old owner chain before propagating our error
                // out.
                // SAFETY: Forwarded from the caller.
                unsafe {
                    guard.proof().finish_owner_change_locked(
                        owner_changed,
                        details.new_owner,
                        swap.as_ref().map_or(core::ptr::null(), |s| s.new_owner_stop_point),
                        clt_token,
                        preempt_disabled_token,
                    );
                }

                // Now drop our locks, wake our successor (if any), and get out.  We should
                // be holding only the current thread's lock as we exit.
                drop(chain_guard);
                guard.release();
                if let Some(successor) = successor {
                    let thread_ptr = ThreadPtr::from(successor.into_unguarded());
                    // SAFETY: `successor` was dequeued from its wait queue, and the transaction
                    // is finalized.
                    unsafe { scheduler::unblock(thread_ptr, clt_token) };
                }
                if let Some(active_clt) = active_clt {
                    active_clt.assert_num_locks_held(1);
                }
                return Err(res);
            }

            // We succeeded in placing our thread into our wait collection.  Make sure we
            // update the scheduler state storage location if needed, then propagate the
            // effects down the chain.
            // SAFETY: `current_thread` was just added to this queue's collection.
            unsafe { guard.proof().update_sched_state_storage_thread_added(current_thread) };
            // SAFETY: `current_thread` was just added to this queue, and the caller guarantees
            // that the PI chain downstream of this queue is locked by the finalized transaction.
            unsafe {
                Self::begin_propagate_thread_owq(
                    current_thread,
                    &mut guard.proof(),
                    ADD_SINGLE_EDGE_OP,
                    force_inheritance,
                    None,
                    clt_token,
                    preempt_disabled_token,
                );
            }

            // If we have an new_owner, we need to do one of two things.
            //
            // 1) If the owner has not changed, then the PI consequences were propagated
            //    when we added the edge from the blocking thread to this OWQ.  We just need
            //    to unlock the PI chain starting from the already existing owner and we
            //    should be finished.
            // 2) If the owner changed, then we should have unassigned the original owner
            //    at the start of this routine.  We need to assign the new owner now, and
            //    then unlock the chain starting from the new owner.
            //
            // SAFETY: Forwarded from the caller.
            unsafe {
                guard.proof().finish_owner_change_locked(
                    owner_changed,
                    details.new_owner,
                    swap.as_ref().map_or(core::ptr::null(), |s| s.new_owner_stop_point),
                    clt_token,
                    preempt_disabled_token,
                );
            }

            // OK, we are almost done at this point in time.  We have dealt with all of the
            // ownership and PI related bookkeeping, and we have added the blocking thread
            // to this owned wait queue.  We can now drop the OWQ locks, wake our swap
            // successor (if any), and finish the BAAO operation by calling
            // block_etc_postamble.  When we return from the block operation, we should have
            // re-acquired the current thread's lock (however, it may be with a different
            // lock token).
            drop(chain_guard);
            let this: *const WaitQueueBase = core::ptr::from_ref(guard.owner()).cast();
            guard.release();
            if let Some(successor) = successor {
                let thread_ptr = ThreadPtr::from(successor.into_unguarded());
                // SAFETY: `successor` was dequeued from its wait queue, and the transaction
                // is finalized.
                unsafe { scheduler::unblock(thread_ptr, clt_token) };
            }
            if let Some(active_clt) = active_clt {
                active_clt.assert_num_locks_held(1);
            }
            this
        };

        // Finally, go ahead and run the second half of the `block_etc` operation.
        // This will actually block our thread and handle setting any timeout timers
        // in the process.
        let t = current_thread.reborrow();

        // DANGER!! DANGER!! DANGER!! DANGER!! DANGER!! DANGER!! DANGER!! DANGER!!
        //
        // It is very important that no attempts to access `this` are made after
        // either of the calls to `block_etc_postamble` (below). When someone eventually
        // comes along and unblocks us from the queue, they have already taken care of
        // removing us from the this wait queue.  It it totally possible that the wait
        // queue we were blocking in has been destroyed by the time we make it out of
        // `block_etc_postamble`, making `this` no longer a valid pointer.
        //
        // DANGER!! DANGER!! DANGER!! DANGER!! DANGER!! DANGER!! DANGER!! DANGER!!
        //
        // SAFETY: `block_etc_preamble` succeeded, the queue locks have been released,
        // `current_thread.owner().lock()` is the only held chain lock in the finalized
        // transaction, `this` was captured before releasing the queue lock, and the caller
        // upholds the blocking preconditions.
        let res = unsafe { WaitQueueBase::block_etc_postamble(this, t, deadline, clt_token) };
        if let Some(active_clt) = active_clt {
            debug_assert!(ChainLockTransaction::active() == Some(NonNull::from(active_clt)));
            active_clt.assert_num_locks_held(1);
        }
        res
    }

    /// Cancels a block-and-assign-owner operation that we have already locked for.
    /// Basically, just drops all of the locks and gets out.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    /// - `current_thread_guard.owner()` is the valid, currently executing [`Thread`].
    /// - `details` was populated by a preceding successful BAAO lock acquisition on
    ///   `guard.owner()` for `current_thread_guard.owner()` in the current transaction with no
    ///   intervening mutations, the active transaction has been finalized via
    ///   [`ChainLockTransaction::finalize`](crate::kconcurrent::ChainLockTransaction::finalize),
    ///   and all PI-chain locks acquired by that operation are still held (`guard.owner().lock()`,
    ///   `current_thread_guard.owner().lock()`, and the PI-chain locks are released by this call,
    ///   consuming `guard` and `current_thread_guard`).
    pub unsafe fn cancel_baao_operation_locked(
        mut guard: OwnerGuard<'_, Self>,
        current_thread_guard: OwnerGuard<'_, Thread>,
        details: &BAAOLockingDetails,
        clt_token: &ChainLockTransactionToken,
    ) {
        assert_transaction_active(clt_token);

        // If there is a current owner, handle unlocking the current owner chain.
        // There are a few special cases to consider here.
        //
        // 1) We don't need to unlock starting from here if the owner wasn't going to
        //    change.  If the existing owner == the proposed new owner, we are going
        //    to unconditionally unlock the new owner chain anyway.
        // 2) If the old owner is the current thread (trying to block), or lies on
        //    the proposed new owner's locked PI chain, `details.stop_point` equals
        //    the old owner (`lock_for_owner_replacement` sets `stop_point` to the
        //    blocking thread when `old_owner == blocking_thread`, and to the first
        //    already-locked node otherwise). In either case there is nothing unique
        //    to unlock here: the current thread's lock and the new owner's chain are
        //    dropped below.
        // 3) Otherwise, when unlocking starting from the existing owner's chain, we
        //    need to stop at `details.stop_point` in case the old owner and proposed
        //    new owner chains intersect downstream, so we don't double-release any
        //    locks held on the shared suffix.
        //
        let owner = guard.proof().owner_thread();
        let owner_changed = owner != details.new_owner;
        if let Some(owner) = owner.filter(|owner| {
            owner_changed && (thread_stop_point(Some(*owner)) != details.stop_point)
        }) {
            // SAFETY: The owner's chain is locked, so it is live.
            let owner: &Thread = unsafe { owner.as_ref() };
            owner.lock().assert_acquired(clt_token);
            // SAFETY: The owner's chain is locked up to `details.stop_point` (per the caller).
            unsafe { Self::unlock_pi_chain_common(owner, details.stop_point, clt_token) };
        }

        // If we had a newly proposed owner, unlock its path.  This will also handle
        // unlocking the current owner path in the case that the current owner was not
        // changing.
        if let Some(new_owner) = details.new_owner {
            // SAFETY: The new owner's chain is locked, so it is live.
            let new_owner: &Thread = unsafe { new_owner.as_ref() };
            new_owner.lock().assert_acquired(clt_token);
            // SAFETY: The new owner's chain is locked (per the caller).
            unsafe { Self::unlock_pi_chain_common(new_owner, core::ptr::null(), clt_token) };
        }

        // We should be holding exactly 2 locks at this point in time.  The queue's
        // lock and the current thread's lock.  Drop these and we should be done.
        ChainLockTransaction::active_ref(clt_token).assert_num_locks_held(2);
        guard.release();
        current_thread_guard.release();
    }
}
