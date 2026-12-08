// Copyright 2017 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! A basic counting semaphore.

use core::convert::Infallible;
use core::sync::atomic::{AtomicI64, Ordering};
use pin_init::{PinInit, pin_data};
use zx_status::Status;

use crate::arch_rs::ops::num_spinlocks_held;
use crate::kconcurrent::{
    Action, ChainLockTransaction, ChainLockTransactionToken, DONE,
    EAGER_RESCHED_DISABLE_AND_IRQ_SAVE_OPTION, IRQ_SAVE_OPTION, OwnerGuard, TransactionResult,
    clt_tag, single_chain_lock_guard_owned,
};
use crate::kernel::deadline::Deadline;
use crate::kernel::owned_wait_queue::OwnedWaitQueue;
use crate::kernel::scheduler;
use crate::kernel::thread::{PreemptDisabledToken, Thread, ThreadPtr, preempt_is_enabled};
use crate::kernel::wait_queue::{Interruptible, ResourceOwnership, WaitQueue, WaitQueueBase};

/// A basic counting semaphore used to control access to a shared resource.
///
/// Think of `Semaphore` as a gatekeeper that allows a certain number of threads to pass through
/// a gate so they can access some resource.
///
/// Threads queue up at the gate by calling [`Semaphore::wait`] and then block until the
/// gatekeeper lets them through or they give up and leave the queue because of timeout or thread
/// signal. In the case of timeout or thread signal, the waiter may not proceed to the resource.
///
/// Calling [`Semaphore::post`] tells the gatekeeper that they may immediately admit one through
/// the gate (if there's a waiter in the queue) or admit one in the future once a waiter has
/// queued up.
///
/// Every byte of a `Semaphore` is interior-mutable (an atomic, or the `UnsafeCell`-backed state of
/// the `!Freeze` [`WaitQueue`]; there is no padding), so `&Semaphore` references remain sound while
/// other CPUs operate on it. Do not add a `Freeze` field.
#[pin_data]
pub struct Semaphore {
    /// This struct has two fields that must be kept in sync, a count and a `WaitQueue`. There are
    /// some rules for keeping them in sync. See the implementation comments of `post_worker` and
    /// `wait_worker` for details.
    ///
    /// When `count` is greater than zero, a call to `wait` will decrement the count and "fall
    /// through" without blocking.
    ///
    /// When `count` is zero or negative, a call to `wait` will decrement `count` and block. Note,
    /// a negative value does not necessarily imply there are currently waiters in the `waitq`.
    /// It's possible to have a negative count and no waiters because a `wait` can timeout or be
    /// interrupted (e.g. by thread kill or thread suspend). The next call to `post` after an
    /// interrupted `wait` will update the `count`.
    ///
    /// Many methods on `waitq` require the caller to be holding the `WaitQueue`'s lock. In order
    /// to reduce lock contention and improve scalability, the `post` and `wait` operations are
    /// designed to only acquire the lock when necessary. In particular:
    ///
    /// 1. `post` does not need to access `waitq` if it knows that no threads are blocked (i.e.
    ///    when `count` is non-negative).
    ///
    /// 2. `wait` does not need to access the `waitq` if the caller does not need to block (i.e.
    ///    when `count` is greater than zero).
    ///
    /// It's critical that the lock protecting `waitq` be held when transitioning `count` from
    /// negative to non-negative or from non-negative to negative.
    count: AtomicI64,
    #[pin]
    waitq: WaitQueue,
}

impl Semaphore {
    /// Creates an in-place pinned initializer for a `Semaphore` with `initial_count`.
    pub fn new(initial_count: i64) -> impl PinInit<Self, Infallible> {
        pin_init::pin_init!(Self {
            count: AtomicI64::new(initial_count),
            waitq <- WaitQueue::init(),
        })
    }

    /// Unblocks a single thread if any are waiting. If none are waiting, this operation logically
    /// increments the count such that a future call to [`Semaphore::wait`] may return without
    /// blocking.
    ///
    /// `post` has release memory order semantics and synchronizes with `wait`.
    ///
    /// `queue_to_own` is the [`OwnedWaitQueue`] that the unblocked thread will take ownership of.
    /// If this is `Some`, then we will perform an assign-owner operation on the queue. If there is
    /// no thread waiting, then no assign-owner operation will occur.
    ///
    /// Every call to this method must wake one waiter unless the queue is empty.
    ///
    /// When leaving this method, we must have either
    ///   - incremented a non-negative count or
    ///   - unblocked one thread and
    ///     - left an empty queue with a count of zero or
    ///     - left a non-empty queue with negative count
    ///
    /// Must not be called while a [`ChainLockTransaction`] is active on the current CPU (asserted
    /// by [`ChainLockTransaction::until_done`] whenever `waitq`'s lock is needed). If any
    /// spinlocks are held, preemption must have been disabled outside of the outermost one.
    #[inline]
    pub fn post(&self, queue_to_own: Option<&OwnedWaitQueue>) {
        // SAFETY: `self` is a valid `Semaphore`, kept alive by the caller's borrow for the whole
        // call.
        unsafe { Self::post_worker(self, queue_to_own) }
    }

    /// Implementation of [`Semaphore::post`], taking `this: *const Self` so that no `&Semaphore`
    /// is held after `waitq`'s lock is released (allowing a woken waiter to immediately destroy
    /// the `Semaphore`).
    ///
    /// # Safety
    ///
    /// - `this` must point to a valid `Semaphore` that remains alive at least until the count has
    ///   been updated without waking a waiter, or until a waiter has been dequeued and `waitq`'s
    ///   lock released.
    /// - The requirements of [`Semaphore::post`] regarding active transactions and held spinlocks
    ///   apply.
    #[inline]
    unsafe fn post_worker(this: *const Self, queue_to_own: Option<&OwnedWaitQueue>) {
        // When calling post, we know we cannot be holding any chain locks (since we
        // demand that there be no transaction in process). In addition, if they are
        // holding any spinlocks, they need to have disabled local preemption outside
        // of the outer-most scope of the spin-lock(s) they hold.  Otherwise, posting
        // to the semaphore might result in a local preemption while a spin-lock is
        // held, something which cannot be permitted.
        debug_assert!(
            !preempt_is_enabled() || (num_spinlocks_held() == 0),
            "Preemption {} Num Spinlocks {}",
            u8::from(preempt_is_enabled()),
            num_spinlocks_held()
        );

        // Is the count greater than or equal to zero?  If so, increment and return.
        // Take care to not increment a negative count.
        //
        // Memory ordering: a successful increment is `Release`, pairing with the `Acquire`
        // decrement in `wait_worker`. The initial load and the CAS failure ordering are
        // `Relaxed` because the value read is only a hint, which the next CAS validates.
        {
            // SAFETY: The caller guarantees `this` points to a valid `Semaphore`, and no waiter
            // can be woken (and so destroy it) while this reference is in use.
            let count: &AtomicI64 = unsafe { &(*this).count };
            let mut old_count = count.load(Ordering::Relaxed);
            while old_count >= 0 {
                match count.compare_exchange_weak(
                    old_count,
                    old_count + 1,
                    Ordering::Release,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => return,
                    Err(observed) => old_count = observed,
                }
            }
        }

        // SAFETY: Forwarded from this function's `# Safety`.
        unsafe { Self::post_slow(this, queue_to_own) }
    }

