// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::current::current_get;
use super::preempt::{PreemptDisabledToken, preempt_is_enabled};
use super::{
    MigrateStage, THREAD_CREATE_COUNT, THREAD_DETACHED_EXIT_COUNT, THREAD_FLAG_DETACHED,
    THREAD_FLAG_FREE_STRUCT, THREAD_JOIN_COUNT, THREAD_RESUME_COUNT, THREAD_SIGNAL_SUSPEND,
    TaskState, Thread, ThreadListLockClass, ThreadPtr, migrate_list, thread_list,
};
use crate::arch_rs::enable_ints;
use crate::kconcurrent::{
    Action, ChainLock, ChainLockTransaction, ChainLockTransactionToken, ChainLocked, DONE,
    IRQ_SAVE_OPTION, NO_IRQ_SAVE_OPTION, OwnerGuard, PREEMPT_DISABLE_AND_IRQ_SAVE_OPTION,
    TransactionResult, acquire_both_or_backoff, clt_tag, single_chain_lock_guard,
    single_chain_lock_guard_owned,
};
use crate::kernel::auto_preempt_disabler::AnnotatedAutoPreemptDisabler;
use crate::kernel::deferred_deleter::{
    DeferredDeleteGuard, DeferredDeleteScope, drain_and_detach_current,
};
use crate::kernel::dpc::{Dpc, DpcRunner, QueueType};
use crate::kernel::owned_wait_queue::OwnedWaitQueue;
use crate::kernel::owned_wait_queue_pool::OwnedWaitQueuePool;
use crate::kernel::scheduler;
use crate::kernel::scheduler_state::{SchedulerStateBaseProfile, ThreadStateKind};
use crate::ksync_kernel::{IrqSavePolicy, NoIrqSavePolicy};
use crate::platform_rs::timer::InstantMono;
use core::ffi::{CStr, c_char, c_void};
use core::mem::MaybeUninit;
use core::ptr::NonNull;
use core::sync::atomic::Ordering;
use ksync::LockToken;
use zx_status::Status;
use zx_types::ZX_OBJ_TYPE_THREAD;

impl Thread {
    /// Erase this thread from all global lists, where applicable.
    ///
    /// `list_token` proves that `Thread::get_list_lock()`, which guards both global lists and
    /// this thread's nodes in them, is held (`TA_REQ(get_list_lock())`).
    ///
    /// # Safety
    ///
    /// Must be called at most once on `self`, during final thread teardown (`join`, `forget`, or a
    /// detached thread's exit path), when `self` is still linked in `thread_list` and will not have
    /// `Thread::SetMigrateFn` called on it afterwards.
    unsafe fn erase_from_lists_locked(&self, list_token: &mut LockToken<'_, ThreadListLockClass>) {
        // Every constructed thread is on the global thread list until it is erased here.
        debug_assert!(self.thread_list_node.in_container());
        // SAFETY: `thread_lists_init()` completed during early boot (before any thread could
        // be inserted into `THREAD_LIST`), `thread_list_node` is only ever linked into
        // `THREAD_LIST`, and it is in a container (guaranteed by the caller), so `self` is a
        // member of that list.
        let erased = unsafe { thread_list(list_token).erase(self) };
        debug_assert!(erased.is_some());
        if self.migrate_list_node.in_container() {
            // SAFETY: `thread_lists_init()` completed during early boot, `migrate_list_node`
            // is only ever linked into `MIGRATE_LIST`, and it is in a container (checked above),
            // so `self` is a member of that list.
            let _ = unsafe { migrate_list(list_token).erase(self) };
        }
    }

    /// Dpc callback used for cleaning up a detached Thread's resources.
    ///
    /// called back in the DPC worker thread to free the stack and/or the thread structure
    /// itself for a thread that is exiting on its own.
    ///
    /// # Safety
    ///
    /// `dpc` must be the `Dpc` that [`current_exit`] queued for its detached thread (as copied and
    /// invoked by the DPC worker), whose `arg` is that exiting thread; nothing else may free that
    /// thread.
    unsafe fn free_dpc(dpc: &Dpc) {
        let t = dpc
            .arg::<Thread>()
            .expect("Thread::free_dpc is always queued with the exiting thread as its argument");

        {
            // SAFETY: `t` is the exiting thread, which stays allocated until
            // `free_thread_resources` below; this `&Thread` does not outlive this block.
            let thread = unsafe { t.as_ref() };
            thread.assert_canary();

            // grab and release the thread's lock, which effectively serializes us with
            // the thread that is queuing itself for destruction.  It ensures that:
            //
            // 1) The thread is no longer on any lists or referenced in any way.
            // 2) The thread is no longer assigned to any scheduler, and it has already
            //    entered the scheduler for the final time.
            crate::kconcurrent::single_chain_lock_guard_owned!(
                guard,
                thread,
                IRQ_SAVE_OPTION,
                clt_tag!("Thread::FreeDpc")
            );
            debug_assert!(guard.proof().state() == ThreadStateKind::Death);
            core::sync::atomic::compiler_fence(Ordering::SeqCst);
        }

        // SAFETY: The thread is dead, off every list, and has entered the scheduler for the last
        // time (synchronized with by taking its lock above), so nothing else references it.
        unsafe { free_thread_resources(t.as_ptr()) };
    }
}

/// Releases the resources of a thread that is being torn down (`free_thread_resources`).
///
/// # Safety
///
/// `t` must point to a constructed `Thread` that is off the global lists, not scheduled, not in
/// any wait queue, and not referenced by anything else; it must not be used after this call.
unsafe fn free_thread_resources(t: *mut Thread) {
    // Free the thread structure itself unless marked otherwise.  If not freeing
    // it, manually trigger the Thread destructor so that DEBUG_ASSERTs present
    // in the owned_wait_queues member get triggered in all cases.
    OwnedWaitQueuePool::get().shrink();
    // SAFETY: `t` points to a constructed `Thread` that nothing else references (per the caller),
    // and the temporary `&Thread` ends with this statement.
    let free_struct = unsafe { (*t).free_struct() };
    // SAFETY: `t` is a constructed `Thread` off all lists and not referenced by anything else.
    unsafe { Thread::destroy_in_place(t) };
    if free_struct {
        // SAFETY: `THREAD_FLAG_FREE_STRUCT` is only set on heap-allocated `Thread`s (by
        // `create_etc` on a `Thread` allocated by `Thread::try_alloc`, or by `set_free_struct`,
        // whose contract requires the flag to match the allocation), and `destroy_in_place` just
        // ran its destructor so freeing as `Box<MaybeUninit<Thread>>` avoids a second drop.
        drop(unsafe { kalloc::Box::from_raw(t.cast::<MaybeUninit<Thread>>()) });
    }
}

/// The outcome of a successful call to [`ThreadPtr::detach_internal`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DetachResult {
    /// The thread has been flagged as detached, and will release its memory
    /// once execution is done.
    Detached,
    /// The thread had already exited, so it has been joined and its memory has
    /// been released.  The caller must not touch the thread again.
    Joined,
}

