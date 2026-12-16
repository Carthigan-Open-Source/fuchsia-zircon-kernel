// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::current::current_get;
use super::lifecycle::current_exit;
use super::preempt::PreemptDisabledToken;
use super::{
    RSEQ_BAD_IP, THREAD_RESTRICTED_KICK_COUNT, THREAD_SAMPLING_FAILED, THREAD_SIGNAL_CHECK_RSEQ,
    THREAD_SIGNAL_KILL, THREAD_SIGNAL_POLICY_EXCEPTION, THREAD_SIGNAL_POLICY_KILL,
    THREAD_SIGNAL_RESTRICTED_KICK, THREAD_SIGNAL_SAMPLE_STACK, THREAD_SIGNAL_SUSPEND,
    THREAD_SIGNAL_USER_EXCEPTION, THREAD_SUSPEND_COUNT, Thread, ThreadPtr,
    ZX_ERR_INTERNAL_INTR_KILLED, ZX_ERR_INTERNAL_INTR_RETRY,
};
use crate::arch_rs::enable_ints;
use crate::kconcurrent::{
    Action, ChainLockProof, ChainLockTransaction, ChainLockTransactionToken, ChainLocked, DONE,
    IRQ_SAVE_OPTION, NO_IRQ_SAVE_OPTION, OwnerGuard, PREEMPT_DISABLE_AND_IRQ_SAVE_OPTION,
    TransactionResult, clt_tag, single_chain_lock_guard_owned,
};
use crate::kernel::deferred_deleter::{DeferredDeleteGuard, DeferredDeleteScope, drain_current};
use crate::kernel::owned_wait_queue::OwnedWaitQueue;
use crate::kernel::scheduler;
use crate::kernel::scheduler_state::ThreadStateKind;
use crate::kernel::timer::Timer;
use crate::kernel::types::{cpu_mask_t, cpu_num_t};
use crate::kernel::wait_queue::{Interruptible, ThreadState, WaitQueueBase};
use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::mem::{ManuallyDrop, MaybeUninit};
use core::ptr::NonNull;
use zx_status::Status;
use zx_types::{zx_instant_mono_t, zx_rseq_t};

const LOCAL_TRACE: u32 = 0;

impl Thread {
    /// Records a failed rseq abort-IP update out of line so LLVM does not hoist the kcounter
    /// offset calculation into the signal loop preheader.
    #[cold]
    #[inline(never)]
    fn record_rseq_bad_ip() {
        RSEQ_BAD_IP.add(1);
    }

    /// Checks whether `this` was interrupted inside a restartable sequence and restarts it if so.
    ///
    /// # Safety
    ///
    /// - Interrupts must be disabled (`ints_disabled()`).
    /// - `this` must point to the valid, live current [`Thread`].
    /// - `source` must be a non-[`None`](crate::arch_rs::GeneralRegsSource::None)
    ///   [`GeneralRegsSource`](crate::arch_rs::GeneralRegsSource) supported by the target
    ///   architecture, and `gregs` must point to a valid, properly aligned, mutable
    ///   general-registers frame matching `source` with exclusive access (no live Rust references
    ///   to `*gregs`).
    unsafe fn check_restartable_sequence(
        this: *mut Self,
        source: crate::arch_rs::GeneralRegsSource,
        gregs: *mut c_void,
    ) {
        debug_assert!(crate::arch_rs::ints_disabled());

        // SAFETY: `this` points to the current `Thread`, which has exclusive access to its own
        // `rseq_accessor` while running with interrupts disabled. `&raw const` projects the
        // `rseq_accessor` field place without forming a reference to the whole `Thread`.
        let rseq = unsafe {
            let rseq_cell = &raw const (*this).rseq_accessor;
            &*UnsafeCell::raw_get(rseq_cell)
        };

        // SAFETY: `rseq` is the current thread's `rseq_accessor`, and the caller guarantees
        // `source` and `gregs`.
        unsafe { Self::check_restartable_sequence_with_accessor(rseq, source, gregs) };
    }

    /// Helper for [`Self::check_restartable_sequence`] that accepts `rseq` as a shared reference
    /// parameter so LLVM can apply `noalias` across `barrier_after_copy_to` and avoid reloading
    /// `rseq.object` on every field access.
    ///
    /// # Safety
    ///
    /// Same preconditions on `source` and `gregs` as [`Self::check_restartable_sequence`], with
    /// interrupts disabled.
    #[inline]
    unsafe fn check_restartable_sequence_with_accessor(
        rseq: &crate::page_map::Accessor<'_, zx_rseq_t>,
        source: crate::arch_rs::GeneralRegsSource,
        gregs: *mut c_void,
    ) {
        // Check if the restartable sequence has been removed since the signal was generated.
        //
        // This situation can occur if the thread was processing a `zx_thread_set_rseq` syscall
        // that was going to clear its accessor when it was preempted. When the scheduler resumes
        // the thread, the `rseq_accessor` will be valid, and the scheduler will raise the signal
        // to check the restartable sequence. However, the `zx_thread_set_rseq` syscall will resume
        // and clear the accessor before the signal handler is called, so we need to check if the
        // accessor is still valid.
        if !rseq.is_valid() {
            return;
        }

        // Update the CPU ID in the restartable sequence structure.
        let cpu_id: cpu_num_t = crate::arch_rs::curr_cpu_num();
        crate::page_map::write_field!(*rseq, cpu_id, cpu_id);

        // SAFETY: The caller guarantees `gregs` points to a valid register frame matching
        // `source`.
        let ip: usize =
            unsafe { crate::arch_rs::get_instruction_pointer(source, gregs.cast_const()) };

        let start_ip: usize = crate::page_map::read_field!(*rseq, start_ip) as usize;
        let post_commit_offset: usize =
            crate::page_map::read_field!(*rseq, post_commit_offset) as usize;

        if ip.wrapping_sub(start_ip) >= post_commit_offset {
            // The restartable sequence has completed.
            return;
        }

        // The restartable sequence was interrupted. Restart it.
        core::hint::cold_path();
        let abort_ip: usize = crate::page_map::read_field!(*rseq, abort_ip) as usize;

        // SAFETY: The caller guarantees `gregs` points to a valid mutable register frame matching
        // `source` with exclusive access and a non-`None` `source`.
        let status =
            unsafe { crate::arch_rs::set_return_instruction_pointer(source, gregs, abort_ip) };
        if status.is_err() {
            core::hint::cold_path();
            // TODO(https://fxbug.dev/449980934): Decide what we should do if we cannot set the
            // instruction pointer. Perhaps raise a policy exception?
            Self::record_rseq_bad_ip();
        }
    }
}

/// Operation selector for [`ThreadPtr::suspend_or_kill_internal`].
#[derive(Clone, Copy, PartialEq, Eq)]
enum SuspendOrKillOp {
    Suspend,
    Kill,
}