    /// Lock-acquiring slow path of [`Semaphore::post_worker`], taken when the count was observed
    /// to be negative (so there may be waiters to wake).
    ///
    /// This is kept out of line (but not `#[cold]`, since it is the normal path whenever a waiter
    /// is blocked) so that the lock-free fast path in `post_worker` needs no stack frame or
    /// callee-saved registers.
    ///
    /// # Safety
    ///
    /// Those of [`Semaphore::post_worker`].
    #[inline(never)]
    unsafe fn post_slow(this: *const Self, queue_to_own: Option<&OwnedWaitQueue>) {
        // The fast-path has failed, looks like we are going to need to obtain some
        // locks in order to proceed.  Create the CLT we will need to do so now.
        let do_transaction = |token: &ChainLockTransactionToken| -> TransactionResult<()> {
            // SAFETY: `EAGER_RESCHED_DISABLE_AND_IRQ_SAVE_OPTION` disables eager rescheduling,
            // which counts as preemption being disabled for the duration of this transaction.
            let preempt_disabled = unsafe { PreemptDisabledToken::new() };

            let thread_ptr = {
                // SAFETY: The caller guarantees `this` points to a valid `Semaphore` that stays
                // live at least until `guard.release()` at the end of this block (or until a
                // return from this block that wakes no waiter). Nothing reads it afterwards.
                let sema: &Self = unsafe { &*this };

                // We observed a negative count and have not yet incremented it.  There might
                // be waiters waiting.  We'll need to acquire the lock and check.
                let mut guard = OwnerGuard::new(&sema.waitq, token);

                // Because we hold the lock we know that no other thread can transition the
                // count from non-negative to negative or vice versa.  If the count is
                // non-negative, then there must be no waiters so just increment and return.
                //
                // Memory ordering: this load is `Relaxed` because every transition across zero
                // is made with `waitq`'s lock held, which we now hold. The updates to 1 below are
                // `Release` for the same reason as the fast path: a later `wait` may consume the
                // count without taking the lock.
                let old_count = sema.count.load(Ordering::Relaxed);
                if old_count >= 0 {
                    debug_assert!(
                        guard.proof().count() == 0,
                        "q={} old_count={}",
                        guard.proof().count(),
                        old_count
                    );
                    sema.count.fetch_add(1, Ordering::Release);
                    return DONE.into();
                }

                // Because we hold the lock we know the number of waiters cannot change out
                // from under us.  At this point we know the count is negative, and it cannot
                // become non-negative without holding our queue's lock.  Check for waiters to
                // wake.
                let num_in_queue = guard.proof().count();
                if num_in_queue == 0 {
                    // There are no waiters to wake.  They must have timed out or been
                    // interrupted.  Reset the count and perform our increment.
                    sema.count.store(1, Ordering::Release);
                    return DONE.into();
                }

                // At this point we know there's at least one waiter waiting.  We're committed
                // to waking.  However, we need to determine what the count should be when we
                // drop the lock and return.  After we wake, if there are no waiters left, the
                // count should be reset to zero, otherwise it should remain negative.
                //
                // Try to wake one of the threads in the queue, but be ready for it to fail
                // because of a backoff error.
                let thread_ptr =
                    guard.proof().peek_front().expect("non-empty wait queue has a front");
                // SAFETY: `num_in_queue != 0`, so `peek_front` returned a thread which is
                // currently blocked in `sema.waitq`, and which cannot exit while `sema.waitq`'s
                // lock (held by `guard`) or its own lock (held by `thread_guard` below, once
                // acquired, until `scheduler::unblock*` releases it) is held. `thread` and
                // `thread_guard` are scoped to this block so no `&Thread` remains live across
                // `scheduler::unblock*`.
                let thread: &Thread = unsafe { thread_ptr.as_ref() };
                let Some(mut thread_guard) = OwnerGuard::acquire_or_backoff(thread, token) else {
                    return Action::Backoff.into();
                };

                // If we have a queue_to_own, we will perform a few operations with the
                // following actors and objects:
                //
                //    P_c: Current thread
                //    P_w: Woken thread
                //    Q_o: Queue to own
                //    Q_w: Queue to wake from
                //
                //    Starting state:
                //    P_c  AND   P_w -> Q_w
                //
                //    Intermediate state:
                //    Q_w   AND   Q_o -> P_w   AND   P_c
                //
                //    Target state:
                //    Q_w  AND   P_c -> Q_o -> P_w
                //
                // We begin at the starting state, and with this function, transition to the
                // intermediate state. `assign_owner_locked` performs the "Q_o -> P_w" join, and
                // `dequeue_thread` performs the "P_w -> Q_w" split.
                //
                // To reach the target state, `OwnedWaitQueue::block_and_assign_owner_locked`
                // must perform the "P_c -> Q_o -> P_w" join. This occurs when in
                // `MessageWaiter::wait` (object/channel_dispatcher.rs).
                if let Some(queue_to_own) = queue_to_own {
                    // SAFETY: The active transaction has not been finalized, and
                    // `queue_to_own`'s lock is not held (the only locks held are `sema.waitq`'s
                    // and `thread`'s). `thread` is blocked, so it has been started, and its
                    // downstream PI chain consists solely of `sema.waitq` (a plain `WaitQueue`,
                    // which is always the target node of its PI graph), whose lock is held by
                    // this transaction. Since `sema.waitq` is a terminal node and is a different
                    // object from `queue_to_own` (an `OwnedWaitQueue`), the resulting chain
                    // `queue_to_own -> thread -> sema.waitq` cannot form a cycle.
                    if unsafe {
                        queue_to_own.assign_owner_locked(
                            &mut thread_guard.proof(),
                            token,
                            &preempt_disabled,
                        )
                    }
                    .is_err()
                    {
                        thread_guard.release();
                        return Action::Backoff.into();
                    }
                }

                // SAFETY: `thread` was obtained from `guard.proof().peek_front()`, so it is
                // currently blocked in `sema.waitq`; `sema.waitq`'s lock has been held
                // continuously since then, and `thread`'s lock is held by `thread_guard`.
                unsafe {
                    guard.proof().dequeue_thread(&mut thread_guard.proof(), Ok(()));
                }

                // If we are waking the last thread from the queue, set the negative count
                // back to zero.  We know that this is safe because we are still holding the
                // queue's lock.  Signaling threads cannot increment the count because it is
                // currently negative, and they cannot transition from negative to
                // non-negative without holding the queue's lock.  Likewise, Waiting threads
                // cannot decrement the count (again, because it is negative) without first
                // obtaining the queue's lock.  This holds true even if the thread we just
                // woke starts running on another CPU and attempts to alter the count
                // with either a post or a wait operation.
                if num_in_queue == 1 {
                    // Memory ordering: `Release`, matching the C++ implementation. The woken
                    // thread is synchronized via the queue and thread locks rather than `count`,
                    // and any later fast-path increment continues this store's release sequence.
                    sema.count.store(0, Ordering::Release);
                }

                guard.release();
                let _ = thread_guard.into_unguarded();
                thread_ptr
            };

            ChainLockTransaction::finalize(token);
            if queue_to_own.is_some() {
                // The new owner of the queue will unblock synchronously. This causes us to defer
                // rescheduling until we block in `MessageWaiter::wait`
                // (object/channel_dispatcher.rs).
                // SAFETY: `thread_ptr` is non-idle (it was blocked in `waitq`) and was dequeued
                // from `waitq` with its lock held as the sole lock in the active, finalized
                // transaction `token` and no conflicting reference, guard, or proof live;
                // interrupts and local preemption are disabled by
                // `EAGER_RESCHED_DISABLE_AND_IRQ_SAVE_OPTION`; and `thread_ptr` is not
                // dereferenced after this call.
                unsafe { scheduler::unblock_synchronous(thread_ptr, token) };
            } else {
                // SAFETY: Same preconditions as `unblock_synchronous` above; `scheduler::unblock`
                // has the identical safety contract.
                unsafe { scheduler::unblock(thread_ptr, token) };
            }
            DONE.into()
        };
        ChainLockTransaction::until_done(
            EAGER_RESCHED_DISABLE_AND_IRQ_SAVE_OPTION,
            clt_tag!("Semaphore::Post"),
            do_transaction,
        );
    }