impl ThreadPtr {
    /// Makes a suspended thread executable (`Thread::Resume`).
    ///
    /// Called to mark a thread as schedulable.
    ///
    /// This function is called to start a thread which has just been
    /// created with [`create`] or which has been suspended with
    /// [`ThreadPtr::suspend`]. It can not fail.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// * The thread is non-idle and has not been joined or destroyed. If `self` is detached, it
    ///   must still be in [`ThreadStateKind::Initial`] with nothing concurrently starting or
    ///   freeing it before `resume` locks it (otherwise it could exit and be freed by `FreeDpc`
    ///   before `resume` acquires its lock), and `self` must not be used after this call since it
    ///   may exit and be freed by another CPU as soon as its lock is released.
    /// * Either `num_spinlocks_held() == 0` or local preemption is disabled
    ///   (`!preempt_is_enabled()`).
    /// * The caller does not have an active `ChainLockTransaction`
    ///   (`TA_EXCL(chainlock_transaction_token)`).
    pub unsafe fn resume(self) {
        // SAFETY: The caller guarantees the thread has not been joined or destroyed.
        unsafe { Thread::assert_canary_ptr(self.as_raw()) };

        // We cannot allow a resume to happen if we are holding any spinlocks, unless
        // local preemption has been disabled.  If we have local preemption enabled,
        // and a spinlock held, then it is theoretically possible for our current CPU
        // to be chosen as the target for the thread being resumed, triggering a local
        // preemption event.  This is illegal; being preempted while holding a
        // spinlock means that we might lose our CPU while holding a spinlock.
        //
        // So, assert this here.  Either we have no spinlocks, or preemption has
        // already been disabled (presumably to the point where we have dropped all of
        // our spinlocks)
        debug_assert!(
            (crate::arch_rs::ops::num_spinlocks_held() == 0) || !preempt_is_enabled(),
            "It is illegal to Resume a thread when any spinlocks are held unless local \
             preemption is disabled.  (spinlocks held {}, preemption enabled {})",
            crate::arch_rs::ops::num_spinlocks_held(),
            i32::from(preempt_is_enabled()),
        );

        // Disable preemption before grabbing the target thread's lock.  This will
        // ensure that we have dropped the target thread's lock before any local
        // reschedule takes place, helping to avoid lock thrash as the target thread
        // becomes scheduled for the first time.
        let do_transaction = |token: &ChainLockTransactionToken| -> TransactionResult<()> {
            let should_unblock = {
                // SAFETY: The thread has not been joined or destroyed (the caller's contract). The
                // reference is formed per attempt rather than captured, and ends with this block
                // before releasing the thread's lock.
                let this = unsafe { self.as_ref() };
                let mut guard = OwnerGuard::new(this, token);
                ChainLockTransaction::finalize(token);

                if guard.proof().state() == ThreadStateKind::Death {
                    core::hint::cold_path();
                    // The thread is dead, resuming it is a no-op.
                    let _ = guard.into_unguarded();
                    // SAFETY: `self.as_raw()` is the locked thread and `guard` was consumed above,
                    // so no guard, proof, or `&Thread` reference is live across the unlock.
                    unsafe { (*Thread::lock_ptr(self.as_raw())).as_chain_lock().release(token) };
                    return DONE.into();
                }

                // Emit the thread metadata the first time the thread is resumed so that trace
                // events written by this thread have the correct name and process association.
                if guard.proof().state() == ThreadStateKind::Initial {
                    // Only called from the trace macro arguments below, which are evaluated only
                    // when the trace category is enabled.
                    let job_koid = || {
                        // SAFETY: `self` is a live `Thread`, and its `user_thread_` reference (if
                        // any) keeps the `ThreadDispatcher` alive for as long as the `Thread` is.
                        match unsafe { self.user_thread_raw().as_ref() } {
                            Some(user_thread) => user_thread.process().job().get_koid(),
                            None => 0,
                        }
                    };
                    crate::ktrace::kernel_object!(
                        "kernel:meta",
                        this.tid(),
                        ZX_OBJ_TYPE_THREAD,
                        this.name().as_bytes(),
                        "process" => crate::ktrace::Koid(this.pid()),
                        "job" => crate::ktrace::Koid(job_koid()),
                    );
                }

                // Clear the suspend signal in case there is a pending suspend
                this.clear_signals(THREAD_SIGNAL_SUSPEND);
                let state = guard.proof().state();
                // Take over the lock from `guard` while it is still held, so that no `&Thread` is
                // passed across its release: a detached thread may be freed as soon as its lock is
                // released.
                let _ = guard.into_unguarded();
                state == ThreadStateKind::Initial || state == ThreadStateKind::Suspended
            };

            if should_unblock {
                // Wake up the new thread, putting it in a run queue on a cpu.
                // SAFETY: `self` is the stored pointer to the live, non-idle thread, whose lock
                // the active transaction (finalized above) holds as the sole lock with no
                // conflicting reference, guard, or proof live (`this` and `guard` ended with the
                // block above); an initial or suspended thread is not running and is in no wait
                // queue or run queue; interrupts and local preemption are disabled by
                // `PREEMPT_DISABLE_AND_IRQ_SAVE_OPTION`; and `self` is not dereferenced
                // afterwards.
                unsafe { scheduler::unblock(self, token) };
            } else {
                // SAFETY: `self.as_raw()` is the locked thread and `this` and `guard` ended with
                // the block above, so no guard, proof, or `&Thread` reference is live across the
                // unlock.
                unsafe { (*Thread::lock_ptr(self.as_raw())).as_chain_lock().release(token) };
            }

            THREAD_RESUME_COUNT.add(1);
            DONE.into()
        };
        ChainLockTransaction::until_done(
            PREEMPT_DISABLE_AND_IRQ_SAVE_OPTION,
            clt_tag!("Thread::Resume"),
            do_transaction,
        );
    }

    /// Marks a thread as detached, in this state its memory will be released once
    /// execution is done (`Thread::Detach`).
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// * The thread has not been joined, detached, or destroyed, and no other thread joins,
    ///   detaches, or forgets it concurrently.
    /// * `self` is not used after `detach()` returns unless the thread is still in its initial
    ///   state (i.e. it has not been resumed yet). If the thread has already exited, `detach()`
    ///   synchronously joins it (`join(InstantMono(0))`) and frees the [`Thread`] before returning;
    ///   once a detached thread has been resumed, it may exit and be freed at any time.
    /// * The caller does not hold `self`'s lock or `Thread::get_list_lock()`, and does not have an
    ///   active `ChainLockTransaction`, since `detach` creates its own transaction and may call
    ///   [`ThreadPtr::join`].
    pub unsafe fn detach(self) -> Result<(), Status> {
        // SAFETY: Forwarded from the caller.
        unsafe { self.detach_internal() }.map(|_| ())
    }