impl ThreadPtr {
    /// Suspends or kills an initialized/ready/running thread.
    ///
    /// Returns `Ok(())` on success, or `Err(Status::BAD_STATE)` if the thread is dead.
    ///
    /// # Safety
    ///
    /// - The caller must ensure `self` points to a valid, live non-idle [`Thread`].
    /// - Neither `self`'s lock nor an active `ChainLockTransaction` may be held on the current CPU
    ///   (`TA_EXCL(chainlock_transaction_token, get_lock())`).
    unsafe fn suspend_or_kill_internal(self, op: SuspendOrKillOp) -> Result<(), Status> {
        // SAFETY: The caller guarantees `self` points to a valid, live `Thread`.
        unsafe {
            Thread::assert_canary_ptr(self.as_raw());
            debug_assert!(!Thread::is_idle_ptr(self.as_raw()));
        }

        let suspend_op = op == SuspendOrKillOp::Suspend;
        let wakeup_status =
            if suspend_op { ZX_ERR_INTERNAL_INTR_RETRY } else { ZX_ERR_INTERNAL_INTR_KILLED };
        let set_signals = |this: &Thread| {
            if suspend_op {
                this.set_signals(THREAD_SIGNAL_SUSPEND);
                THREAD_SUSPEND_COUNT.add(1);
            } else {
                this.set_signals(THREAD_SIGNAL_KILL);
            }
        };

        enum LockedAction {
            Return(Result<(), Status>),
            Backoff,
            Unblock,
            Ipi(cpu_mask_t),
            UnblockFromWaitQueue(NonNull<WaitQueueBase>),
            Unsleep,
        }

        // Disable preemption to defer rescheduling until the transaction is completed.
        let do_transaction =
            |token: &ChainLockTransactionToken| -> TransactionResult<Result<(), Status>> {
                // SAFETY: `PREEMPT_DISABLE_AND_IRQ_SAVE_OPTION` disables preemption for the
                // duration of this transaction.
                let preempt_disabled = unsafe { PreemptDisabledToken::new() };
                let action = {
                    // SAFETY: The caller guarantees `self` points to a valid, live `Thread`.
                    // `this` and `thread_guard` are scoped to this block so no `&Thread` or guard
                    // remains live across the lock release or unblock operations below.
                    let this = unsafe { self.as_ref() };
                    let mut thread_guard = OwnerGuard::new(this, token);
                    let cur_state = thread_guard.proof().state();

                    // If this is a kill operation, and we are killing ourself, just set our
                    // signal bits and get out.  We will process the pending signal (eventually)
                    // as we unwind.
                    if !suspend_op && core::ptr::eq(this, current_get()) {
                        debug_assert!(cur_state == ThreadStateKind::Running);
                        ChainLockTransaction::finalize(token);
                        set_signals(this);
                        let _ = thread_guard.into_unguarded();
                        LockedAction::Return(Ok(()))
                    }
                    // If the thread is in the DEATH state, it cannot be suspended.  Do not set
                    // any signals, or increment any kcounters on our way out.
                    else if cur_state == ThreadStateKind::Death {
                        core::hint::cold_path();
                        ChainLockTransaction::finalize(token);
                        let _ = thread_guard.into_unguarded();
                        LockedAction::Return(Err(Status::BAD_STATE))
                    } else {
                        // If the thread is sleeping, or it is blocked, then we can only wake it up
                        // for the kill or suspend operation if it is currently interruptible.
                        // Check this; if the thread is not interruptible, simply set the signals
                        // and get out. Someday, when the thread finally unblocks, it can deal with
                        // the signals.
                        let is_blocked = cur_state == ThreadStateKind::Blocked
                            || cur_state == ThreadStateKind::BlockedReadLock;
                        if (is_blocked || cur_state == ThreadStateKind::Sleeping) && {
                            let proof = thread_guard.proof();
                            proof.wait_queue_state().interruptible(proof.token())
                                == Interruptible::No
                        } {
                            ChainLockTransaction::finalize(token);
                            set_signals(this);
                            let _ = thread_guard.into_unguarded();
                            LockedAction::Return(Ok(()))
                        }
                        // Unblocking a thread who is blocked in a wait queue requires that we hold
                        // the entire PI chain starting from the thread before proceeding.
                        // Attempting to obtain this chain of locks might result in a conflict which
                        // requires us to back off, releasing all locks (including the initial
                        // thread's) before trying again.
                        else if is_blocked
                            // SAFETY: The transaction is not yet finalized and no downstream locks
                            // in `this`'s PI chain are held yet; if `Ok` is returned,
                            // `WaitQueueBase::unblock_thread` below unlocks all downstream locks.
                            && unsafe {
                                OwnedWaitQueue::lock_pi_chain_from_thread(
                                    &mut thread_guard.proof(),
                                    token,
                                )
                            } == crate::kconcurrent::ChainLockResult::Backoff
                        {
                            let _ = thread_guard.into_unguarded();
                            LockedAction::Backoff
                        } else {
                            // OK, we have now obtained all of our locks and are committed to the
                            // operation.  We can go ahead and set our signal state and increment
                            // our kcounters now.
                            ChainLockTransaction::finalize(token);
                            set_signals(this);

                            let action = match cur_state {
                                ThreadStateKind::Initial => {
                                    // TODO(johngro); Figure out what to do about this.  The
                                    // original versions of suspend and kill seem to disagree about
                                    // whether or not it is safe to be suspending or killing a
                                    // thread at this point.  The original suspend had the comment
                                    // below, indicating that it should be OK to unblock the thread.
                                    // The Kill code, however, had this comment:
                                    //
                                    // ```
                                    // thread hasn't been started yet.
                                    // not really safe to wake it up, since it's only in this state
                                    // because it's under construction by the creator thread.
                                    // ```
                                    //
                                    // indicating that the thread was not yet safe to wake.  It
                                    // really feels like this should be an ASSERT (people should not
                                    // be suspending/killing threads in the initial state), or it
                                    // should just leave the thread as is.  The signal is set, and
                                    // will be handled when the thread ends up running for the first
                                    // time.

                                    // Thread hasn't been started yet, add it to the run queue to
                                    // transition properly through the INITIAL -> READY state
                                    // machine first, then it will see the signal and go to SUSPEND
                                    // before running user code.
                                    //
                                    // Though the state here is still INITIAL, the higher-level code
                                    // has already executed ThreadDispatcher::start() so all the
                                    // userspace entry data has been initialized and will be ready
                                    // to go as soon as the thread is unsuspended.
                                    LockedAction::Unblock
                                }
                                ThreadStateKind::Ready => {
                                    // thread is ready to run and not blocked or suspended.
                                    // will wake up and deal with the signal soon.
                                    LockedAction::Return(Ok(()))
                                }
                                ThreadStateKind::Running => {
                                    // thread is running (on another cpu)
                                    // The following call is not essential.  It just makes the
                                    // thread suspension/kill happen sooner rather than at the next
                                    // timer interrupt or syscall.
                                    let curr_cpu =
                                        thread_guard.proof().scheduler_state().curr_cpu();
                                    LockedAction::Ipi(crate::kernel::types::cpu_num_to_mask(
                                        curr_cpu,
                                    ))
                                }
                                ThreadStateKind::Blocked | ThreadStateKind::BlockedReadLock => {
                                    // thread is blocked on something and marked interruptible.  We
                                    // are holding the entire PI chain at this point, and calling
                                    // unblock_thread on our blocking wait queue will release the
                                    // entire PI chain for us as part of the unblock operation.
                                    let proof = thread_guard.proof();
                                    let wq = proof
                                        .wait_queue_state()
                                        .blocking_wait_queue(proof.token())
                                        .unwrap();
                                    LockedAction::UnblockFromWaitQueue(wq)
                                }
                                ThreadStateKind::Sleeping => {
                                    // thread is sleeping and interruptible
                                    LockedAction::Unsleep
                                }
                                ThreadStateKind::Suspended => {
                                    // If this is a kill operation, and the thread is suspended,
                                    // resume it so it can get the kill signal.  Otherwise, do
                                    // nothing.  The thread was already suspended, and it still is.
                                    if !suspend_op {
                                        LockedAction::Unblock
                                    } else {
                                        LockedAction::Return(Ok(()))
                                    }
                                }
                                ThreadStateKind::Death => {
                                    core::hint::cold_path();
                                    panic!("Unexpected thread state {}", cur_state as u32);
                                }
                            };
                            let _ = thread_guard.into_unguarded();
                            action
                        }
                    }
                };

                match action {
                    LockedAction::Return(_) | LockedAction::Backoff | LockedAction::Ipi(_) => {
                        // SAFETY: `self.as_raw()` is the locked thread (`lock_pi_chain_from_thread`
                        // released any downstream locks on `Backoff`), and `this` and
                        // `thread_guard` ended with the block above, so no guard, proof, or
                        // `&Thread` reference is live across the unlock.
                        unsafe {
                            (*Thread::lock_ptr(self.as_raw())).as_chain_lock().release(token)
                        };
                        match action {
                            LockedAction::Return(res) => TransactionResult::Value(res),
                            LockedAction::Backoff => {
                                core::hint::cold_path();
                                Action::Backoff.into()
                            }
                            LockedAction::Ipi(mask) => {
                                crate::kernel::mp::interrupt(
                                    crate::kernel::mp::MpIpiTarget::Mask,
                                    mask,
                                );
                                TransactionResult::Value(Ok(()))
                            }
                            _ => unreachable!(),
                        }
                    }
                    LockedAction::Unblock => {
                        // SAFETY: `self` is a live, non-idle thread in `Initial` or `Suspended`
                        // whose lock is held as the sole lock in the finalized transaction `token`
                        // with no conflicting reference, guard, or proof live; interrupts and local
                        // preemption are disabled by `PREEMPT_DISABLE_AND_IRQ_SAVE_OPTION`.
                        unsafe { scheduler::unblock(self, token) };
                        TransactionResult::Value(Ok(()))
                    }
                    LockedAction::UnblockFromWaitQueue(wq) => {
                        // SAFETY: `self` is a live, non-idle thread blocked in `wq`, the
                        // transaction is finalized with `self` and its entire downstream PI chain
                        // (including `wq`) locked, no conflicting reference, guard, or proof is
                        // live, and interrupts and preemption are disabled by
                        // `PREEMPT_DISABLE_AND_IRQ_SAVE_OPTION`.
                        let _ = unsafe {
                            WaitQueueBase::unblock_thread(
                                wq,
                                self,
                                Err(wakeup_status),
                                token,
                                &preempt_disabled,
                            )
                        };
                        TransactionResult::Value(Ok(()))
                    }
                    LockedAction::Unsleep => {
                        // SAFETY: `self` is a live, non-idle sleeping thread not in any run queue
                        // or wait queue, its lock is held as the sole lock in the finalized
                        // transaction `token` with no conflicting reference, guard, or proof live,
                        // and interrupts and preemption are disabled by
                        // `PREEMPT_DISABLE_AND_IRQ_SAVE_OPTION`.
                        unsafe { ThreadState::unsleep(self, Err(wakeup_status), token) };
                        TransactionResult::Value(Ok(()))
                    }
                }
            };

        ChainLockTransaction::until_done(
            PREEMPT_DISABLE_AND_IRQ_SAVE_OPTION,
            clt_tag!("Thread::SuspendOrKillInternal"),
            do_transaction,
        )
    }