    /// If the count is positive, decrement the count and return `Ok(())`. Otherwise, decrement
    /// the count and wait (uninterruptibly) until some other thread wakes us via
    /// [`Semaphore::post`].
    ///
    /// `wait_infinite` has acquire memory order semantics and synchronizes with `post`.
    ///
    /// # Caller requirements
    ///
    /// As with the other safe blocking primitives (e.g. [`Event::wait`] and [`thread::sleep`]),
    /// this must only be called from thread context (after threading has been initialized) where
    /// blocking is permitted: no spinlocks held, blocking not disallowed, and no
    /// [`ChainLockTransaction`] active on the current CPU (the last is asserted by
    /// [`ChainLockTransaction::until_done`] whenever `waitq`'s lock is needed).
    ///
    /// [`Event::wait`]: crate::kernel::event::Event::wait
    /// [`thread::sleep`]: crate::kernel::thread::sleep
    #[inline]
    pub fn wait_infinite(&self) -> Result<(), Status> {
        // SAFETY: `self` is a valid `Semaphore`, kept alive by the caller's borrow for the whole
        // call; the remaining requirements are this function's documented caller requirements
        // (`Deadline::infinite()` has no timeline).
        unsafe { Self::wait_worker(self, &const { Deadline::infinite() }, Interruptible::No) }
    }

    /// Just like [`Semaphore::wait_infinite`], but interruptible. In addition to `Ok(())`, the
    /// result can be `Err(Status::TIMED_OUT)` if the deadline had passed or one of the
    /// `Status::INTERNAL_INTR_*` errors if the thread had a signal delivered.
    ///
    /// `wait` has acquire memory order semantics and synchronizes with `post`.
    ///
    /// # Caller requirements
    ///
    /// Those of [`Semaphore::wait_infinite`]. In addition, a finite `deadline` must be on the
    /// monotonic timeline (a [`Deadline`] does not record its timeline).
    #[inline]
    pub fn wait(&self, deadline: &Deadline) -> Result<(), Status> {
        // SAFETY: `self` is a valid `Semaphore`, kept alive by the caller's borrow for the whole
        // call; the remaining requirements are this function's documented caller requirements.
        unsafe { Self::wait_worker(self, deadline, Interruptible::Yes) }
    }

    /// Observe the current internal count of the semaphore.
    ///
    /// This should only be used for testing/diagnostic purposes.
    pub fn count(&self) -> i64 {
        // Memory ordering: `Relaxed`, since this is only a diagnostic snapshot.
        self.count.load(Ordering::Relaxed)
    }

    /// Observe the current internal count of waiters.
    ///
    /// This should only be used for testing/diagnostic purposes.
    pub fn num_waiters(&self) -> u64 {
        single_chain_lock_guard_owned!(
            scope,
            &self.waitq,
            IRQ_SAVE_OPTION,
            clt_tag!("Semaphore::num_waiters")
        );
        u64::from(scope.proof().count())
    }