    /// Common implementation of [`ThreadPtr::detach`] and [`ThreadPtr::detach_and_resume`]
    /// (`Thread::DetachInternal`).
    ///
    /// # Safety
    ///
    /// The caller must uphold the [`ThreadPtr::detach`] preconditions.
    unsafe fn detach_internal(self) -> Result<DetachResult, Status> {
        // SAFETY: The caller guarantees the thread has not been joined, detached, or destroyed.
        unsafe { Thread::assert_canary_ptr(self.as_raw()) };

        #[derive(PartialEq, Eq)]
        enum JoinThread {
            No,
            Yes,
        }

        let do_transaction = |token: &ChainLockTransactionToken| -> TransactionResult<JoinThread> {
            // SAFETY: `PREEMPT_DISABLE_AND_IRQ_SAVE_OPTION` disables preemption for the duration
            // of this transaction.
            let preempt_disabled = unsafe { PreemptDisabledToken::new() };
            // SAFETY: The thread is neither detached nor joined yet, so it is not freed while this
            // transaction holds its lock.
            let this = unsafe { self.as_ref() };
            // Lock the target thread's state before proceeding.
            let mut guard = OwnerGuard::new(this, token);

            // Try to wake our joiners with the error "BAD_STATE" (the thread is now
            // detached and can no longer be joined).  If we fail, we need to drop our
            // locks and try again.  If we succeed, our transaction will be finalized
            // and we can finish updating all of our state.
            // SAFETY: The transaction is not yet finalized and only `this`'s lock is held (a
            // thread cannot be blocked in its own `retcode_wait_queue`).
            if !unsafe {
                this.task_state.try_wake_joiners(Err(Status::BAD_STATE), token, &preempt_disabled)
            } {
                return Action::Backoff.into();
            }

            // `flags` is relaxed; the thread's lock, held here, orders these updates with
            // [`ThreadPtr::join`] and `Thread::Current::Exit`, which read `DETACHED` under it.
            //
            // If the target thread is not yet dead, flag it as detached and get out.
            if guard.proof().state() != ThreadStateKind::Death {
                this.flags.fetch_or(THREAD_FLAG_DETACHED);
                let _ = guard.into_unguarded();
                // SAFETY: `self.as_raw()` is the locked thread and `guard` was consumed above, so
                // no guard, proof, or `&Thread` reference is live across the unlock, after which
                // the newly-detached thread may immediately exit and be freed on another CPU.
                unsafe { (*Thread::lock_ptr(self.as_raw())).as_chain_lock().release(token) };
                return TransactionResult::Value(JoinThread::No);
            }

            // Looks like the thread has already died.  Make sure the DETACHED flag has
            // been cleared (so that `join` continues).
            this.flags.fetch_and(!THREAD_FLAG_DETACHED); // makes sure `join` continues
            // Drop our lock and `join` to finish the cleanup.
            TransactionResult::Value(JoinThread::Yes)
        };

        let result = ChainLockTransaction::until_done(
            PREEMPT_DISABLE_AND_IRQ_SAVE_OPTION,
            clt_tag!("Thread::Detach"),
            do_transaction,
        );

        if result == JoinThread::Yes {
            // The thread was already dead, meaning we are the only ones positioned to do the
            // cleanup.
            //
            // This `join` cannot be moved inside `do_transaction`, as it creates its own
            // ChainLockTransaction, and nested transactions are not allowed.
            //
            // SAFETY: The thread is dead and was not detached (`DETACHED` was just cleared), and
            // the caller guarantees nobody else joins, detaches, or forgets it. Since the thread
            // is dead, `join` does not block and the caller is not that thread. `detach`'s
            // contract excludes holding the thread's lock or the list lock, and no transaction is
            // active here.
            unsafe { self.join(InstantMono(0)) }?;
            return Ok(DetachResult::Joined);
        }
        Ok(DetachResult::Detached)
    }

    /// Detaches and resumes a newly created thread (`Thread::DetachAndResume`).
    ///
    /// If the thread has already exited, it is joined and freed by the detach and is not
    /// resumed.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// * The [`ThreadPtr::detach`] preconditions hold.
    /// * Either the thread has already exited, or it is still in its initial state and nothing
    ///   else can start it (no concurrent `resume` or `kill`) before this call returns; otherwise
    ///   a detached thread could exit and be freed between the detach and the resume.
    /// * `self` is not used after this call, since the detached thread may exit and be freed as
    ///   soon as it is resumed.
    /// * The caller does not have an active `ChainLockTransaction`.
    pub unsafe fn detach_and_resume(self) -> Result<(), Status> {
        // SAFETY: Forwarded from the caller.
        let result = unsafe { self.detach_internal() }?;
        // If the thread had already exited, then `detach_internal` has joined it and
        // released its memory.  Resuming a dead thread is a no-op anyway, so skip the
        // `resume` rather than touch the freed thread.
        if result == DetachResult::Detached {
            // SAFETY: `detach_internal` returned `Detached`, so the thread had not exited, and the
            // caller guarantees nothing could start it in the meantime, so it has not been freed.
            unsafe { self.resume() };
        }
        Ok(())
    }

    /// Waits for the thread to reach [`ThreadStateKind::Death`], reads its return code, and
    /// unlinks it from the global thread lists (`Thread::Join` wait phase).
    ///
    /// Outlined from [`ThreadPtr::join`] so its `ChainLockTransaction`, `SpinLock` guard, and
    /// callee-saved register state are popped before synchronous thread and kernel-stack VMO
    /// teardown runs in [`free_thread_resources`].
    ///
    /// # Safety
    ///
    /// The caller must uphold the [`ThreadPtr::join`] preconditions. On `Ok`, the target thread is
    /// in [`ThreadStateKind::Death`], has been unlinked from the global thread lists, and is ready
    /// to be torn down by [`free_thread_resources`].
    #[inline(never)]
    unsafe fn join_wait_for_death(self, deadline: InstantMono) -> Result<i32, Status> {
        // SAFETY: The caller guarantees the thread has not been joined, forgotten, or freed.
        unsafe { Thread::assert_canary_ptr(self.as_raw()) };

        // No thread should be attempting to join itself.
        let current_thread = current_get();
        debug_assert!(self.as_raw() != current_thread);
        // SAFETY: `current_get()` returns the running thread, which outlives this call.
        let current_thread: &Thread = unsafe { &*current_thread };

        let mut retcode = 0;
        let mut finished = false;
        while !finished {
            let do_transaction = |token: &ChainLockTransactionToken| -> TransactionResult<Status> {
                // SAFETY: Only this joiner frees the thread (the caller excludes concurrent
                // join, detach, and forget). The reference is still formed per attempt and is not
                // held across `TaskState::join`, as that function requires.
                let this = unsafe { self.as_ref() };
                // Start by locking the global thread list lock, and the target thread's lock.
                ksync::lock!(
                    let mut list_guard = Thread::get_list_lock().lock_policy::<NoIrqSavePolicy>()
                );
                let mut guard = OwnerGuard::new(this, token);

                if this.detached() {
                    // the thread is detached, go ahead and exit
                    return TransactionResult::Value(Status::BAD_STATE);
                }

                // If we need to wait for our thread to die, we need exchange our current
                // locks (the target thread's lock and the list lock) for the current thread
                // and the wait_queue's lock.  If this operation fails with a back-off
                // error, we need to drop all of our locks and try again.
                if guard.proof().state() != ThreadStateKind::Death {
                    // SAFETY: The raw locks are only acquired here; no guard or proof for the
                    // current thread's lock or the target's retcode wait queue lock is live.
                    let acquired = unsafe {
                        acquire_both_or_backoff(
                            current_thread.lock().as_chain_lock(),
                            this.task_state.get_lock().as_chain_lock(),
                            token,
                        )
                    };
                    if !acquired {
                        core::hint::cold_path();
                        return Action::Backoff.into();
                    }
                    // SAFETY: The current thread's lock was just acquired by the active
                    // transaction, and no other guard or proof for it is live.
                    let mut current_guard =
                        unsafe { OwnerGuard::adopt_unchecked(current_thread, token) };

                    // We now have all of the locks we need for this operation.
                    ChainLockTransaction::finalize(token);

                    // Now go ahead and drop our other locks, and block in the wait queue.
                    // This will release the wait queue's lock for us, and will release and
                    // re-acquire our thread's lock (as we block and eventually become
                    // rescheduled).  Once we are done waiting, drop the current thread's
                    // lock, then either start again, or propagate any wait error we encounter
                    // up the stack.
                    guard.release();
                    list_guard.as_mut().release();
                    // SAFETY: The current thread is running, not in any wait queue, and may
                    // block (the caller's contract). The finalized transaction holds exactly the
                    // retcode wait queue's lock, with no guard or proof for it live, and the
                    // current thread's lock. The queue stays valid while we are blocked in it:
                    // the target is only freed by its joiner (us), and `this` is not used after
                    // `TaskState::join` returns.
                    let status = unsafe {
                        TaskState::join(
                            &raw const this.task_state,
                            &mut current_guard.proof(),
                            deadline,
                            token,
                        )
                    };
                    current_guard.release();
                    if let Err(status) = status {
                        return TransactionResult::Value(status);
                    }

                    // break out of the lock-acquisition loop, but do not set the finished
                    // flag.  This way, we will start a ChainLockTransaction on the new
                    // check of the thread's state instead of attempting to use our already
                    // finalized transaction.
                    return TransactionResult::Value(Status::SHOULD_WAIT);
                }

                this.assert_canary();
                let proof = guard.proof();
                debug_assert!(proof.state() == ThreadStateKind::Death);
                proof.wait_queue_state().assert_not_blocked(proof.token());

                // save the return code
                // SAFETY: The thread's lock is held, and the thread is dead, so its exit path has
                // already written the return code.
                retcode = unsafe { this.task_state.retcode() };

                // remove it from global lists
                // SAFETY: The thread is dead and is being torn down here by its sole joiner.
                unsafe { this.erase_from_lists_locked(list_guard.as_mut().token_mut()) };

                // Our canary will be cleared out in free_thread_resources, which
                // explicitly drops the `Thread`.  Set the finished flag and break out of our
                // retry loop, dropping our locks in the process.
                finished = true;
                TransactionResult::Value(Status::SHOULD_WAIT)
            };
            let result = ChainLockTransaction::until_done(
                IRQ_SAVE_OPTION,
                clt_tag!("Thread::Join"),
                do_transaction,
            );
            if result != Status::SHOULD_WAIT {
                return Err(result);
            }
        }

        Ok(retcode)
    }