    /// Delivers a kill signal to a thread.
    ///
    /// # Safety
    ///
    /// - The caller must ensure `self` points to a valid, live non-idle [`Thread`] (`!is_idle()`).
    /// - Neither `self`'s lock nor an active `ChainLockTransaction` may be held on the current CPU
    ///   (`TA_EXCL(chainlock_transaction_token, get_lock())`).
    #[inline]
    pub unsafe fn kill(self) {
        // Ignore the result here; the target thread may already be entering the
        // `ThreadStateKind::Death` state (if it is racing with us, and calling `current_exit`),
        // in which case, mission accomplished.
        //
        // SAFETY: Forwarded from the caller.
        let _ = unsafe { self.suspend_or_kill_internal(SuspendOrKillOp::Kill) };
    }

    /// Suspends an initialized/ready/running thread.
    ///
    /// Returns `Ok(())` on success, `Err(Status::BAD_STATE)` if the thread is dead.
    ///
    /// # Safety
    ///
    /// - The caller must ensure `self` points to a valid, live non-idle [`Thread`] (`!is_idle()`).
    /// - Neither `self`'s lock nor an active `ChainLockTransaction` may be held on the current CPU
    ///   (`TA_EXCL(chainlock_transaction_token, get_lock())`).
    #[inline]
    pub unsafe fn suspend(self) -> Result<(), Status> {
        // SAFETY: Forwarded from the caller.
        unsafe { self.suspend_or_kill_internal(SuspendOrKillOp::Suspend) }
    }

    /// Kicks the thread out of restricted mode into normal mode if it is currently in restricted
    /// mode, or remembers the kick state for the next attempt to enter restricted mode.
    ///
    /// # Safety
    ///
    /// - The caller must ensure `self` points to a valid, live non-idle [`Thread`] (`!is_idle()`).
    /// - Neither `self`'s lock nor an active `ChainLockTransaction` may be held on the current CPU
    ///   (`TA_EXCL(chainlock_transaction_token, get_lock())`).
    pub unsafe fn restricted_kick(self) -> Result<(), Status> {
        debug::ltrace_entry!();
        // SAFETY: The caller guarantees `self.as_raw()` points to a valid, live kernel thread.
        unsafe {
            Thread::assert_canary_ptr(self.as_raw());
            debug_assert!(!Thread::is_idle_ptr(self.as_raw()));
        }

        let kicking_myself = core::ptr::eq(current_get(), self.as_raw());

        // Hold the thread's lock while we examine its state and figure out what to
        // do.
        let mut ipi_mask: cpu_mask_t = 0;
        let status = ChainLockTransaction::until_done(
            IRQ_SAVE_OPTION,
            clt_tag!("Thread::RestrictedKick"),
            |token| -> TransactionResult<Result<(), Status>> {
                let res = {
                    // SAFETY: The caller guarantees `self` points to a valid, live `Thread`.
                    // `this` and `guard` are scoped to this block so no `&Thread` is live across
                    // the lock release below.
                    let this = unsafe { self.as_ref() };
                    let mut guard = OwnerGuard::new(this, token);
                    ChainLockTransaction::finalize(token);

                    let cur_state = guard.proof().state();
                    if cur_state == ThreadStateKind::Death {
                        core::hint::cold_path();
                        let _ = guard.into_unguarded();
                        Err(Status::BAD_STATE)
                    } else {
                        this.set_signals(THREAD_SIGNAL_RESTRICTED_KICK);

                        if cur_state == ThreadStateKind::Running && !kicking_myself {
                            // thread is running (on another cpu)
                            // Send an IPI after dropping this thread's lock to make sure that the
                            // thread processes the new signals. If the thread executes a regular
                            // syscall or is rescheduled the signals will also be processed then,
                            // but there's no upper bound on how long that could take.
                            //
                            // TODO(johngro) - what about a thread which is in a transient state
                            // (active migration or being stolen).  Should we skip the IPI and just
                            // make sure to force the scheduler to always re-evaluate pending
                            // signals after exiting a transient state?
                            ipi_mask = crate::kernel::types::cpu_num_to_mask(
                                guard.proof().scheduler_state().curr_cpu(),
                            );
                        }
                        let _ = guard.into_unguarded();
                        Ok(())
                    }
                };
                // SAFETY: `self.as_raw()` is the locked thread and `this` and `guard` ended with
                // the block above, so no guard, proof, or `&Thread` reference is live across the
                // unlock.
                unsafe { (*Thread::lock_ptr(self.as_raw())).as_chain_lock().release(token) };
                TransactionResult::Value(res)
            },
        );
        status?;

        if ipi_mask != 0 {
            crate::kernel::mp::interrupt(crate::kernel::mp::MpIpiTarget::Mask, ipi_mask);
        }

        THREAD_RESTRICTED_KICK_COUNT.add(1);
        Ok(())
    }

    /// Sets or clears the restartable sequence (rseq) accessor for this thread.
    ///
    /// When installing a valid accessor, this also raises `THREAD_SIGNAL_CHECK_RSEQ` so the
    /// `cpu_id` field is written before returning to user mode.
    ///
    /// Because dropping the previous accessor may destroy its mapping when releasing the last
    /// reference, this may only be called from thread context where acquiring VM locks is safe.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `self` points to a valid, live `Thread`, that this is called
    /// from thread context where acquiring VM locks is permitted, and that `self` is the currently
    /// executing thread (or that exclusive access to `self`'s `rseq_accessor_` is otherwise
    /// guaranteed).
    #[inline]
    pub unsafe fn set_rseq_accessor(self, accessor: crate::page_map::Accessor<'static, zx_rseq_t>) {
        let raw = self.as_raw();
        let is_valid = accessor.is_valid();
        // Disable interrupts across the `core::ptr::replace` so a timer preemption cannot enter
        // `Scheduler::context_switch` -> `signal_check_restartable_sequence_if_needed()` and form
        // `&Accessor` while `replace` holds `&mut Accessor` on the same slot. The guard is dropped
        // before `drop(old)` so the old accessor's `page_map::Entry` reference is released with
        // interrupts enabled in thread context.
        let old = {
            let _irq_guard = crate::arch_rs::InterruptDisableGuard::new();
            // SAFETY: Caller guarantees `self` points to a valid, live `Thread` with exclusive
            // access to `rseq_accessor` in thread context, and interrupts are disabled above.
            unsafe {
                let rseq_cell = &raw const (*raw).rseq_accessor;
                let slot = UnsafeCell::raw_get(rseq_cell);
                let old = core::ptr::replace(slot, ManuallyDrop::new(accessor));
                if is_valid {
                    // Set the thread signal to ensure we write out the cpu_id field before
                    // returning to user mode.
                    Thread::set_signals_ptr(raw, THREAD_SIGNAL_CHECK_RSEQ);
                }
                old
            }
        };
        drop(ManuallyDrop::into_inner(old));
    }