    /// Common implementation of [`Semaphore::wait`] and [`Semaphore::wait_infinite`]: decrements
    /// the count, and blocks in `waitq` until `deadline` (with `interruptible`) if the count was
    /// not positive.
    ///
    /// Takes `this: *const Self` so that no `&Semaphore` or `&WaitQueue` is held across
    /// [`scheduler::block`], during which a posting thread may wake this thread and destroy the
    /// `Semaphore`.
    ///
    /// # Safety
    ///
    /// - `this` must point to a valid `Semaphore` that remains alive at least until the count has
    ///   been decremented without blocking, or until this thread has been inserted into `waitq`
    ///   and `waitq`'s lock released.
    /// - The current thread must be running in thread context (after threading has been
    ///   initialized) where blocking is permitted (no spinlocks held and blocking not
    ///   disallowed).
    /// - If `deadline` is not infinite, it must use the monotonic timeline.
    /// - No [`ChainLockTransaction`] may be active on the current CPU (asserted by
    ///   [`ChainLockTransaction::until_done`] whenever `waitq`'s lock is needed).
    #[inline]
    unsafe fn wait_worker(
        this: *const Self,
        deadline: &Deadline,
        interruptible: Interruptible,
    ) -> Result<(), Status> {
        // Handling failed waits -- Waits can fail due to timeout or thread signal.
        // When a `wait` fails, the caller cannot proceed to the resource guarded by the
        // semaphore.  It's as if the waiter gave up and left.  We want to ensure failed
        // waits do not impact other waiters.  While it seems like a failed wait should
        // simply "undo" its decrement, it is not safe to do so in `wait`.  Instead, we
        // "fix" the count in subsequent call to `post`.
        //
        // To understand why we can't simply fix the count in `wait` after returning from
        // `WaitQueue::block`, let's look at an alternative (buggy) implementation of `post` and
        // `wait`.  In this hypothetical implementation, `post` increments and `wait` decrements
        // before `block`, but also increments if `block` returns an error.  With this
        // hypothetical implementation in mind, consider the following sequence of
        // operations:
        //
        //    Q  C
        //    0  0
        // 1W 1 -1  B
        // 1T 0 -1
        // 2P 0  0
        // 3W 1 -1  B
        // 1R 1  0
        //
        // The way to read the sequence above is that the wait queue (Q) starts empty
        // and the count (C) starts at zero.  Thread1 calls `wait` (1W) and blocks (B).
        // Thread1's times out (1T) and is removed from the queue, but has not yet
        // resumed execution.  Thread2 calls `post` (2P), but does not unblock any threads
        // because it finds an empty queue. Thread3 calls `wait` (3W) and blocks (B).
        // Thread1 returns from `block`, resumes execution (1R), and increments the count.
        // At this point Thread3 is blocked as it should be (two `post`s and one failed
        // `wait`), however, a subsequent call to `post` will not unblock it.  We have a
        // "lost wakeup".

        // Is the count greater than zero?  If so, decrement and return.  Take care to
        // not decrement zero or a negative value.
        //
        // Memory ordering: a successful decrement is `Acquire`, pairing with the `Release`
        // increments and stores in `post_worker`. The initial load and the CAS failure ordering
        // are `Relaxed` because the value read is only a hint, which the next CAS validates.
        {
            // SAFETY: The caller guarantees `this` points to a valid `Semaphore` that remains
            // alive at least until this thread either consumes the count or blocks.
            let count: &AtomicI64 = unsafe { &(*this).count };
            let mut old_count = count.load(Ordering::Relaxed);
            while old_count > 0 {
                match count.compare_exchange_weak(
                    old_count,
                    old_count - 1,
                    Ordering::Acquire,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => return Ok(()),
                    Err(observed) => old_count = observed,
                }
            }
        }

        // SAFETY: Forwarded from this function's `# Safety`.
        unsafe { Self::wait_slow(this, deadline, interruptible) }
    }

    /// Lock-acquiring (and possibly blocking) slow path of [`Semaphore::wait_worker`], taken when
    /// the count was observed to be zero or negative.
    ///
    /// This is kept out of line (but not `#[cold]`, since it is the normal path whenever the
    /// caller needs to block) so that the lock-free fast path in `wait_worker` needs no stack
    /// frame or callee-saved registers.
    ///
    /// # Safety
    ///
    /// Those of [`Semaphore::wait_worker`].
    #[inline(never)]
    unsafe fn wait_slow(
        this: *const Self,
        deadline: &Deadline,
        interruptible: Interruptible,
    ) -> Result<(), Status> {
        // We either observed that count is zero or negative.  We have not
        // decremented yet.  We may or may not need to block, but we need to hold
        // our queue's lock before proceeding.
        ChainLockTransaction::until_done(
            IRQ_SAVE_OPTION,
            clt_tag!("Semaphore::Wait"),
            |token: &ChainLockTransactionToken| -> TransactionResult<Result<(), Status>> {
                enum PreambleOutcome {
                    Block(*const WaitQueueBase),
                    Done(Result<(), Status>),
                }

                let (outcome, mut current_thread_guard) = {
                    // SAFETY: The caller guarantees `this` points to a valid `Semaphore` that
                    // stays live at least until `block_etc_preamble` below releases `waitq`'s
                    // lock (or until the count is consumed without blocking). Nothing reads it
                    // after this block.
                    let sema: &Self = unsafe { &*this };
                    let guard = OwnerGuard::new(&sema.waitq, token);

                    // Acquire the current thread's lock before mutating `count` so that if we must
                    // back off (e.g., against an `OwnedWaitQueue` owner-replacement transaction
                    // holding `current_thread`'s lock while walking an old owner's PI chain to
                    // `sema.waitq`), we can release `sema.waitq` without undoing a decrement.
                    //
                    // SAFETY: `ThreadPtr::current` requires that threading has been initialized,
                    // which the caller guarantees (thread context). `as_ref` requires the thread
                    // to stay alive for the reference's lifetime, which holds since the current
                    // thread cannot exit while it is running this closure.
                    let current_thread: &Thread = unsafe { ThreadPtr::current().as_ref() };
                    let Some(mut current_thread_guard) =
                        OwnerGuard::acquire_or_backoff(current_thread, token)
                    else {
                        core::hint::cold_path();
                        guard.release();
                        return TransactionResult::BACKOFF;
                    };

                    // Because we hold `waitq`'s lock we know that no other thread can transition
                    // the count from non-negative to negative or vice versa. If we can decrement a
                    // positive count, then we're done and don't need to block.
                    //
                    // Memory ordering: `Acquire`, pairing with the `Release` updates in
                    // `post_worker`.
                    let old_count = sema.count.fetch_sub(1, Ordering::Acquire);
                    let outcome = if old_count > 0 {
                        // Lost a race with a `post` between the fast path and taking the lock.
                        // Release `waitq`'s lock before leaving the scope of `sema: &Self` and
                        // flow out to the single `current_thread_guard.release()` and
                        // `TransactionResult::Value` epilogue so LLVM does not tail-merge
                        // `guard.release()` across `TransactionResult::BACKOFF` and `Value`.
                        core::hint::cold_path();
                        guard.release();
                        PreambleOutcome::Done(Ok(()))
                    } else {
                        ChainLockTransaction::finalize(token);
                        // The preamble/postamble split is used instead of `WaitQueue::block`
                        // because a posting thread may destroy this `Semaphore` before
                        // `scheduler::block` returns, so no `&Semaphore` or `&WaitQueue` may
                        // outlive the preamble.
                        //
                        // SAFETY: The preconditions of `WaitQueue::block_etc_preamble` are met:
                        // - `current_thread` is the currently running thread (so it is
                        //   `THREAD_RUNNING`), and it is not queued in any wait queue since only a
                        //   thread can block itself. Blocking is permitted per the caller's
                        //   contract.
                        // - The active transaction was finalized above, with `sema.waitq`'s lock
                        //   (held by `guard`, which the preamble consumes and releases) and
                        //   `current_thread`'s lock (held by `current_thread_guard`) as the only
                        //   held chain locks.
                        // - A finite `deadline` is on the monotonic timeline per the caller's
                        //   contract.
                        // - `sema.waitq` remains valid while `current_thread` is blocked in it,
                        //   since the caller guarantees `this` stays live until the preamble
                        //   releases `waitq`'s lock, and `current_thread` cannot be dequeued
                        //   (allowing the `Semaphore` to be destroyed) until `current_thread`'s
                        //   lock is released inside `block_etc_postamble`.
                        // - The postamble is invoked below on `Ok`, before `current_thread`'s lock
                        //   is released.
                        match unsafe {
                            WaitQueue::block_etc_preamble(
                                guard,
                                &mut current_thread_guard.proof(),
                                deadline,
                                0,
                                ResourceOwnership::Normal,
                                interruptible,
                                token,
                            )
                        } {
                            Ok(base_ptr) => PreambleOutcome::Block(base_ptr),
                            Err(status) => {
                                core::hint::cold_path();
                                PreambleOutcome::Done(Err(status))
                            }
                        }
                    };
                    (outcome, current_thread_guard)
                };

                let result = match outcome {
                    PreambleOutcome::Block(base_ptr) => {
                        // SAFETY: `base_ptr` was returned by `block_etc_preamble` above, which
                        // released `waitq`'s lock; the finalized transaction holds only
                        // `current_thread`'s lock (proved by `current_thread_guard`); blocking is
                        // permitted and a finite `deadline` is monotonic per the caller's contract.
                        unsafe {
                            WaitQueueBase::block_etc_postamble(
                                base_ptr,
                                current_thread_guard.proof(),
                                deadline,
                                token,
                            )
                        }
                    }
                    PreambleOutcome::Done(result) => result,
                };
                current_thread_guard.release();
                TransactionResult::Value(result)
            },
        )
    }
}