    /// Waits `deadline` time for a thread to complete execution then releases its memory
    /// (`Thread::Join`).
    ///
    /// Returns the thread's return code on success.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// * The thread has not been joined or forgotten, has not been detached (unless it is still in
    ///   [`ThreadStateKind::Initial`] with nothing concurrently resuming it), and no other thread
    ///   joins, detaches, or forgets it concurrently.
    /// * The caller is not the thread itself.
    /// * No `&Thread` references to `self` remain live across `join`, since `free_thread_resources`
    ///   drops the `Thread` and frees the allocation when `join` returns `Ok`.
    /// * `self` is invalidated when `join` returns `Ok` and must not be used afterwards.
    /// * The caller does not hold `self`'s lock or `Thread::get_list_lock()`, and is in a context
    ///   where blocking is permitted with no active `ChainLockTransaction`.
    pub unsafe fn join(self, deadline: InstantMono) -> Result<i32, Status> {
        // SAFETY: Forwarded from the caller; no `&Thread` reference is held across this call or
        // `free_thread_resources` below.
        let retcode = unsafe { self.join_wait_for_death(deadline) }?;

        THREAD_JOIN_COUNT.add(1);

        // SAFETY: `join_wait_for_death` returned `Ok`, so the thread is in `Death` and off the
        // global lists, and only this joiner references it.
        unsafe { free_thread_resources(self.as_raw()) };

        Ok(retcode)
    }

    /// Remove this thread from the scheduler, discarding its execution state
    /// (`Thread::Forget`).
    ///
    /// This is almost certainly not the function you want.  In the general case,
    /// this is incredibly unsafe.
    ///
    /// This will free any resources allocated by [`create_etc`].
    ///
    /// # Safety
    ///
    /// The caller must ensure that `self` points to a valid `Thread` that is not the current
    /// thread, in a state where forgetting it is permitted (e.g. initialized but never started),
    /// not in any wait queue, and not referenced by anything else, and that `self` is not used
    /// after this call.
    pub unsafe fn forget(self) {
        debug_assert!(current_get() != self.as_raw());

        {
            // SAFETY: The caller guarantees `self` points to a valid `Thread`; the reference does
            // not outlive this block.
            let this = unsafe { self.as_ref() };
            ksync::lock!(
                let mut list_guard = Thread::get_list_lock().lock_policy::<IrqSavePolicy>()
            );
            crate::kconcurrent::single_chain_lock_guard_owned!(
                guard,
                this,
                NO_IRQ_SAVE_OPTION,
                clt_tag!("Thread::Forget")
            );
            let proof = guard.proof();
            debug_assert!(!proof.wait_queue_state().in_wait_queue(proof.token()));
            // SAFETY: The thread is being forgotten during final teardown and will not have
            // `SetMigrateFn` called on it afterwards.
            unsafe { this.erase_from_lists_locked(list_guard.as_mut().token_mut()) };
        }

        // SAFETY: The thread is off the global lists, not in any wait queue, and the caller hands
        // over the last reference.
        unsafe { free_thread_resources(self.as_raw()) };
    }
}

/// Creates a thread with `name` that will execute `entry` at [`DEFAULT_PRIORITY`]. `arg` will be
/// passed to `entry` when executed, and the return value of `entry` will be passed to `Exit()`.
///
/// This call allocates a thread and places it in the global thread list. This memory will be freed
/// by either [`ThreadPtr::join`] or [`ThreadPtr::detach`], one of which MUST be called.
///
/// The thread will not be scheduled until [`ThreadPtr::resume`] is called.
///
/// # Safety
///
/// The caller must ensure that `name` is a valid NUL-terminated string, that `entry` and `arg`
/// are safe to run on a new thread, and that it may block and does not have an active
/// `ChainLockTransaction`.
pub unsafe fn create(
    name: *const c_char,
    entry: extern "C" fn(*mut c_void) -> i32,
    arg: *mut c_void,
) -> Result<ThreadPtr, Status> {
    // SAFETY: Forwarded from the caller.
    unsafe { create_with_priority(name, entry, arg, DEFAULT_PRIORITY) }
}

pub use crate::kernel::scheduler_state::{DEFAULT_PRIORITY, HIGH_PRIORITY, LOW_PRIORITY};