    /// Raises the thread signal to check the restartable sequence before returning to usermode if
    /// an rseq accessor is registered.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `self` points to a valid, live `Thread`, and that `self` is the
    /// currently executing thread (or that exclusive access to `self`'s `rseq_accessor_` is
    /// otherwise guaranteed, as during a scheduler context switch to `self`).
    #[inline]
    pub unsafe fn signal_check_restartable_sequence_if_needed(self) {
        // SAFETY: Caller guarantees `self` points to a valid, live `Thread` with exclusive access
        // to `rseq_accessor`.
        unsafe {
            let rseq_cell = &raw const (*self.as_raw()).rseq_accessor;
            let rseq = &*UnsafeCell::raw_get(rseq_cell);
            if !rseq.is_valid() {
                return;
            }
            core::hint::cold_path();
            Thread::set_signals_ptr(self.as_raw(), THREAD_SIGNAL_CHECK_RSEQ);
        }
    }
}

/// Marks the current thread for termination. The thread will actually terminate when the kernel
/// stack unwinds.
///
/// # Safety
///
/// - The calling CPU's current `Thread` pointer must be initialized (after `ConstructFirstThread`)
///   and point to a valid, live non-idle [`Thread`].
/// - Neither the current thread's lock nor an active `ChainLockTransaction` may be held on the
///   calling CPU (`TA_EXCL(chainlock_transaction_token, current_thread->get_lock())`).
pub unsafe fn current_kill() {
    // SAFETY: Caller guarantees `current_get()` points to a valid, live non-idle current `Thread`.
    let current = unsafe { &*current_get() };
    current.assert_canary();
    debug_assert!(!current.is_idle());
    crate::kconcurrent::single_chain_lock_guard_owned!(
        guard,
        current,
        IRQ_SAVE_OPTION,
        clt_tag!("Thread::Current::Kill")
    );
    debug_assert!(guard.proof().state() == ThreadStateKind::Running);
    current.set_signals(THREAD_SIGNAL_KILL);
}

/// Outcome returned by [`current_do_suspend`] and [`current_suspend_if_pending`].
#[must_use]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SuspendOutcome {
    /// No suspend was pending, or all suspend tokens were closed and the thread may continue
    /// running.
    Resumed,
    /// `THREAD_SIGNAL_KILL` was observed; the caller must unwind and exit without resuming.
    Killed,
}

/// Finish suspending the current thread.
///
/// Returns [`SuspendOutcome::Killed`] if `THREAD_SIGNAL_KILL` was observed so the caller can
/// unwind and exit without resuming, or [`SuspendOutcome::Resumed`] if the thread resumed
/// normally.
///
/// # Safety
///
/// The caller must ensure that:
/// - The calling CPU's current `Thread` pointer is initialized and points to a valid, running
///   non-idle thread.
/// - Interrupts are enabled (`!ints_disabled()`), blocking is permitted (`!blocking_disallowed()`),
///   and no spinlocks are held (`num_spinlocks_held() == 0`).
/// - Neither the current thread's lock nor an active `ChainLockTransaction` is held on the
///   current CPU (`TA_EXCL(chainlock_transaction_token, current_thread->get_lock())`).
/// - No lock conflicting with queued deferred object destructors is held, and no Rust reference
///   (`&` or `&mut`) aliases any active [`DeferredDeleteScope`] on the calling thread.
unsafe fn current_do_suspend() -> SuspendOutcome {
    let current_thread = current_get();

    // SAFETY: `current_thread` is a valid, live `Thread`, and its `user_thread_` `RefPtr` (if any)
    // is immutable while `current_thread` is running and keeps the `ThreadDispatcher` alive.
    let user_thread = unsafe { Thread::user_thread_ptr(current_thread).as_ref() };

    // Note: After calling `suspending()`, we must not return without `try_resuming()` succeeding
    // (or `THREAD_SIGNAL_KILL` being observed). Those callbacks act as barriers which control when
    // it is safe for `zx_thread_read_state()`/`zx_thread_write_state()` to access the userland
    // register state kept by `Thread`.
    if let Some(user_thread) = user_thread {
        debug_assert!(!crate::arch_rs::ints_disabled());
        user_thread.suspending();
    }

    // Loop here rather than returning when `try_resuming()` sees `suspend_count > 0`: returning
    // would immediately restore user state while `Lifecycle::Suspended` is still active (and if
    // that new token concurrently closed and cleared `THREAD_SIGNAL_SUSPEND`, the caller would not
    // re-enter here, leaving `Lifecycle::Suspended` stuck).
    loop {
        // The thread may stay suspended indefinitely, so destroy anything queued for deferred
        // destruction so far (for example by `suspending()`) rather than holding it, and the side
        // effects of its destructor, until the thread is resumed.
        // SAFETY: Caller guarantees an initialized running `Thread` in blockable thread context
        // (`!blocking_disallowed()`) with interrupts enabled, no spinlocks, thread lock,
        // `ChainLockTransaction`, or locks conflicting with queued object destructors held, and no
        // aliasing Rust reference to any active `DeferredDeleteScope`.
        unsafe { drain_current() };

        let mut do_exit = false;
        {
            // Hold the thread's lock while we set up the suspend operation.
            ChainLockTransaction::until_done(
                IRQ_SAVE_OPTION,
                clt_tag!("Thread::Current::DoSuspend"),
                |token| {
                    let should_suspend = {
                        // SAFETY: `current_thread` is the valid, live current thread. `current` and
                        // `guard` are scoped to this block so neither a `&Thread` nor an
                        // `OwnerGuard` is held across `scheduler::reschedule_internal` (which drops
                        // and re-acquires `current_thread`'s lock while suspended).
                        let current: &Thread = unsafe { &*current_thread };
                        let mut guard = OwnerGuard::new(current, token);
                        ChainLockTransaction::finalize(token);
                        let mut proof = guard.proof();

                        // Load `signals` once under the thread lock to check kill and suspend
                        // without a second atomic load.
                        let signals = current.signals();

                        // make sure we haven't been killed while the lock was dropped for the user
                        // callback
                        let suspend = if (signals & THREAD_SIGNAL_KILL) != 0 {
                            core::hint::cold_path();
                            // Ensure we don't recurse into thread_exit.
                            debug_assert!(proof.state() != ThreadStateKind::Death);
                            // Exit the thread, but only after we have dropped our locks and
                            // re-enabled IRQs.
                            do_exit = true;
                            false
                        }
                        // Make sure the suspend signal wasn't cleared while we were running the
                        // callback.
                        else if (signals & THREAD_SIGNAL_SUSPEND) != 0 {
                            scheduler::Scheduler::run_in_locked_current_scheduler(|_sched| {
                                proof.set_suspended();
                            });
                            current.clear_signals(THREAD_SIGNAL_SUSPEND);
                            true
                        } else {
                            false
                        };
                        let _ = guard.into_unguarded();
                        suspend
                    };

                    if should_suspend {
                        // directly invoke the context switch, since we've already manipulated
                        // this thread's state. Note that our thread's lock will be dropped and
                        // re-acquired as we block and later become re-scheduled.
                        //
                        // SAFETY: `current_thread` is the valid, running current thread whose state
                        // was set to `Suspended` above, its lock is held as the sole lock in the
                        // finalized transaction `token` with no live `&Thread`, guard, or proof,
                        // interrupts are disabled by `IRQ_SAVE_OPTION`, and the caller guarantees
                        // `num_spinlocks_held() == 0` and `!blocking_disallowed()`.
                        unsafe {
                            scheduler::reschedule_internal(current_thread, token);
                        }

                        // If the thread was killed while we were suspended, we should not allow
                        // it to resume.  We shouldn't call `user_thread.try_resuming()` in this
                        // case, because there might not have been any request to resume the
                        // thread.
                        {
                            // SAFETY: By `scheduler::reschedule_internal`'s postcondition,
                            // `current_thread` is valid and its lock is re-acquired as the sole
                            // lock in `token`.
                            let current: &Thread = unsafe { &*current_thread };
                            current.lock().assert_held(token);
                            // SAFETY: By `scheduler::reschedule_internal`'s postcondition,
                            // `current.lock()` is held under `token` with no conflicting
                            // `ChainLockProof` live.
                            let proof = unsafe { ChainLockProof::assume_held_unchecked(current) };
                            if proof.check_kill_signal() {
                                core::hint::cold_path();
                                // Exit the thread, but only after we have dropped our locks and
                                // re-enabled IRQs.
                                do_exit = true;
                            }
                        }
                    }

                    // SAFETY: `current_thread`'s lock is held under `token` (either from the
                    // initial acquisition or re-acquired by `scheduler::reschedule_internal`), and
                    // no `&Thread`, guard, or proof is live.
                    unsafe { (*Thread::lock_ptr(current_thread)).as_chain_lock().release(token) };
                    DONE
                },
            );
        }

        if do_exit {
            return SuspendOutcome::Killed;
        }

        let Some(user_thread) = user_thread else {
            return SuspendOutcome::Resumed;
        };
        debug_assert!(!crate::arch_rs::ints_disabled());
        if user_thread.try_resuming() {
            return SuspendOutcome::Resumed;
        }
    }
}