/// Semaphore tests
#[cfg(ktest)]
#[unittest::suite(name = "semaphore")]
mod tests {
    use crate::kconcurrent::ChainLocked;
    use crate::kernel::deadline::TimerSlack;
    use crate::kernel::mp::{self, cpu_num_to_mask};
    use crate::kernel::thread::{self, DEFAULT_PRIORITY};
    use crate::platform_rs::timer::{
        DurationMono, InstantMono, current_mono_time, zx_msec, zx_usec,
    };
    use core::ffi::c_void;
    use core::sync::atomic::{AtomicBool, AtomicU32};
    use pin_init::stack_pin_init;
    use unittest::{
        assert_eq, assert_err, assert_ge, assert_ok, assert_true, expect_eq, expect_true, subtest,
        unwrap_ok, unwrap_some,
    };

    /// Exercises basic semaphore initialization, posting, and non-blocking waits.
    #[test]
    fn smoke_test() {
        for initial_count in [0, 5, -2] {
            stack_pin_init!(let sema = Semaphore::new(initial_count));
            assert_eq!(initial_count, sema.count());
            assert_eq!(0u64, sema.num_waiters());
        }

        const POST_COUNT: i64 = 10;
        stack_pin_init!(let sema = Semaphore::new(0));

        for i in 0..POST_COUNT {
            assert_eq!(i, sema.count());
            assert_eq!(0u64, sema.num_waiters());

            sema.post(None);

            assert_eq!(i + 1, sema.count());
            assert_eq!(0u64, sema.num_waiters());
        }

        for i in 0..POST_COUNT {
            assert_eq!(POST_COUNT - i, sema.count());
            assert_eq!(0u64, sema.num_waiters());

            let result = sema.wait(&Deadline::infinite());
            assert_ok!(result);

            assert_eq!(POST_COUNT - i - 1, sema.count());
            assert_eq!(0u64, sema.num_waiters());
        }
    }

    /// Verifies that a timed-out wait returns `TIMED_OUT` and the next `post` repairs the count.
    #[test]
    fn timeout_test() {
        let deadline = Deadline::after_mono(DurationMono(zx_usec(10)), TimerSlack::none());

        stack_pin_init!(let sema = Semaphore::new(0));
        assert_eq!(0, sema.count());
        assert_eq!(0u64, sema.num_waiters());
        assert_err!(sema.wait(&deadline), Status::TIMED_OUT);
        assert_ge!(0, sema.count());
        assert_eq!(0u64, sema.num_waiters());

        // The timed-out wait left a non-positive count with an empty queue. The next `post` must
        // reset the count to 1 (rather than only incrementing a negative count) since there is
        // no waiter to wake.
        sema.post(None);
        assert_eq!(1, sema.count());
        assert_eq!(0u64, sema.num_waiters());
    }

    /// A `wait_infinite` on a posted semaphore consumes the count without blocking.
    #[test]
    fn wait_infinite_no_block_test() {
        stack_pin_init!(let sema = Semaphore::new(0));
        sema.post(None);
        assert_eq!(1, sema.count());
        assert_ok!(sema.wait_infinite());
        assert_eq!(0, sema.count());
        assert_eq!(0u64, sema.num_waiters());
    }

    /// Returns the owner of `owq` as observed while holding its lock.
    fn observe_owner(owq: &OwnedWaitQueue) -> Option<ThreadPtr> {
        single_chain_lock_guard_owned!(
            scope,
            owq,
            IRQ_SAVE_OPTION,
            clt_tag!("semaphore_test_observe_owner")
        );
        scope.proof().queue_owner()
    }

    /// A `post` with a `queue_to_own` but no waiter increments the count and assigns no owner.
    #[test]
    fn post_queue_no_waiter_test() {
        stack_pin_init!(let sema = Semaphore::new(0));
        stack_pin_init!(let queue = OwnedWaitQueue::init());
        sema.post(Some(&queue));
        assert_eq!(1, sema.count());
        assert_eq!(0u64, sema.num_waiters());
        assert_true!(observe_owner(&queue).is_none());
    }