/// Creates a thread with `name` that will execute `entry` at `priority`. `arg` will be passed to
/// `entry` when executed, and the return value of `entry` will be passed to `Exit()`
/// (`Thread::Create`).
///
/// This call allocates a thread and places it in the global thread list. This memory will be freed
/// by either [`ThreadPtr::join`] or [`ThreadPtr::detach`], one of which MUST be called.
///
/// The thread will not be scheduled until [`ThreadPtr::resume`] is called.
///
/// Thread priority is an integer from 0 (lowest) to 31 (highest). Standard priorities include
/// [`HIGH_PRIORITY`], [`DEFAULT_PRIORITY`], and [`LOW_PRIORITY`].
///
/// # Safety
///
/// The caller must ensure that `name` is a valid NUL-terminated string, that `entry` and `arg`
/// are safe to run on a new thread, and that it may block and does not have an active
/// `ChainLockTransaction`.
pub unsafe fn create_with_priority(
    name: *const c_char,
    entry: extern "C" fn(*mut c_void) -> i32,
    arg: *mut c_void,
    priority: i32,
) -> Result<ThreadPtr, Status> {
    // SAFETY: The caller guarantees `name` is a valid NUL-terminated string.
    let name = unsafe { CStr::from_ptr(name) }.to_bytes();
    // SAFETY: A null `t` makes `create_etc` allocate the `Thread`; the default trampoline runs
    // `entry`, which the caller guarantees is safe to run with `arg`; and the caller may block
    // with no active `ChainLockTransaction`.
    unsafe {
        create_etc(
            core::ptr::null_mut(),
            name,
            Some(entry),
            arg,
            &scheduler::BaseProfile::new_fair(priority),
            None,
        )
    }
}

/// Creates a thread with `name` that will execute `entry` with the given base `profile`. `arg`
/// will be passed to `entry` when executed, and the return value of `entry` will be passed to
/// `Exit()` (`Thread::Create`).
///
/// This call allocates a thread and places it in the global thread list. This memory will be freed
/// by either [`ThreadPtr::join`] or [`ThreadPtr::detach`], one of which MUST be called.
///
/// The thread will not be scheduled until [`ThreadPtr::resume`] is called.
///
/// # Safety
///
/// The caller must ensure that `entry` and `arg` are safe to run on a new thread, and that it may
/// block and does not have an active `ChainLockTransaction`.
pub unsafe fn create_with_profile(
    name: &[u8],
    entry: extern "C" fn(*mut c_void) -> i32,
    arg: *mut c_void,
    profile: &SchedulerStateBaseProfile,
) -> Result<ThreadPtr, Status> {
    // SAFETY: A null `t` makes `create_etc` allocate the `Thread`; the default trampoline runs
    // `entry`, which the caller guarantees is safe to run with `arg`; and the caller may block
    // with no active `ChainLockTransaction`.
    unsafe { create_etc(core::ptr::null_mut(), name, Some(entry), arg, profile, None) }
}

/// Create a new thread (`Thread::CreateEtc`).
///
/// This function creates a new thread.  The thread is initially suspended, so you
/// need to call [`ThreadPtr::resume`] to execute it.
///
/// - `t`: If not null, use the supplied Thread
/// - `name`: Name of thread
/// - `entry`: Entry point of thread
/// - `arg`: Arbitrary argument passed to entry(). It can be null.
/// - `profile`: Scheduling profile for the thread.
/// - `alt_trampoline`: If not `None`, an alternate trampoline for the thread to start on.
///
/// Returns the new thread, or an error on failure.
///
/// # Errors
///
/// Returns the error from growing the `OwnedWaitQueuePool` or initializing the thread's kernel
/// stack, or [`Status::NO_MEMORY`] if the `Thread` itself cannot be allocated.
///
/// # Safety
///
/// The caller must ensure that:
/// - `t` is either null or points to suitably aligned raw/unmanaged storage (e.g.
///   `MaybeUninit<Thread>`) valid for reads and writes of a `Thread`, holding no live value with
///   an automatic destructor, and not otherwise in use. If `t` is non-null: on `Ok`, the storage
///   must not be freed, moved, or reused until the returned thread has been destroyed in place by
///   [`ThreadPtr::join`], [`ThreadPtr::forget`], or (if detached) its exit path; on `Err`, `*t` is
///   either left untouched (if `OwnedWaitQueuePool::grow` fails) or constructed and already
///   destroyed in place (if `Thread::stack_init` fails), so the caller must not drop `*t`.
/// - `entry`, `arg`, and `alt_trampoline` are valid to execute on the new thread, and if
///   `alt_trampoline` is provided it upholds `Scheduler::TrampolineLockHandoff` and never returns.
/// - The caller may block and does not have an active `ChainLockTransaction`.
///
/// If these preconditions hold and this function returns `Ok`, the returned `Thread` is in
/// `ThreadStateKind::Initial`, linked in `THREAD_LIST`, with no attached `VmAspace`,
/// `ThreadDispatcher`, migration callback, or context-switch callback, and if the current CPU
/// was in blockable context on entry it remains in blockable context on return.
pub unsafe fn create_etc(
    t: *mut Thread,
    name: &[u8],
    entry: Option<unsafe extern "C" fn(*mut c_void) -> i32>,
    arg: *mut c_void,
    profile: &scheduler::BaseProfile,
    alt_trampoline: Option<unsafe extern "C" fn() -> !>,
) -> Result<ThreadPtr, Status> {
    // Ensure pool capacity for this thread. Do this before allocating
    // the thread itself to avoid complex unwinding.
    OwnedWaitQueuePool::get().grow()?;

    let mut flags: u32 = 0;

    let t = if let Some(t) = NonNull::new(t) {
        // assert that t is at least as aligned as the Thread is supposed to be
        debug_assert!(t.is_aligned());
        // SAFETY: The caller guarantees `t` is suitably aligned, pinned storage for a `Thread`
        // that is not otherwise in use.
        unsafe { Thread::init_in_place(t.as_ptr().cast::<MaybeUninit<Thread>>(), name) };
        t
    } else {
        flags |= THREAD_FLAG_FREE_STRUCT;
        let Some(t) = Thread::try_alloc(name) else {
            core::hint::cold_path();
            OwnedWaitQueuePool::get().shrink();
            return Err(Status::NO_MEMORY);
        };
        t
    };

    // save whether or not we need to free the thread struct and/or stack. This
    // must happen before anything below can fail, so that free_thread_resources
    // frees a heap-allocated thread struct on the error path.
    // SAFETY: `t` is a constructed `Thread` that no other thread can reach yet, and the temporary
    // `&Thread` ends with this statement.
    unsafe { t.as_ref().flags.store(flags) };

    {
        // Do not hold the thread's lock while we initialize it.  We are going to
        // perform some operations (like dynamic memory allocation) which will
        // require us to obtain potentially contested mutexes, something we cannot
        // safely do while holding any spinlocks, or chainlocks.
        //
        // Not holding the thread's lock here _should_ be OK.  We are basically in
        // the process of constructing the thread, no one else knows about this
        // memory just yet.  There are a limited number of ways that other CPUs in
        // the system could find out about this thread, and they should all involve
        // synchronizing via a lock which should establish proper memory ordering
        // semantics.
        //
        // 1) After we add the thread to the global thread list, debug code could
        //    find the thread, but only after synchronizing via the global thread
        //    list lock.
        // 2) After we add the thread to the scheduler (after create_etc), other CPUs
        //    can find out about it, but only after synchronizing via the
        //    scheduler's queue lock.
        //
        // `Scheduler::initialize_thread` and `arch_thread_initialize` nominally require the
        // thread's lock (`TA_REQ(thread->get_lock())`); exclusive ownership of the unpublished
        // thread while constructing it stands in for it here, as both of their contracts allow.

        // SAFETY: `t` is a constructed `Thread` that no other thread can reach yet, and no Rust
        // reference to it is live.
        unsafe { TaskState::init(&raw mut (*t.as_ptr()).task_state, entry, arg) };
        // SAFETY: As above; the caller owns the unpublished thread while constructing it.
        unsafe { scheduler::Scheduler::initialize_thread(t.as_ptr(), profile) };

        // SAFETY: As above; nothing else accesses the thread's `KernelStack`.
        if let Err(status) = unsafe { Thread::stack_init(t.as_ptr()) } {
            core::hint::cold_path();
            // SAFETY: `t` was constructed above and was never published.
            unsafe { free_thread_resources(t.as_ptr()) };
            return Err(status);
        }

        let alt_trampoline = match alt_trampoline {
            Some(alt_trampoline) => {
                core::hint::cold_path();
                alt_trampoline
            }
            None => rust_thread_trampoline,
        };

        // set up the initial stack frame
        // SAFETY: Early CPU 0 architectural initialization has completed (blocking is permitted per
        // `create_etc`'s contract, and `Thread::stack_init` succeeded above, allocating a
        // page-aligned kernel stack of `>= DEFAULT_STACK_SIZE` writable bytes and aligned
        // `unsafe_sp` / shadow-call stack); `t` is not yet visible to any scheduler and is uniquely
        // owned by the caller while constructing it; and `alt_trampoline` is a valid thread
        // trampoline that never returns.
        unsafe { crate::arch_rs::ops::thread_initialize(t.as_ptr(), alt_trampoline as usize) };
    }

    // SAFETY: `t` is a constructed `Thread`, which is only freed through `join`, `detach`, or
    // `forget` of the `ThreadPtr` returned below.
    let thread = unsafe { t.as_ref() };

    // Add it to the global thread list.  Be sure to grab the locks in the proper
    // order; global thread list lock first, then the thread's lock second.
    {
        ksync::lock!(let mut list_guard = Thread::get_list_lock().lock_policy::<IrqSavePolicy>());
        crate::kconcurrent::single_chain_lock_guard_owned!(
            thread_guard,
            thread,
            NO_IRQ_SAVE_OPTION,
            clt_tag!("Thread::CreateEtc")
        );
        // SAFETY: `thread_lists_init()` has completed (per `create_etc` running after early
        // thread initialization), `t` was just constructed so it is in no list, and it stays
        // allocated until it is erased from the list by `erase_from_lists_locked`.
        unsafe { thread_list(list_guard.as_mut().token_mut()).push_front_raw(t) };
    }

    THREAD_CREATE_COUNT.add(1);
    Ok(ThreadPtr(t))
}