/// Suspends the current thread if `THREAD_SIGNAL_SUSPEND` is pending.
///
/// Used by `ExceptionDispatcher::wait_for_handle_close()`, which cannot unwind to
/// [`process_pending_signals`] while waiting on an open exception handle, yet already holds saved
/// user register state under [`super::with_exception_context`]. Keeping the check and
/// `current_do_suspend()` in this module keeps all `THREAD_SIGNAL_SUSPEND` processing and clearing
/// centralized alongside `process_pending_signals()`.
///
/// Returns [`SuspendOutcome::Killed`] if `THREAD_SIGNAL_KILL` was observed so the caller can
/// unwind and exit without resuming, or [`SuspendOutcome::Resumed`] if no suspend was pending or
/// the thread resumed normally.
///
/// # Safety
///
/// The caller must ensure that:
/// - The calling CPU's current `Thread` pointer is initialized and points to a valid, running
///   non-idle thread.
/// - Interrupts are enabled (`!ints_disabled()`), blocking is permitted (`!blocking_disallowed()`),
///   and no spinlocks are held (`num_spinlocks_held() == 0`).
/// - Neither the current thread's lock nor an active `ChainLockTransaction` is held on the
///   current CPU (`TA_EXCL(chainlock_transaction_token, current_thread->get_lock())`).
/// - No lock conflicting with queued deferred object destructors is held, and no Rust reference
///   (`&` or `&mut`) aliases any active [`DeferredDeleteScope`] on the calling thread.
/// - If the current thread is a user thread, its user register state (`suspended_general_regs`
///   and `user_state_saved`) must already be exposed for debuggers.
pub unsafe fn current_suspend_if_pending() -> SuspendOutcome {
    if (current_signals() & THREAD_SIGNAL_SUSPEND) == 0 {
        return SuspendOutcome::Resumed;
    }
    // SAFETY: Forwarded from caller.
    unsafe { current_do_suspend() }
}

/// Request a thread to check if it should sample its backtrace.
///
/// When the thread returns to usermode, it will take a sample of its userstack if sampling is
/// enabled.
///
/// # Safety
///
/// - Interrupts must be disabled (`ints_disabled()`).
/// - The calling CPU must have a valid, initialized current [`Thread`].
/// - This must be called at most once per firing of the current CPU's `sampling_timer` callback.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
pub unsafe extern "C" fn signal_sample_stack(
    _timer: *mut Timer,
    _now: zx_instant_mono_t,
    session_id: *mut c_void,
) {
    // Regardless of if the thread is marked to be sampled or not we'll set the sample_stack thread
    // signal. This reduces the time we spend in the interrupt context and means we don't need to
    // grab a lock here. When we handle the thread signal in `process_pending_signals` we'll check
    // if the thread actually needs to be sampled.
    let current_thread = current_get();
    debug_assert!(!current_thread.is_null() && current_thread.is_aligned());
    // SAFETY: `current_thread` is the valid, live running thread on the current CPU.
    unsafe {
        let sampling_session = &raw const (*current_thread).sampling_session;
        (*sampling_session).store(session_id.addr() as u64);
        Thread::assert_canary_ptr(current_thread);
        Thread::set_signals_ptr(current_thread, THREAD_SIGNAL_SAMPLE_STACK);
    }

    // We set the timer here as opposed to when we handle the THREAD_SIGNAL_SAMPLE_STACK as a thread
    // could be suspended or killed before the sample signal is handled.
    // SAFETY: Interrupts are disabled in timer callback context and this is called once per
    // firing of the current CPU's `sampling_timer` callback.
    unsafe {
        crate::thread_sampler::THREAD_SAMPLER.reschedule_marking();
    }
}

/// Records a failed stack-sampling attempt out of line so LLVM does not hoist the kcounter offset
/// calculation into the signal loop preheader.
#[cold]
#[inline(never)]
fn record_thread_sampling_failed() {
    THREAD_SAMPLING_FAILED.add(1);
}

/// Write the current thread's stack to the assigned sampler buffers.
///
/// # Safety
///
/// - Interrupts must be enabled (`!ints_disabled()`).
/// - `current_thread` must point to the valid, live running [`Thread`] on the current CPU, and
///   `has_user_thread` must accurately reflect
///   `!Thread::user_thread_ptr(current_thread).is_null()`.
/// - `gregs` must point to a valid general-registers frame matching `source` for the duration of
///   this call.
unsafe fn current_do_sample_stack(
    current_thread: *mut Thread,
    has_user_thread: bool,
    source: crate::arch_rs::GeneralRegsSource,
    gregs: *mut c_void,
) {
    debug_assert!(!crate::arch_rs::ints_disabled());
    debug_assert!(core::ptr::eq(current_thread, current_get()));
    debug_assert!(!current_thread.is_null() && current_thread.is_aligned());

    // Make sure the sample signal wasn't cleared while we were running the
    // callback.
    if (current_signals() & THREAD_SIGNAL_SAMPLE_STACK) != 0 {
        // SAFETY: `current_thread` is the valid, live running thread.
        unsafe { Thread::clear_signals_ptr(current_thread, THREAD_SIGNAL_SAMPLE_STACK) };

        if !has_user_thread {
            // There's no user thread to sample, just move on.
            return;
        }

        // If a thread was marked to be sampled but was first suspended, it may now be long after
        // the sampling session has ended. `ThreadSampler::sample_thread` grabs the global state
        // and checks if it's still valid.
        // SAFETY: Interrupts are enabled, `current_thread` is the valid running thread, and
        // `gregs` points to a valid register frame matching `source`.
        let sampler_result = unsafe {
            let sampling_session = &raw const (*current_thread).sampling_session;
            crate::thread_sampler::THREAD_SAMPLER.sample_thread(
                Thread::pid_ptr(current_thread),
                Thread::tid_ptr(current_thread),
                source,
                gregs.cast_const(),
                (*sampling_session).load(),
            )
        };
        if sampler_result.is_err() {
            core::hint::cold_path();
            record_thread_sampling_failed();
        }
    }
}

/// Process any pending thread signals.
///
/// This method may never return if the thread has a pending kill signal.
///
/// Interrupt state - This method modifies interrupt state.  It is critical that this method be
/// called with interrupts disabled to eliminate a "lost wakeup" race condition.  While
/// interrupts must be disabled prior to calling this method, the method may re-enable them during
/// the processing of certain signals.  This method guarantees that if it does return, it will do
/// so with interrupts disabled.
///
/// # Safety
///
/// The caller must ensure that:
/// - The calling CPU's per-CPU state (`%gs.base` on x86-64) is initialized and
///   `ConstructFirstThread` has completed, with the current thread being a live, non-idle
///   [`Thread`] in the `THREAD_RUNNING` state.
/// - Interrupts are disabled on entry (`ints_disabled()`).
/// - `source` is a non-[`None`](crate::arch_rs::GeneralRegsSource::None)
///   [`GeneralRegsSource`](crate::arch_rs::GeneralRegsSource) supported by the target architecture
///   (`Iframe`, or `Syscall` on `x86_64`), and `gregs` is non-null, properly aligned, and points
///   to a valid, initialized, writable architectural register frame matching `source` (`Iframe`
///   for `GeneralRegsSource::Iframe`, `SyscallRegs` for `GeneralRegsSource::Syscall`) on the
///   current thread's kernel stack with no conflicting Rust references (`&` or `&mut`) for the
///   duration of the call (debuggers may inspect or mutate `*gregs` via `suspended_general_regs`
///   while stopped).
/// - Blocking is permitted once interrupts are re-enabled (`!blocking_disallowed()`), and no
///   spinlocks, thread lock, dispatcher locks, lockdep-tracked locks, or active
///   `ChainLockTransaction` are held on the calling CPU.
/// - If the current thread is a user thread, its architectural user-state storage is initialized.
///   `get_restricted_flag()` may only be set on a user thread with a bound `RestrictedState` and
///   exclusive access.
/// - No [`DeferredDeleteScope`] is active on the calling thread. Signal handling installs its own
///   scope around each handler that can drop objects and leaves it before disabling interrupts
///   again, and it can abandon the kernel stack (thread exit, leaving restricted mode) without
///   unwinding to an outer scope.
#[inline(always)]
pub unsafe fn process_pending_signals(
    source: crate::arch_rs::GeneralRegsSource,
    gregs: *mut c_void,
) {
    // Prior to calling this method, interrupts must be disabled.  This method may enable
    // interrupts, but if it does, it will disable them prior to returning.
    //
    // See //zircon/kernel/docs/process_pending_signals.md for the invariants and detailed
    // operation of this function.
    debug_assert!(crate::arch_rs::ints_disabled());
    if current_is_signaled() {
        core::hint::cold_path();
        // SAFETY: Upheld by caller.
        unsafe { process_pending_signals_slow(source, gregs) };
    }
}