    struct WaiterArgs<'a> {
        sema: &'a Semaphore,
        interruptible: Interruptible,
    }

    /// Creates and resumes a thread running `entry(arg)`.
    ///
    /// # Safety
    ///
    /// `arg` must remain valid for `entry` until the returned thread has been joined.
    unsafe fn spawn_waiter(
        entry: extern "C" fn(*mut c_void) -> i32,
        arg: *mut c_void,
    ) -> Result<ThreadPtr, Status> {
        // SAFETY: Forwarded from the caller.
        let waiter = unsafe {
            thread::create_with_priority(c"test semaphore".as_ptr(), entry, arg, DEFAULT_PRIORITY)
        }?;
        // SAFETY: `waiter` was just created and has not been resumed or joined yet.
        unsafe { waiter.resume() };
        Ok(waiter)
    }

    /// Each `post` wakes exactly one of several waiters; the count stays negative until the last.
    #[test]
    fn post_multiple_waiters_test() {
        stack_pin_init!(let sema = Semaphore::new(0));
        let args = WaiterArgs { sema: &sema, interruptible: Interruptible::No };
        let arg = core::ptr::from_ref(&args).cast_mut().cast();
        // SAFETY: `wait_sema_thread` only reads `args`, and both waiters are joined below before
        // `args` or `sema` go out of scope.
        let first = unwrap_ok!(unsafe { spawn_waiter(wait_sema_thread, arg) });
        // SAFETY: As above.
        let second = match unsafe { spawn_waiter(wait_sema_thread, arg) } {
            Ok(second) => second,
            Err(status) => {
                // Release and join `first` so that it never outlives `sema`.
                sema.post(None);
                // SAFETY: `first` has not been joined yet.
                let _ = unsafe { first.join(InstantMono::INFINITE) };
                assert_ok!(Err::<(), Status>(status));
                return false;
            }
        };
        let waiters = [first, second];
        while sema.num_waiters() != 2 {
            let _ = thread::sleep_relative(DurationMono(zx_msec(1)));
        }

        // Use non-fatal checks until the waiters have been woken and joined, so that they never
        // outlive `sema`.
        expect_eq!(-2, sema.count());

        // Waking a waiter which is not the last one leaves the (negative) count unchanged.
        sema.post(None);
        expect_eq!(-2, sema.count());
        expect_eq!(1u64, sema.num_waiters());

        sema.post(None);
        for waiter in waiters {
            // SAFETY: `waiter` has not been joined yet.
            let retcode = unwrap_ok!(unsafe { waiter.join(InstantMono::INFINITE) });
            expect_eq!(zx_types::ZX_OK, retcode);
        }
        assert_eq!(0, sema.count());
        assert_eq!(0u64, sema.num_waiters());
    }

    struct OwnerWaiterArgs<'a> {
        sema: &'a Semaphore,
        done: &'a Semaphore,
    }

    extern "C" fn wait_then_park_thread(arg: *mut c_void) -> i32 {
        // SAFETY: `arg` points to a valid `OwnerWaiterArgs` that outlives this thread, and is
        // only read.
        let args = unsafe { &*arg.cast::<OwnerWaiterArgs<'_>>() };
        let result = args.sema.wait_infinite();
        // Stay alive (and so keep ownership of any queue assigned by `post`) until released.
        let _ = args.done.wait_infinite();
        Status::result_into_raw(result)
    }

    /// A `post` with a `queue_to_own` and a waiter makes the woken thread the queue's owner.
    #[test]
    fn post_queue_assigns_owner_test() {
        stack_pin_init!(let sema = Semaphore::new(0));
        stack_pin_init!(let done = Semaphore::new(0));
        stack_pin_init!(let queue = OwnedWaitQueue::init());
        let args = OwnerWaiterArgs { sema: &sema, done: &done };
        // SAFETY: `wait_then_park_thread` only reads `args`, and `waiter` is joined below before
        // `args`, `sema` or `done` go out of scope.
        let waiter = unwrap_ok!(unsafe {
            spawn_waiter(wait_then_park_thread, core::ptr::from_ref(&args).cast_mut().cast())
        });
        while sema.num_waiters() != 1 {
            let _ = thread::sleep_relative(DurationMono(zx_msec(1)));
        }

        // The owner is assigned under the queue locks inside `post`, and the waiter cannot exit
        // (which would disown the queue) until `done` is posted, so this check is not racy. Use
        // non-fatal checks until the waiter has been joined.
        sema.post(Some(&queue));
        expect_true!(observe_owner(&queue) == Some(waiter));
        queue.reset_owner_if_no_waiters();
        expect_true!(observe_owner(&queue).is_none());

        done.post(None);
        // SAFETY: `waiter` has not been joined yet.
        let retcode = unwrap_ok!(unsafe { waiter.join(InstantMono::INFINITE) });
        assert_eq!(zx_types::ZX_OK, retcode);
        assert_eq!(0, sema.count());
        assert_eq!(0, done.count());
    }

    extern "C" fn wait_sema_thread(arg: *mut c_void) -> i32 {
        // SAFETY: `arg` points to a valid `WaiterArgs` that outlives this thread, and is only read.
        let args = unsafe { &*arg.cast::<WaiterArgs<'_>>() };
        let result = match args.interruptible {
            Interruptible::Yes => args.sema.wait(&Deadline::infinite()),
            Interruptible::No => args.sema.wait_infinite(),
        };
        Status::result_into_raw(result)
    }

    #[derive(Clone, Copy)]
    enum Signal {
        Post,
        PostQueue,
        Kill,
        Suspend,
    }

    /// Tests waking or signaling a thread blocked in `wait` (`Interruptible::Yes`) or
    /// `wait_infinite` (`Interruptible::No`).
    fn run_signal_test(signal: Signal, interruptible: Interruptible) -> bool {
        (subtest!(|signal: Signal, interruptible: Interruptible| {
            stack_pin_init!(let sema = Semaphore::new(0));
            assert_eq!(0, sema.count());
            assert_eq!(0u64, sema.num_waiters());

            let args = WaiterArgs { sema: &sema, interruptible };
            // SAFETY: `wait_sema_thread` only reads `args`, and `waiter` is joined below before
            // `args` or `sema` go out of scope.
            let waiter = unwrap_ok!(unsafe {
                spawn_waiter(wait_sema_thread, core::ptr::from_ref(&args).cast_mut().cast())
            });

            // SAFETY: `waiter` has not been joined yet.
            while !unsafe { waiter.is_blocked() } {
                let _ = thread::sleep_relative(DurationMono(zx_msec(1)));
            }

            // Use non-fatal checks until the waiter has been woken and joined, so that it never
            // outlives `sema`.
            expect_eq!(-1, sema.count());
            expect_eq!(1u64, sema.num_waiters());

            let (expected_error, expected_count) = match signal {
                Signal::Post => {
                    sema.post(None);
                    (zx_types::ZX_OK, 0)
                }
                Signal::PostQueue => {
                    stack_pin_init!(let queue = OwnedWaitQueue::init());
                    sema.post(Some(&queue));
                    // `queue` now has the waiter as its owner, which must be released before
                    // `queue` is dropped (an `OwnedWaitQueue` must not be destroyed while owned).
                    queue.reset_owner_if_no_waiters();
                    (zx_types::ZX_OK, 0)
                }
                Signal::Kill => {
                    // SAFETY: `waiter` has not been joined yet.
                    unsafe { waiter.kill() };
                    if interruptible == Interruptible::Yes {
                        (zx_types::ZX_ERR_INTERNAL_INTR_KILLED, -1)
                    } else {
                        sema.post(None);
                        (zx_types::ZX_OK, 0)
                    }
                }
                Signal::Suspend => {
                    // SAFETY: `waiter` has not been joined yet.
                    let _ = unsafe { waiter.suspend() };
                    if interruptible == Interruptible::Yes {
                        (zx_types::ZX_ERR_INTERRUPTED_RETRY, -1)
                    } else {
                        sema.post(None);
                        (zx_types::ZX_OK, 0)
                    }
                }
            };

            // SAFETY: `waiter` has not been joined yet.
            let retcode = unwrap_ok!(unsafe { waiter.join(InstantMono::INFINITE) });
            assert_eq!(expected_error, retcode);
            assert_eq!(expected_count, sema.count());
            assert_eq!(0u64, sema.num_waiters());

            if expected_count < 0 {
                // The interrupted waiter left a negative count with an empty queue, which the
                // next `post` repairs.
                sema.post(None);
                assert_eq!(1, sema.count());
                assert_eq!(0u64, sema.num_waiters());
            }
        }))(signal, interruptible)
    }

    /// A thread blocked in `wait` is woken by `post`.
    #[test]
    fn post_signal_test() {
        assert_true!(run_signal_test(Signal::Post, Interruptible::Yes));
    }

    /// A thread blocked in `wait` is woken by `post` with a `queue_to_own`.
    #[test]
    fn post_queue_signal_test() {
        assert_true!(run_signal_test(Signal::PostQueue, Interruptible::Yes));
    }

    /// A thread blocked in `wait` is woken by `kill` with `ZX_ERR_INTERNAL_INTR_KILLED`.
    #[test]
    fn kill_signal_test() {
        assert_true!(run_signal_test(Signal::Kill, Interruptible::Yes));
    }

    /// A thread blocked in `wait` is woken by `suspend` with `ZX_ERR_INTERRUPTED_RETRY`.
    #[test]
    fn suspend_signal_test() {
        assert_true!(run_signal_test(Signal::Suspend, Interruptible::Yes));
    }

    /// A thread blocked in `wait_infinite` is woken by `post`.
    #[test]
    fn post_uninterruptible_signal_test() {
        assert_true!(run_signal_test(Signal::Post, Interruptible::No));
    }

    /// A thread blocked in `wait_infinite` is woken by `post` with a `queue_to_own`.
    #[test]
    fn post_queue_uninterruptible_signal_test() {
        assert_true!(run_signal_test(Signal::PostQueue, Interruptible::No));
    }

    /// A thread blocked in `wait_infinite` ignores `kill` and subsequently unblocks on `post`.
    #[test]
    fn kill_uninterruptible_signal_test() {
        assert_true!(run_signal_test(Signal::Kill, Interruptible::No));
    }

    /// A thread blocked in `wait_infinite` ignores `suspend` and subsequently unblocks on `post`.
    #[test]
    fn suspend_uninterruptible_signal_test() {
        assert_true!(run_signal_test(Signal::Suspend, Interruptible::No));
    }

    /// Verifies `wait_slow` backs off and releases `waitq` when `current_thread`'s lock is held.
    #[test]
    fn wait_slow_backoff_test() {
        let active_mask = mp::get_online_mask() & scheduler::peek_active_mask();
        if active_mask.count_ones() < 2 {
            return true;
        }

        // Pin the current (holder) thread and the waiter thread to two distinct online, active
        // CPUs so both transactions execute concurrently with interrupts disabled.
        let holder_cpu = active_mask.trailing_zeros();
        let other_cpus = active_mask & !cpu_num_to_mask(holder_cpu);
        assert_true!(other_cpus != 0);
        let waiter_cpu = other_cpus.trailing_zeros();

        // SAFETY: Unit tests run in thread context after multi-threading is initialized.
        let current_thread = unsafe { ThreadPtr::current() };
        // SAFETY: `current_thread` is the live currently executing thread, `holder_cpu` is
        // online and scheduler-active, and no `ChainLockTransaction` or lock is held.
        let original_affinity =
            unsafe { current_thread.set_cpu_affinity(cpu_num_to_mask(holder_cpu)) };
        let _restore_affinity = zr::defer(move || {
            // SAFETY: `current_thread` is the live currently executing thread, and no
            // `ChainLockTransaction` or lock is held when this defer runs on test exit.
            unsafe { current_thread.set_cpu_affinity(original_affinity) };
        });

        // Cross-thread synchronization uses Release/Acquire handoffs:
        // - `ready`: waiter signals it is running on `waiter_cpu` before holder locks it.
        // - `go_round`: holder publishes the round number (or `u32::MAX` to exit) after locking
        //   `waiter` so holder's transaction token is strictly older than waiter's.
        // - `entered_round`: waiter signals it is about to enter `Semaphore::wait`.
        // - `done_round`: waiter signals its `Semaphore::wait` call has returned.
        struct BackoffArgs<'a> {
            sema: &'a Semaphore,
            ready: AtomicBool,
            go_round: AtomicU32,
            entered_round: AtomicU32,
            done_round: AtomicU32,
        }

        struct RoundOutcome {
            entered: bool,
            count_while_backed_off: Option<i64>,
            observed_backoff: bool,
        }

        /// Waiter thread entry point for `wait_slow_backoff_test`.
        ///
        /// # Safety
        ///
        /// `arg` must be non-null, properly aligned, and point to an initialized `BackoffArgs`
        /// with no mutable aliases that remains live until this thread exits and is joined.
        unsafe extern "C" fn backoff_waiter_thread(arg: *mut c_void) -> i32 {
            // SAFETY: By this function's `# Safety` contract, `arg` is non-null, aligned, points
            // to an initialized `BackoffArgs` with no mutable aliases, and remains live until
            // this thread exits and is joined.
            let args = unsafe { &*arg.cast::<BackoffArgs<'_>>() };
            args.ready.store(true, Ordering::Release);
            let mut last_round = 0u32;
            let mut status = Ok(());
            loop {
                let round = args.go_round.load(Ordering::Acquire);
                if round == u32::MAX {
                    break;
                }
                if round == last_round {
                    libarch::r#yield();
                    continue;
                }
                last_round = round;
                args.entered_round.store(round, Ordering::Release);
                let result = args.sema.wait(&Deadline::infinite());
                if status.is_ok() {
                    status = result;
                }
                args.done_round.store(round, Ordering::Release);
            }
            Status::result_into_raw(status)
        }

        stack_pin_init!(let sema = Semaphore::new(0));
        let args = BackoffArgs {
            sema: &sema,
            ready: AtomicBool::new(false),
            go_round: AtomicU32::new(0),
            entered_round: AtomicU32::new(0),
            done_round: AtomicU32::new(0),
        };

        // SAFETY: Passing null `t` lets `create_etc` allocate `Thread`; `backoff_waiter_thread`
        // receives a non-null, aligned pointer to initialized `Sync` `args` (with no mutable
        // aliases) kept alive until `join_waiter` or the explicit `join` below (installed
        // immediately after infallible `set_cpu_affinity`/`resume`); `alt_trampoline` is `None`;
        // and the test runs in blockable thread context with no active `ChainLockTransaction`.
        let waiter = unwrap_ok!(unsafe {
            thread::create_etc(
                core::ptr::null_mut(),
                b"sema_backoff_waiter",
                Some(backoff_waiter_thread),
                core::ptr::from_ref(&args).cast_mut().cast(),
                &scheduler::BaseProfile::new_fair(DEFAULT_PRIORITY),
                None,
            )
        });
        // SAFETY: `waiter` was just created and has not been resumed or joined yet, `waiter_cpu`
        // is online and scheduler-active, and no `ChainLockTransaction` or lock is held.
        unsafe { waiter.set_cpu_affinity(cpu_num_to_mask(waiter_cpu)) };
        // SAFETY: `waiter` is a newly created, non-idle, non-detached thread not yet resumed or
        // joined, and this test holds no spinlocks and has no active `ChainLockTransaction`.
        unsafe { waiter.resume() };

        let mut join_waiter = zr::defer(|| {
            args.go_round.store(u32::MAX, Ordering::Release);
            sema.post(None);
            // SAFETY: `waiter` is a distinct, non-detached thread resumed above and joined at most
            // once (either explicitly below after cancelling this defer, or here on early return),
            // never used afterward; no `&Thread` borrow of `waiter`, lock, or
            // `ChainLockTransaction` is live; and blocking is permitted.
            let _ = unsafe { waiter.join(InstantMono::INFINITE) };
        });

        // Wait until `waiter` is actively running on `waiter_cpu` before acquiring its lock.
        // Avoid sleeping here so `waiter` still has a fresh timeslice when `holder` locks it.
        let ready_deadline = current_mono_time() + DurationMono::from_millis(5000);
        while !args.ready.load(Ordering::Acquire) {
            assert_true!(current_mono_time() < ready_deadline);
            thread::r#yield();
        }

        const MAX_ROUNDS: u32 = 20;
        let mut outcome =
            RoundOutcome { entered: false, count_while_backed_off: None, observed_backoff: false };

        for round in 1..=MAX_ROUNDS {
            // Start an older (higher-priority) transaction holding `waiter`'s lock before `waiter`
            // enters `Semaphore::wait_slow`, so `wait_slow` receives a younger token and must back
            // off and release `sema.waitq`.
            outcome = ChainLockTransaction::until_done(
                IRQ_SAVE_OPTION,
                clt_tag!("sema_backoff_test"),
                |token: &ChainLockTransactionToken| {
                    // SAFETY: `waiter` remains alive until joined after this loop.
                    let waiter_ref: &Thread = unsafe { waiter.as_ref() };
                    let waiter_guard = OwnerGuard::new(waiter_ref, token);
                    let had_contender_before = waiter_ref.lock().has_contender(waiter_cpu);

                    args.go_round.store(round, Ordering::Release);

                    let enter_deadline = current_mono_time() + DurationMono::from_millis(20);
                    while args.entered_round.load(Ordering::Acquire) != round {
                        if current_mono_time() >= enter_deadline {
                            break;
                        }
                        libarch::r#yield();
                    }
                    let entered = args.entered_round.load(Ordering::Acquire) == round;

                    let mut wq_guard = None;
                    let mut count_while_backed_off = None;
                    if entered {
                        // Give `waiter` a brief window to enter `wait_slow` and acquire
                        // `sema.waitq`'s lock before we attempt to acquire it.
                        let settle_deadline = current_mono_time() + DurationMono::from_millis(5);
                        while sema.waitq.get_lock().is_unlocked()
                            && current_mono_time() < settle_deadline
                        {
                            libarch::r#yield();
                        }

                        // Attempt to acquire `sema.waitq` while still holding `waiter`'s lock.
                        // Use a bounded loop so a pre-fix deadlock fails cleanly instead of
                        // wedging the test kernel. Keep `wq_guard` held until after checking
                        // `waiter`'s contention state and releasing `waiter_guard`, so a
                        // late-entering waiter cannot record a backoff after `sema.count()` was
                        // already sampled.
                        let acquire_deadline = current_mono_time() + DurationMono::from_millis(200);
                        loop {
                            if let Some(guard) = OwnerGuard::try_acquire(&sema.waitq, token) {
                                count_while_backed_off = Some(sema.count());
                                wq_guard = Some(guard);
                                break;
                            }
                            if current_mono_time() >= acquire_deadline {
                                break;
                            }
                            libarch::r#yield();
                        }
                    }

                    ChainLockTransaction::finalize(token);
                    // Sample `waiter`'s own contention state while both `waiter_guard` and
                    // `wq_guard` are still held: holding `waiter_guard` prevents any release from
                    // clearing `waiter`'s contender mask, and holding `wq_guard` prevents a
                    // late-entering `waiter` from reaching `acquire_or_backoff` after
                    // `sema.count()` was sampled.
                    let observed_backoff =
                        !had_contender_before && waiter_ref.lock().has_contender(waiter_cpu);
                    waiter_guard.release();
                    if let Some(guard) = wq_guard {
                        guard.release();
                    }
                    TransactionResult::Value(RoundOutcome {
                        entered,
                        count_while_backed_off,
                        observed_backoff,
                    })
                },
            );

            // Wake `waiter` and wait for this round to complete before checking or retrying.
            sema.post(None);
            let done_deadline = current_mono_time() + DurationMono::from_millis(5000);
            while args.done_round.load(Ordering::Acquire) != round {
                assert_true!(current_mono_time() < done_deadline);
                let _ = thread::sleep_relative(DurationMono::from_micros(100));
            }

            if outcome.entered
                && outcome.count_while_backed_off.is_some()
                && outcome.observed_backoff
            {
                break;
            }
        }

        args.go_round.store(u32::MAX, Ordering::Release);
        join_waiter.cancel();
        // SAFETY: `waiter` is a distinct, non-detached thread resumed above, `join_waiter` was
        // just cancelled so this is the sole `join`, and `waiter` is never used afterward; no
        // `&Thread` borrow of `waiter`, lock, or `ChainLockTransaction` is live; and blocking is
        // permitted.
        let retcode = unwrap_ok!(unsafe { waiter.join(InstantMono::INFINITE) });

        assert_eq!(zx_types::ZX_OK, retcode);
        assert_true!(outcome.entered);
        let count_while_backed_off = unwrap_some!(outcome.count_while_backed_off);
        assert_eq!(0, count_while_backed_off);
        assert_true!(outcome.observed_backoff);
        assert_eq!(0, sema.count());
        assert_eq!(0u64, sema.num_waiters());
    }
}