/// Spawns a new kernel thread with default priority and resumes it.
///
/// # Safety
///
/// The caller must ensure that `entry` and `arg` are safe to run on a new thread,
/// and that the thread is joined before any borrowed data in `arg` is destroyed.
pub unsafe fn spawn(
    name: *const c_char,
    entry: extern "C" fn(*mut c_void) -> i32,
    arg: *mut c_void,
) -> Result<ThreadPtr, Status> {
    let thread = unsafe { create(name, entry, arg)? };
    unsafe { thread.resume() };
    Ok(thread)
}

/// Terminate the current thread.
///
/// Current thread exits with the specified return code.
///
/// This function does not return.
///
/// # Safety
///
/// The caller must ensure that:
/// - The calling CPU's per-CPU state is initialized and `construct_first_thread` has completed,
///   with the current thread being a valid, live, non-idle [`Thread`] in
///   `ThreadStateKind::Running`.
/// - Blocking is permitted (`!blocking_disallowed()`), and no [`ChainLockTransaction`], thread
///   lock, `Thread::get_list_lock()`, scheduler lock, spinlock, or lock conflicting with queued
///   deferred object destructors is held on the calling CPU.
/// - If the current thread has an attached `user_thread` (`ThreadDispatcher`) or an active
///   [`DeferredDeleteScope`], interrupts are enabled (`!ints_disabled()`).
/// - No Rust reference (`&` or `&mut`) aliases any active [`DeferredDeleteScope`] on the calling
///   thread.
pub unsafe fn current_exit(retcode: i32) -> ! {
    let current_thread = current_get();
    debug_assert!(!current_thread.is_null() && current_thread.is_aligned());
    // SAFETY: Caller guarantees `current_thread` points to a valid, live, non-idle `Thread`.
    unsafe { Thread::assert_canary_ptr(current_thread) };
    // SAFETY: `current_thread` is a valid, live `Thread`.
    debug_assert!(!unsafe { Thread::is_idle_ptr(current_thread) });

    // SAFETY: `current_thread` is a valid, live `Thread`, and its `user_thread` holds a strong
    // `fbl::RefPtr<ThreadDispatcher>` that stays alive until `Thread::drop` runs in
    // `free_thread_resources`.
    if let Some(user_thread) = unsafe { Thread::user_thread_ptr(current_thread).as_ref() } {
        debug_assert!(!crate::arch_rs::ints_disabled());
        let mut delete_scope = MaybeUninit::<DeferredDeleteScope>::uninit();
        // SAFETY: `delete_scope` is fresh stack storage and `_deferred_delete` drops at block exit
        // (nested if an outer scope is already active, or draining queued objects here otherwise)
        // while interrupts are enabled and no locks are held in blockable thread context.
        let _deferred_delete = unsafe { DeferredDeleteGuard::enter(&mut delete_scope) };
        // SAFETY: `user_thread` is the `ThreadDispatcher` of the currently exiting user thread,
        // which will never reenter userspace, the caller guarantees interrupts are enabled,
        // blocking is permitted, and no spinlocks, chain locks, or locks conflicting with queued
        // deferred object destructors are held, and `delete_scope` is only reached through
        // `_deferred_delete`'s raw pointer.
        unsafe { user_thread.exiting_current() };
    }

    // Drain any deferred object deletions queued on this thread (for example, during
    // `sys_thread_exit` or `exiting_current`) and detach any stack-allocated deletion scope before
    // disabling interrupts and terminating without unwinding the stack.
    // SAFETY: Caller guarantees `current_thread` is initialized in normal thread context
    // (`!blocking_disallowed()`) with no conflicting locks held, that interrupts are enabled
    // whenever a `DeferredDeleteScope` is active, and that no Rust reference aliases an active
    // scope (`delete_scope` above was only reached through `_deferred_delete`, now dropped).
    unsafe { drain_and_detach_current() };

    // Start by locking this thread, and setting the flag which indicates that it
    // can no longer be the owner of any OwnedWaitQueues in the system.  This will
    // ensure that the OWQ code no longer allows the thread to become the owner of
    // any queues.
    //
    let aapd = AnnotatedAutoPreemptDisabler::new();
    let _irqd = crate::arch_rs::InterruptDisableGuard::new();
    {
        // SAFETY: `current_thread` is the valid, live running thread; `&Thread` is scoped to this
        // block and does not escape to any callback or reschedule.
        let thread_ref: &Thread = unsafe { &*current_thread };
        single_chain_lock_guard_owned!(
            guard,
            thread_ref,
            NO_IRQ_SAVE_OPTION,
            clt_tag!("Thread::Current::Exit deny WQ ownership")
        );
        *guard.proof().can_own_wait_queues_mut() = false;
    }

    // Now that we can no longer own queues, we can disown any queues that we
    // currently happen to own.
    // SAFETY: `current_thread` is the exiting running thread with `can_own_wait_queues == false`
    // and is not blocked in any wait queue; no `ChainLockTransaction` is active.
    unsafe {
        OwnedWaitQueue::disown_all_queues(&*current_thread);
    }

    // Now, to complete the exit operation, we must be holding this thread's lock in
    // addition to the global thread list lock.
    let mut queue_free_dpc = false;
    {
        ksync::lock!(
            let mut list_guard = Thread::get_list_lock().lock_policy::<NoIrqSavePolicy>()
        );
        // SAFETY: Project only `current_thread`'s `lock` field without forming a whole-struct
        // `&Thread` across `call_migrate_fn_locked_ptr`, `try_wake_joiners`, or
        // `scheduler::reschedule_internal`. No `ChainLockProof`, `OwnerGuard`,
        // `OwnedSingleChainLockScope`, or `ThreadLockGuard` for `current_thread` is live, and the
        // returned `&ChainLock` is only passed to `single_chain_lock_guard!` below.
        let lock: &ChainLock = unsafe { (*Thread::lock_ptr(current_thread)).as_chain_lock() };
        single_chain_lock_guard!(
            guard,
            NO_IRQ_SAVE_OPTION,
            lock,
            clt_tag!("Thread::Current::Exit finish in list_guard")
        );

        // enter the dead state and finish any migration.
        scheduler::Scheduler::run_in_locked_current_scheduler(|_sched| {
            // SAFETY: `guard` holds `current_thread`'s lock in the active, finalized
            // `ChainLockTransaction` (`guard.token()`), and the current scheduler's lock is held.
            unsafe {
                let ss = Thread::scheduler_state_raw(current_thread);
                (*ss).state = ThreadStateKind::Death;
            }
        });
        // SAFETY: `guard` holds `current_thread`'s lock exclusively; writing `retcode` via raw
        // field projection forms no `&Thread`.
        unsafe {
            let task_state = &raw const (*current_thread).task_state;
            (*task_state).retcode.get().write(retcode);
        }
        // SAFETY: `current_thread` is a valid, live exiting `Thread`, interrupts are disabled,
        // `guard` holds `current_thread`'s lock, `list_guard` holds `Thread::get_list_lock()`,
        // and no `&Thread` or conflicting reference is live across the callback.
        unsafe { Thread::call_migrate_fn_locked_ptr(current_thread, MigrateStage::Exiting) };

        // if we're detached, then do our teardown here
        // SAFETY: `current_thread` is valid and `flags` is an atomic field. `Relaxed` ordering is
        // sufficient because `THREAD_FLAG_DETACHED` and `THREAD_FLAG_FREE_STRUCT` are synchronized
        // by `current_thread`'s lock, which `guard` holds exclusively.
        let flags = unsafe {
            let flags_ptr = &raw const (*current_thread).flags;
            (*flags_ptr).load()
        };
        if (flags & THREAD_FLAG_DETACHED) != 0 {
            THREAD_DETACHED_EXIT_COUNT.add(1);

            // remove it from global lists and drop the global list lock.
            // SAFETY: `current_thread` is still alive and linked in `THREAD_LIST` (not yet
            // erased, no `SetMigrateFn` can run again), and `list_guard` holds
            // `Thread::get_list_lock()`. The temporary `&Thread` ends before `list_guard` is
            // released or `reschedule_internal` runs.
            unsafe {
                (*current_thread).erase_from_lists_locked(list_guard.as_mut().token_mut());
            }
            list_guard.as_mut().release();

            // Remember to queue a dpc to free the stack and, optionally, the thread
            // structure
            //
            // We are detached and will need to queue a DPC in order to clean up our
            // thread structure and stack after we are gone.  Queueing a DPC will
            // involve signaling the DPC thread, so we (technically) need to drop our
            // thread's lock and end our current chain lock transaction before doing
            // so.
            //
            // Preemption is disabled, interrupts are off, and DPC threads always run
            // on the CPU they were queued from.  Because of this, we can be sure that
            // the DPC thread is not going to preempt us and free our stack out from
            // under us before we manage to complete our final reschedule and context
            // switch.
            //
            // TODO(https://fxbug.dev/584127903): I cannot think of a way where waking up a DPC
            // thread should result in us deadlocking in a lock cycle.  Logically, our
            // current thread is no longer visible to anyone.
            //
            // 1) We are the currently running thread in a scheduler which cannot
            //    currently reschedule (until we drop into our final reschedule).
            // 2) We are not in any wait queues.
            // 3) We have become disconnected from our ThreadDispatcher and all
            //    handles referring to it.
            //
            // Waking the DPC thread would involve holding the DPC thread's lock and
            // its wait queues lock in order to remove the thread from the queue,
            // followed by holding our schedulers lock to insert the DPC thread.
            //
            // In _theory_ it should be OK to use our existing ChainLockTransaction to
            // queue the DPC while holding our thread's lock.  If we can prove that
            // this is safe, it may be a good idea to come back here later and queue
            // the DPC while holding the thread's lock, just to simplify the structure
            // of the code around here.
            // SAFETY: `current_thread` is valid and its stack is not concurrently initialized or
            // torn down while it is running and exiting.
            let has_stack_or_free_struct = unsafe { Thread::stack(current_thread).base() != 0 }
                || (flags & THREAD_FLAG_FREE_STRUCT) != 0;
            if has_stack_or_free_struct {
                queue_free_dpc = true;
            }
        } else {
            // Looks like we didn't need the global list lock after all.  Drop it and
            // signal anyone who is waiting to join us.
            list_guard.as_mut().release();

            // Our thread is both running, and exiting.  It is not a member of any
            // wait queue, and cannot be rescheduled (preemption is disabled).  It
            // should not be possible for it to be involved in any lock cycles, so we
            // are free to keep trying to wake our joiners until we finally succeed.
            //
            // Do not drop our thread's lock here, we *must* hold it until after the
            // final reschedule is complete.  Failure to do this means that a joiner
            // thread might wake up and free our stack out from under us before our
            // final reschedule.
            //
            // TODO(https://fxbug.dev/584127903): `TaskState::try_wake_joiners` may need to lock a
            // wait queue and more than one thread in order to wake the current set of joiners.
            // We have already finalized our transaction at this point, and are still holding
            // a lock.  Bending the rules here requires that we do something we really
            // don't want to be doing, which is to undo the Finalized state of the
            // transaction while we are still holding a lock.
            //
            // It would be *much* cleaner if we didn't have to do this.  We would
            // rather be in a position to drop our thread's lock and allow an
            // unconditional wake of our joiners instead.
            //
            // So, look into introducing a new lock (the thread cleanup spinlock?) which
            // could provide us the protection we would need.  The idea would be:
            //
            // 1) Earlier in this function, obtain this new cleanup lock.
            // 2) When we get to here, drop the thread's lock for the wakeup
            //    operation.
            // 3) Once wakeup is complete, re-obtain the thread's lock.
            // 4) Drop the cleanup lock.
            // 5) Enter the final reschedule.
            //
            // On the joiner/cleanup side of things, the last joiner out of the door
            // would just need to:
            //
            // 1) Obtain the cleanup lock.
            // 2) Obtain the thread's lock.
            // 3) Drop all locks.  We have now synced up with everyone else and should
            //    be free to cleanup the memory now.
            ChainLockTransaction::active_ref(guard.token())
                .restart(clt_tag!("Thread::Current::Exit wake joiners"), guard.token());
            // SAFETY: Project only the `task_state` field without forming a whole-struct
            // `&Thread`; this borrow ends at the close of this `else` block before
            // `scheduler::reschedule_internal` runs.
            let task_state: &TaskState = unsafe {
                let task_state_ptr = &raw const (*current_thread).task_state;
                &*task_state_ptr
            };
            // SAFETY: The active transaction was restarted above (not finalized), preemption is
            // disabled (`aapd.token()`), neither `task_state`'s queue lock nor any joiner's lock
            // is held, and no `&Thread` or lock proof for any joiner is live across this call.
            while !unsafe { task_state.try_wake_joiners(Ok(()), guard.token(), aapd.token()) } {
                core::hint::cold_path();
                // Note, we are still holding the current thread's lock, so we cannot
                // fully relax the active CLT (which would demand that we hold zero
                // locks).  See the note above about potentially finding a way to be
                // able to drop the current thread's lock here.
                libarch::r#yield();
            }
        }

        if !queue_free_dpc {
            // Drop into the final reschedule while still holding our lock.  There
            // should be no coming back from this.  We may have gotten here because we
            // were still joinable, or because we were detached but had a statically
            // allocated stack/thread-struct, but either way, we don't need to drop and
            // re-acquire our thread's lock in order to finish exiting at this point.
            // SAFETY: `current_thread` is the current running thread now in `Death` state, its
            // lock is the sole lock held in the finalized transaction `guard.token()` with no live
            // `&Thread` or `ChainLockProof` (only the projected `&ChainLock` guard), interrupts
            // are disabled (`_irqd`), `list_guard` has been released (`num_spinlocks_held() == 0`),
            // and `reschedule_internal` never returns.
            unsafe {
                scheduler::reschedule_internal(current_thread, guard.token());
            }
            panic!("somehow fell through thread_exit()");
        }
    }

    // It should not be possible to get to this point without needing to drop our
    // locks and queue a DPC to clean ourselves up.
    assert!(queue_free_dpc);
    fn free_dpc_callback(dpc: &Dpc) {
        // SAFETY: Only passed to `Dpc::new` below for the detached exiting `current_thread`
        // (already unlinked from global lists, so nothing else may free it), and invoked by the
        // DPC worker thread on its local copy of `dpc`.
        unsafe { Thread::free_dpc(dpc) };
    }
    let free_dpc = Dpc::new(free_dpc_callback, NonNull::new(current_thread));
    // SAFETY: Preemption is disabled (`aapd`), interrupts are disabled (`_irqd`), and DPC worker
    // threads run on the CPU they were queued from, so `free_dpc` cannot be dequeued before we
    // enter `reschedule_internal` below and never return (keeping `free_dpc` pinned on this stack
    // until the DPC worker copies it out under `DpcLock` and synchronizes on `current_thread`'s
    // lock before freeing the stack).
    let status = unsafe { DpcRunner::enqueue(&free_dpc, QueueType::General) };
    debug_assert!(status.is_ok());

    // Relock our thread one last time before dropping into our final reschedule
    // operation.
    // SAFETY: Project only `current_thread`'s `lock` field without forming a whole-struct
    // `&Thread` across `scheduler::reschedule_internal`. No `ChainLockProof`, `OwnerGuard`,
    // `OwnedSingleChainLockScope`, or `ThreadLockGuard` for `current_thread` is live, and the
    // returned `&ChainLock` is only passed to `single_chain_lock_guard!` below.
    let lock: &ChainLock = unsafe { (*Thread::lock_ptr(current_thread)).as_chain_lock() };
    single_chain_lock_guard!(
        guard,
        NO_IRQ_SAVE_OPTION,
        lock,
        clt_tag!("Thread::Current::Exit final reschedule")
    );
    // SAFETY: `current_thread` is the current running thread in `Death` state, its lock is the
    // sole lock held in the finalized transaction `guard.token()` with no live `&Thread` or
    // `ChainLockProof` (only the projected `&ChainLock` guard), interrupts are disabled (`_irqd`),
    // `num_spinlocks_held() == 0`, and `reschedule_internal` never returns.
    unsafe {
        scheduler::reschedule_internal(current_thread, guard.token());
    }
    panic!("somehow fell through thread_exit()");
}