/// Out-of-line slow path for [`process_pending_signals`] when at least one signal is pending.
///
/// Kept `#[cold] #[inline(never)]` so trap and IRQ entry frames (which share an 8 KiB stack on
/// `arm64`/`riscv64` and run with SafeStack/ShadowCallStack) stay minimal on the `signals == 0`
/// fast path, and so full-LTO never inlines `process_pending_signals_slow`'s stack frame into
/// top-level exception handlers whose frames remain live across nested IRQs.
///
/// # Safety
///
/// Same requirements as [`process_pending_signals`].
#[cold]
#[inline(never)]
unsafe fn process_pending_signals_slow(
    source: crate::arch_rs::GeneralRegsSource,
    gregs: *mut c_void,
) {
    debug_assert!(crate::arch_rs::ints_disabled());

    let current_thread = current_get();
    debug_assert!(!current_thread.is_null() && current_thread.is_aligned());
    debug_assert!(!gregs.is_null() && (gregs.addr() & 7) == 0);

    // IF we're currently in restricted mode, we may decide to exit to normal mode instead as part
    // of signal processing. Store this information in a local so that we can process all signals
    // before actually exiting.
    let mut exit_to_normal_mode = false;
    let mut sampled_stack = false;
    let mut delete_scope = MaybeUninit::<DeferredDeleteScope>::uninit();

    // It's possible for certain signals to be asserted, processed, and then re-asserted during this
    // method so loop until there are no pending signals.
    let mut signals: u32;
    while {
        signals = current_signals();
        signals != 0
    } {
        // THREAD_SIGNAL_KILL
        //
        // We check this signal first because if asserted, the thread will terminate so there's no
        // point in checking other signals before kill.
        if (signals & THREAD_SIGNAL_KILL) != 0 {
            // We're going to call Exit, which generates a user-visible exception on user threads.
            // If this thread has user mode component, call arch_set_suspended_general_regs() to
            // make the general registers available to a debugger during the exception.
            // SAFETY: `current_thread` is the valid, live running thread.
            if unsafe { !Thread::user_thread_ptr(current_thread).is_null() } {
                // SAFETY: `current_thread` is the valid, live running thread, and `&Thread` is
                // scoped to this non-blocking block with interrupts disabled.
                let thread_ref: &Thread = unsafe { &*current_thread };
                // TODO(https://fxbug.dev/42076855): Do we need to hold the thread's lock here?
                single_chain_lock_guard_owned!(
                    guard,
                    thread_ref,
                    NO_IRQ_SAVE_OPTION,
                    clt_tag!("Thread::Current::ProcessPendingSignals")
                );
                let _proof = guard.proof();
                // SAFETY: `_proof` witnesses `current_thread`'s lock, and `gregs` lives on this
                // thread's stack across `current_exit(0)` below, which never returns (so
                // `reset_suspended_general_regs` is not needed).
                unsafe {
                    crate::arch_rs::ops::set_suspended_general_regs(current_thread, source, gregs);
                }
            }

            // Thread::Current::Exit may only be called with interrupts enabled.  Note, this
            // thread is committed to terminating and will never return so we don't need to worry
            // about disabling interrupts post-Exit.
            enable_ints();
            // No deferred-deletion scope is installed here: `current_exit` installs its own around
            // `exiting_current` and then drains and detaches before terminating.
            // SAFETY: Interrupts were just enabled, blocking is permitted, no locks or
            // transactions are held, and the current thread is a live running non-idle thread. No
            // `DeferredDeleteScope` is active (this function's precondition; every guard over
            // `delete_scope` below is dropped at the end of its block), so none can be aliased.
            unsafe { current_exit(0) };
        }

        // SAFETY: `current_thread` is the valid, live running thread.
        let has_user_thread = unsafe { !Thread::user_thread_ptr(current_thread).is_null() };

        // THREAD_SIGNAL_POLICY_EXCEPTION / THREAD_SIGNAL_USER_EXCEPTION
        //
        if (signals & (THREAD_SIGNAL_POLICY_EXCEPTION | THREAD_SIGNAL_USER_EXCEPTION)) != 0 {
            let is_policy = (signals & THREAD_SIGNAL_POLICY_EXCEPTION) != 0;
            // Soundness upgrade from C++ DEBUG_ASSERT: policy and user exceptions require a user
            // thread.
            assert!(has_user_thread);
            // TODO(https://fxbug.dev/42077109): Consider wrapping this up in a method
            // (e.g. Thread::Current::ClearSignals) and think hard about whether relaxed is
            // sufficient.
            // SAFETY: `current_thread` is the valid, live running thread.
            unsafe {
                Thread::clear_signals_ptr(
                    current_thread,
                    if is_policy {
                        THREAD_SIGNAL_POLICY_EXCEPTION
                    } else {
                        THREAD_SIGNAL_USER_EXCEPTION
                    },
                );
            }

            let (policy_exception_code, policy_exception_data) = {
                // SAFETY: `current_thread` is the valid, live running thread, and `&Thread` is
                // scoped to this non-blocking block with interrupts disabled.
                let thread_ref: &Thread = unsafe { &*current_thread };
                // TODO(https://fxbug.dev/42076855): Do we need to hold the thread's lock here?
                single_chain_lock_guard_owned!(
                    guard,
                    thread_ref,
                    NO_IRQ_SAVE_OPTION,
                    clt_tag!("Thread::Current::ProcessPendingSignals")
                );
                let proof = guard.proof();
                // Policy and user exceptions are user-visible so must make the general register
                // state available to a debugger.
                // SAFETY: `proof` witnesses `current_thread`'s lock, and `gregs` matches `source`
                // and remains valid until `reset_suspended_general_regs` below.
                unsafe {
                    crate::arch_rs::ops::set_suspended_general_regs(current_thread, source, gregs);
                }
                (proof.extra_policy_exception_code(), proof.extra_policy_exception_data())
            };

            // Dispatch with interrupts enabled, but be sure to disable them afterwards.
            enable_ints();
            if is_policy {
                // SAFETY: Interrupts are enabled and the current thread is a user thread with no
                // locks held and `suspended_general_regs` pointing to the valid, writable,
                // unaliased `gregs`.
                let status = unsafe {
                    crate::arch_rs::dispatch_user_policy_exception(
                        policy_exception_code,
                        policy_exception_data,
                    )
                };
                assert!(
                    status.is_ok(),
                    "arch_dispatch_user_policy_exception() failed: status={}",
                    Status::result_into_raw(status)
                );
            } else {
                // SAFETY: `delete_scope` is not currently active, and `_deferred_delete` drops at
                // block exit while interrupts are enabled and no locks are held in blockable thread
                // context.
                let _deferred_delete = unsafe { DeferredDeleteGuard::enter(&mut delete_scope) };
                // SAFETY: `has_user_thread` was asserted above, so
                // `user_thread_ptr(current_thread)` is a valid, live `ThreadDispatcher` for the
                // current running user thread. Interrupts are enabled, blocking is permitted, no
                // locks or `ChainLockTransaction` are held, `suspended_general_regs` points to
                // `gregs`, and `delete_scope` is only reached through `_deferred_delete`'s raw
                // pointer.
                unsafe {
                    (&*Thread::user_thread_ptr(current_thread))
                        .dispatch_user_exception_on_job_debugger();
                }
            }
            crate::arch_rs::disable_ints();

            {
                // SAFETY: `current_thread` is the valid, live running thread, and `&Thread` is
                // scoped to this non-blocking block with interrupts disabled.
                let thread_ref: &Thread = unsafe { &*current_thread };
                // TODO(https://fxbug.dev/42076855): Do we need to hold the thread's lock here?
                single_chain_lock_guard_owned!(
                    guard,
                    thread_ref,
                    NO_IRQ_SAVE_OPTION,
                    clt_tag!("Thread::Current::ProcessPendingSignals")
                );
                let _proof = guard.proof();
                // SAFETY: `_proof` witnesses `current_thread`'s lock.
                unsafe {
                    crate::arch_rs::ops::reset_suspended_general_regs(current_thread);
                }
            }
            // Re-read pending signals from the top of the loop: exception handling may have
            // already processed and cleared `THREAD_SIGNAL_SUSPEND` (or a new kill signal may have
            // arrived).
            continue;
        }

        // THREAD_SIGNAL_POLICY_KILL
        //
        if (signals & THREAD_SIGNAL_POLICY_KILL) != 0 {
            // Soundness upgrade from C++ DEBUG_ASSERT: `ProcessDispatcher::get_current()` requires
            // a user thread.
            assert!(has_user_thread);
            // TODO(https://fxbug.dev/42077109): Consider wrapping this up in a method
            // (e.g. Thread::Current::ClearSignals) and think hard about whether relaxed is
            // sufficient.
            // SAFETY: `current_thread` is the valid, live running thread.
            unsafe { Thread::clear_signals_ptr(current_thread, THREAD_SIGNAL_POLICY_KILL) };

            enable_ints();
            {
                // SAFETY: `delete_scope` is not currently active, and `_deferred_delete` drops at
                // block exit while interrupts are enabled and no locks are held in blockable thread
                // context.
                let _deferred_delete = unsafe { DeferredDeleteGuard::enter(&mut delete_scope) };
                // Kill will begin the sequence, but won't actually terminate the calling thread.
                // Instead, it will raise THREAD_SIGNAL_KILL.  See that the signal was raised.  A
                // subsequent iteration of this loop will process THREAD_SIGNAL_KILL.
                crate::object::ProcessDispatcher::get_current()
                    .kill(zx_types::ZX_TASK_RETCODE_POLICY_KILL);
            }
            debug_assert!((current_signals() & THREAD_SIGNAL_KILL) != 0);
            crate::arch_rs::disable_ints();
        }

        // THREAD_SIGNAL_SUSPEND
        //
        if (signals & THREAD_SIGNAL_SUSPEND) != 0 {
            let saved = if has_user_thread {
                let saved = {
                    // SAFETY: `current_thread` is the valid, live running thread, and `&Thread` is
                    // scoped to this non-blocking block with interrupts disabled.
                    let thread_ref: &Thread = unsafe { &*current_thread };
                    // TODO(https://fxbug.dev/42076855): Do we need to hold the thread's lock here?
                    single_chain_lock_guard_owned!(
                        guard,
                        thread_ref,
                        NO_IRQ_SAVE_OPTION,
                        clt_tag!("Thread::Current::ProcessPendingSignals")
                    );
                    let mut proof = guard.proof();
                    // This thread has been asked to suspend.  When a user thread is suspended,
                    // its full register state (not just the general purpose registers) is
                    // accessible to a debugger.
                    // SAFETY: `proof` witnesses `current_thread`'s lock, and `gregs` matches
                    // `source` and remains valid until `reset_suspended_general_regs` below.
                    unsafe {
                        crate::arch_rs::ops::set_suspended_general_regs(
                            current_thread,
                            source,
                            gregs,
                        );
                    }
                    // SAFETY: Interrupts are disabled, `proof` witnesses `current_thread`'s lock,
                    // and `current_thread` is the running user thread with initialized user-state
                    // storage.
                    unsafe { proof.save_user_state_locked(current_thread) }
                };

                // The enclosing function, is called at the boundary of kernel and user mode (e.g.
                // just before returning from a syscall, timer interrupt, or architectural
                // exception/fault).  We're about the perform a save.  If the save fails (returns
                // false), then we likely have a mismatched save/restore pair, which is a bug.
                debug_assert!(saved);
                saved
            } else {
                // No user mode component so we don't need to save any register state.
                false
            };

            enable_ints();
            let outcome = {
                // SAFETY: `delete_scope` is not currently active, and `_deferred_delete` drops at
                // block exit while interrupts are enabled and no locks are held in blockable
                // thread context.
                let _deferred_delete = unsafe { DeferredDeleteGuard::enter(&mut delete_scope) };
                // SAFETY: Interrupts are enabled and `current_thread` is the running non-idle
                // thread with no locks held, and `delete_scope` is only reached through
                // `_deferred_delete`'s raw pointer.
                unsafe { current_do_suspend() }
            };
            if outcome == SuspendOutcome::Killed {
                // `suspended_general_regs` and saved user state (if `has_user_thread`) are already
                // installed, interrupts are enabled, and `_deferred_delete` has exited its scope.
                // Exit directly rather than tearing down and reinstalling register state or
                // re-reading `signals`.
                // SAFETY: Interrupts are enabled, blocking is permitted, no locks, transactions,
                // or active `DeferredDeleteScope` are held, and the current thread is a live
                // running non-idle thread.
                unsafe { current_exit(0) };
            }
            crate::arch_rs::disable_ints();

            if has_user_thread {
                // SAFETY: `current_thread` is the valid, live running thread, and `&Thread` is
                // scoped to this non-blocking block with interrupts disabled.
                let thread_ref: &Thread = unsafe { &*current_thread };
                // TODO(https://fxbug.dev/42076855): Do we need to hold the thread's lock here?
                single_chain_lock_guard_owned!(
                    guard,
                    thread_ref,
                    NO_IRQ_SAVE_OPTION,
                    clt_tag!("Thread::Current::ProcessPendingSignals")
                );
                let mut proof = guard.proof();
                if saved {
                    // SAFETY: `saved` is true, so the matching `save_user_state_locked` above
                    // saved user state; interrupts are disabled and `proof` witnesses
                    // `current_thread`'s lock.
                    unsafe { proof.restore_user_state_locked(current_thread) };
                }
                // SAFETY: `proof` witnesses `current_thread`'s lock.
                unsafe {
                    crate::arch_rs::ops::reset_suspended_general_regs(current_thread);
                }
            }
        }

        // THREAD_SIGNAL_RESTRICTED_KICK
        //
        if (signals & THREAD_SIGNAL_RESTRICTED_KICK) != 0 {
            // SAFETY: `current_thread` is the valid, live running thread.
            unsafe { Thread::clear_signals_ptr(current_thread, THREAD_SIGNAL_RESTRICTED_KICK) };
            // SAFETY: Per-CPU state is initialized and interrupts are disabled.
            if unsafe { crate::arch_rs::get_restricted_flag() } {
                exit_to_normal_mode = true;
            } else {
                // If we aren't currently in restricted mode, remember that we have a restricted
                // kick pending for the next time we try to enter restricted mode.
                // SAFETY: `current_thread` is the valid, live running thread.
                unsafe { Thread::set_restricted_kick_pending(current_thread, true) };
            }
        }

        // THREAD_SIGNAL_CHECK_RSEQ
        //
        if (signals & THREAD_SIGNAL_CHECK_RSEQ) != 0 {
            // Soundness upgrade from C++ DEBUG_ASSERT: rseq is only valid on user threads.
            assert!(has_user_thread);
            // SAFETY: `current_thread` is the valid, live running thread, interrupts are disabled,
            // and `gregs` matches `source` with exclusive access.
            unsafe {
                Thread::clear_signals_ptr(current_thread, THREAD_SIGNAL_CHECK_RSEQ);
                Thread::check_restartable_sequence(current_thread, source, gregs);
            }
        }

        // THREAD_SIGNAL_SAMPLE_STACK
        //
        if (signals & THREAD_SIGNAL_SAMPLE_STACK) != 0 {
            if !sampled_stack {
                sampled_stack = true;
                // Sampling the user stack may page fault as we try to do usercopies.
                enable_ints();
                {
                    // SAFETY: `delete_scope` is not currently active, and `_deferred_delete` drops
                    // at block exit while interrupts are enabled and no locks are held in blockable
                    // thread context.
                    let _deferred_delete = unsafe { DeferredDeleteGuard::enter(&mut delete_scope) };
                    // SAFETY: Interrupts are enabled, `current_thread` is the running thread,
                    // `has_user_thread` matches `user_thread_ptr`, and `gregs` matches `source`.
                    unsafe {
                        current_do_sample_stack(current_thread, has_user_thread, source, gregs);
                    }
                }
                crate::arch_rs::disable_ints();
            } else {
                // Clear any THREAD_SIGNAL_SAMPLE_STACK re-asserted by the sampling timer while
                // interrupts were enabled. The thread has not executed any new user instructions
                // since `gregs` was captured, and re-sampling the identical register state in a
                // loop can livelock under high-frequency sampling (e.g. in coverage builds).
                // SAFETY: `current_thread` is the valid, live running thread.
                unsafe { Thread::clear_signals_ptr(current_thread, THREAD_SIGNAL_SAMPLE_STACK) };
            }
        }
    }

    // Interrupts must remain disabled for the remainder of this function. If for any reason we need
    // to enable interrupts in handling we have to re-enter the loop above in order to process
    // signals that may have been raised.

    // A policy exception that was delivered after the kick was seen has already left restricted
    // mode: the exception is redirected to normal mode. That can happen when an interrupt raises
    // the exception while interrupts are enabled above. Leaving restricted mode again would
    // overwrite the saved restricted state, so keep the kick for the next time the thread enters
    // restricted mode instead.
    // SAFETY: Per-CPU state is initialized and interrupts are disabled.
    if exit_to_normal_mode && !unsafe { crate::arch_rs::get_restricted_flag() } {
        exit_to_normal_mode = false;
        // SAFETY: `current_thread` is the valid, live running thread.
        unsafe { Thread::set_restricted_kick_pending(current_thread, true) };
    }

    if exit_to_normal_mode {
        match source {
            crate::arch_rs::GeneralRegsSource::Iframe => {
                // SAFETY: `source == Iframe` guarantees `gregs` points to a valid `Iframe`.
                let iframe = unsafe { &*gregs.cast::<crate::arch_rs::Iframe>() };
                // SAFETY: Upholds the `restricted_leave_iframe` preconditions: interrupts are
                // disabled and the current user thread is in restricted mode
                // (`get_restricted_flag()` above) with exclusive access to its bound
                // `RestrictedState`. No `DeferredDeleteScope` is active: none was on entry (this
                // function's precondition) and every guard over `delete_scope` was dropped at the
                // end of its block above.
                unsafe {
                    crate::kernel::restricted::restricted_leave_iframe(
                        iframe,
                        zx_types::ZX_RESTRICTED_REASON_KICK,
                    );
                }
            }
            #[cfg(target_arch = "x86_64")]
            crate::arch_rs::GeneralRegsSource::Syscall => {
                // SAFETY: `source == Syscall` guarantees `gregs` points to a valid `SyscallRegs`.
                let syscall_regs = unsafe { &*gregs.cast::<crate::arch_rs::SyscallRegs>() };
                // SAFETY: Upholds the `restricted_leave_syscall` preconditions: interrupts are
                // disabled and the current user thread is in restricted mode
                // (`get_restricted_flag()` above) with exclusive access to its bound
                // `RestrictedState`. No `DeferredDeleteScope` is active: none was on entry (this
                // function's precondition) and every guard over `delete_scope` was dropped at the
                // end of its block above.
                unsafe {
                    crate::kernel::restricted::restricted_leave_syscall(
                        syscall_regs,
                        zx_types::ZX_RESTRICTED_REASON_KICK,
                    );
                }
            }
            _ => {
                debug_assert!(false, "invalid source {}", source as u32);
            }
        }
    }
}

/// Returns the pending signal bitmask (`THREAD_SIGNAL_*`) for the current thread.
#[inline(always)]
fn current_signals() -> u32 {
    // SAFETY: `current_get()` returns the valid, live current `Thread`.
    unsafe { Thread::signals_ptr(current_get()) }
}

/// Returns `true` if the current thread has been signaled.
#[inline(always)]
pub fn current_is_signaled() -> bool {
    current_signals() != 0
}

/// If a restricted kick is pending on the current thread, clears it and returns `true`.
/// Otherwise returns `false`.
///
/// Must be called with interrupts disabled (semantic correctness requirement to avoid losing a
/// pending kick before entering restricted mode).
///
/// # Safety
///
/// The calling CPU's current `Thread` pointer must have been initialized (i.e., after
/// `ConstructFirstThread` on the calling CPU).
#[inline]
#[must_use]
pub unsafe fn current_check_for_restricted_kick() -> bool {
    debug::ltrace_entry!();
    debug_assert!(crate::arch_rs::ints_disabled());

    let current_thread = current_get();
    // SAFETY: Caller guarantees `current_thread` is a valid pointer to the running thread on the
    // calling CPU.
    if unsafe { Thread::restricted_kick_pending(current_thread) } {
        core::hint::cold_path();
        // SAFETY: Caller guarantees `current_thread` is a valid pointer to the running thread on
        // the calling CPU.
        unsafe { Thread::set_restricted_kick_pending(current_thread, false) };
        return true;
    }

    false
}