/// The default trampoline used when running the Thread. This can be
/// replaced by the `alt_trampoline` parameter to `create_etc()`.
///
/// [`create_etc`] and [`revive_idle_power_thread`] install this function directly as the
/// thread's initial PC (`arch_thread_initialize`), so there is no intermediate frame.
///
/// Thread trampolines are always called with:
///
/// 1. The thread's lock held
/// 2. interrupts disabled.
///
/// Implementers of trampolines must always remember to unconditionally release
/// the current thread's lock, and *then* enable interrupts, before jumping to
/// the thread's entry point.
///
/// Sadly, there does not seem to be a good way to statically annotate this.
///
/// # Safety
///
/// Must only be entered as the initial PC of a newly context-switched thread, with interrupts
/// disabled and the `ChainLockTransaction` registered by `Scheduler::reschedule_common` still
/// active and holding both the previous thread's lock and the current thread's lock under its
/// reserved scheduler token.
pub(super) unsafe extern "C" fn rust_thread_trampoline() -> ! {
    // Handle the special case of starting a new thread for the first time,
    // releasing the previous thread's lock as well as the current thread's lock
    // in the process, before restoring interrupts and dropping into the thread's
    // entry point.
    //
    // SAFETY: The caller guarantees this is the initial trampoline entry with interrupts disabled
    // and the `reschedule_common` transaction active holding both locks with the reserved scheduler
    // token.
    unsafe { scheduler::trampoline_lock_handoff() };
    enable_ints();

    // Call into the thread's entry point, and call exit when finished.
    let current = current_get();
    // SAFETY: `current` is the valid, live current thread; projecting the field forms no
    // reference, so no `&Thread` is live across the indirect call, and `entry`/`arg` were written
    // once by `TaskState::init` before this thread was published.
    let (entry, arg) = unsafe {
        let task_state = &raw const (*current).task_state;
        ((*task_state).entry, (*task_state).arg)
    };
    // `CreateEtc` installs this default trampoline only when no `alt_trampoline` is given, and
    // every `CreateEtc` caller that passes a null `entry` supplies an `alt_trampoline`, so `entry`
    // is non-null here; a null `entry` is a caller bug, so panic.
    let entry =
        entry.expect("the default trampoline is only installed for threads created with an entry");
    // TODO(https://fxbug.dev/528405969): Rust has no equivalent of Clang's
    // `[[clang::cfi_unchecked_callee]]`; revisit this indirect call if kernel Rust ever enables
    // KCFI.
    // SAFETY: The caller of `create_etc` / `TaskState::init` guaranteed `entry` and `arg` are
    // valid to invoke on this new thread.
    let ret = unsafe { entry(arg) };
    // SAFETY: `entry` has returned in normal running non-idle thread context with interrupts
    // enabled, blocking permitted, and no locks or `ChainLockTransaction` held. This frame holds
    // no reference to a `DeferredDeleteScope`, and any scope `entry` installed was a lexical guard
    // that it left before returning.
    unsafe { current_exit(ret) }
}