/// Signals an exception on the current thread, to be handled when the thread next returns to user
/// mode: when the current syscall exits, or, if this is called from an interrupt, when the
/// interrupt returns.
///
/// Unlike other signals, this is synchronous, in the sense that a thread signals itself. This
/// exists primarily so that we can unwind the stack in order to get the state of userland's
/// callee-saved registers at the point where userland invoked the syscall.
///
/// The lockup detector calls this from the timer interrupt, for
/// `ZX_EXCP_POLICY_CODE_SPIN_DETECTION`. The interrupted thread can be in restricted mode, or in
/// `process_pending_signals` with interrupts enabled, so the signal can be raised while other
/// signals are being processed.
///
/// `policy_exception_code` should be a `ZX_EXCP_POLICY_CODE_*` value.
pub fn signal_policy_exception(policy_exception_code: u32, policy_exception_data: u32) {
    // SAFETY: `current_get()` returns a valid pointer to the running thread on the calling CPU.
    let t: &Thread = unsafe { &*current_get() };
    crate::kconcurrent::single_chain_lock_guard_owned!(
        guard,
        t,
        IRQ_SAVE_OPTION,
        clt_tag!("Thread::Current::SignalPolicyException")
    );
    t.set_signals(THREAD_SIGNAL_POLICY_EXCEPTION);
    let mut proof = guard.proof();
    *proof.extra_policy_exception_code_mut() = policy_exception_code;
    *proof.extra_policy_exception_data_mut() = policy_exception_data;
}

/// Signals that the current process should be killed when the current syscall exits, because a
/// policy with `ZX_POL_ACTION_KILL` was violated.
///
/// Like [`signal_policy_exception`], this is synchronous: the thread signals itself.
pub fn signal_policy_kill() {
    // SAFETY: `current_get()` returns a valid pointer to the running thread on the calling CPU.
    let t: &Thread = unsafe { &*current_get() };
    crate::kconcurrent::single_chain_lock_guard_owned!(
        _guard,
        t,
        IRQ_SAVE_OPTION,
        clt_tag!("Thread::Current::SignalPolicyKill")
    );
    t.set_signals(THREAD_SIGNAL_POLICY_KILL);
}

/// Signals that the current thread has a pending `ZX_EXCP_USER` exception to deliver on syscall
/// exit (once user general-purpose registers are available in `process_pending_signals_slow()`).
pub fn signal_user_exception() {
    // SAFETY: `current_get()` returns a valid pointer to the running thread on the calling CPU.
    let t: &Thread = unsafe { &*current_get() };
    crate::kconcurrent::single_chain_lock_guard_owned!(
        _guard,
        t,
        IRQ_SAVE_OPTION,
        clt_tag!("Thread::Current::SignalUserException")
    );
    t.set_signals(THREAD_SIGNAL_USER_EXCEPTION);
}
