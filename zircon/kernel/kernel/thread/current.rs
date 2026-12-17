// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::{
    MemoryAllocationState, THREAD_SIGNAL_KILL, Thread, ThreadPtr, ThreadStallState,
    ZX_ERR_INTERNAL_INTR_KILLED, ZX_ERR_INTERNAL_INTR_RETRY, active_aspace, in_restricted,
    is_running, memory_stall_state, set_memory_stall_state,
};
use crate::kconcurrent::{
    ChainLock, ChainLockProof, ChainLockTransaction, ChainLockTransactionToken, ChainLocked, DONE,
    IRQ_SAVE_OPTION, OwnerGuard, TransactionResult, clt_tag, single_chain_lock_guard,
};
use crate::kernel::auto_preempt_disabler::AutoPreemptDisabler;
use crate::kernel::deadline::{Deadline, SlackMode, TimerSlack};
use crate::kernel::restricted_state::RestrictedState;
use crate::kernel::scheduler;
use crate::kernel::scheduler_state::ThreadStateKind;
use crate::kernel::timer::{Timer, ZX_CLOCK_MONOTONIC};
use crate::kernel::types::cpu_num_t;
use crate::kernel::wait_queue::{Interruptible, ThreadState};
use crate::platform_rs::timer::{DurationMono, InstantMono, current_mono_time};
use crate::vm::vm_aspace::VmAspace;
use core::ffi::c_void;
use core::marker::PhantomData;
use core::ptr::NonNull;
use core::sync::atomic::Ordering;
use zx_status::Status;
use zx_types::zx_instant_mono_t;

impl Thread {
    /// Handles expiration of a thread sleep timer.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    /// - `timer` is in an active timer callback context.
    /// - `this` points to the valid, live [`Thread`] associated with `timer`, which remains live
    ///   until either `timer.trylock_or_cancel` observes cancellation or [`ThreadState::unsleep`]
    ///   releases `this`'s lock.
    /// - No [`ChainLockTransaction`] is currently active on the current CPU.
    unsafe fn handle_sleep(this: ThreadPtr, timer: &Timer, _now: InstantMono) {
        let try_lock_or_cancel = |lock: &ChainLock| -> bool {
            // SAFETY: Called from `timer`'s timer callback within an active, unfinalized
            // `ChainLockTransaction` that does not yet hold `lock`.
            unsafe { timer.trylock_or_cancel(lock).is_ok() }
        };

        let do_transaction = |token: &ChainLockTransactionToken| -> TransactionResult<()> {
            {
                // SAFETY: The caller guarantees `this` points to a valid, live `Thread` associated
                // with `timer`; the thread cannot exit until either `try_lock_or_cancel` sees the
                // timer was canceled or `ThreadState::unsleep` releases the thread's lock below.
                // `thread` and `thread_guard` are scoped to this block so no `&Thread` remains
                // live across `ThreadState::unsleep`.
                let thread: &Thread = unsafe { this.as_ref() };
                thread.assert_canary();
                // SAFETY: `try_lock_or_cancel` calls `Timer::trylock_or_cancel(lock)` and returns
                // `true` iff `lock` was acquired for the active transaction.
                let Some(mut thread_guard) =
                    (unsafe { OwnerGuard::try_acquire_with(thread, token, try_lock_or_cancel) })
                else {
                    core::hint::cold_path();
                    return DONE.into();
                };

                // We only need to be holding the thread's lock in order "unsleep" it. It is not
                // waiting in a wait queue, so there is no `WaitQueue` lock which needs to be held.
                ChainLockTransaction::finalize(token);

                if thread_guard.proof().state() != ThreadStateKind::Sleeping {
                    core::hint::cold_path();
                    thread_guard.release();
                    return DONE.into();
                }

                let _ = thread_guard.into_unguarded();
            }

            // Unblock the thread, regardless of whether the sleep was interruptible. Note that
            // calling `unsleep` will cause the scheduler to drop the thread's lock for us after it
            // has been successfully assigned to a scheduler instance.
            // SAFETY: `this` is a live, non-idle thread in `ThreadStateKind::Sleeping` (idle
            // threads never sleep), its lock is held by the active, finalized transaction `token`
            // with interrupts disabled by `IRQ_SAVE_OPTION`, no reference, guard, or proof for
            // `this` is live, and `this` is not dereferenced after this call.
            unsafe { ThreadState::unsleep(this, Ok(()), token) };
            DONE.into()
        };
        ChainLockTransaction::until_done(IRQ_SAVE_OPTION, clt_tag!("HandleSleep"), do_transaction);
    }
}

/// RAII helper to enforce that a block of code does not allocate memory.
///
/// See `Thread::Current::memory_allocation_state()`.
pub struct ScopedMemoryAllocationDisabled {
    _not_send_sync: PhantomData<*mut ()>,
}

impl ScopedMemoryAllocationDisabled {
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        // SAFETY: `ScopedMemoryAllocationDisabled` is only constructed on an initialized thread
        // and is `!Send`, so `drop` balances this `disable()` on the same thread.
        unsafe { (*current_memory_allocation_state()).disable() };
        Self { _not_send_sync: PhantomData }
    }
}

impl Drop for ScopedMemoryAllocationDisabled {
    fn drop(&mut self) {
        // SAFETY: Balances the `disable()` call in `ScopedMemoryAllocationDisabled::new` on the
        // same thread.
        unsafe { (*current_memory_allocation_state()).enable() };
    }
}

/// RAII class to mark sections of code as memory stalls.
///
/// Nesting is not allowed. It is a programming error to instantiate this class
/// if there exists another instance on the call stack.
pub struct ScopedMemoryStall {
    // The stall is accounted to the thread that created it, so the guard must not be sent to (and
    // dropped on) another thread.
    _not_send_sync: PhantomData<*mut ()>,
}

impl ScopedMemoryStall {
    /// Marks the current thread as experiencing a memory stall until the guard is dropped.
    pub fn new() -> Self {
        let current_thread = current_get();

        let _preempt_disable = AutoPreemptDisabler::new();

        // SAFETY: `current_thread` is the running thread, so it is alive, and preemption is
        // disabled by `_preempt_disable`, which guards its `memory_stall_state_`.
        let state = unsafe { memory_stall_state(current_thread) };
        if state == ThreadStallState::IgnoredKernelOnly {
            return Self { _not_send_sync: PhantomData };
        }

        debug_assert!(state == ThreadStallState::Progressing);
        // SAFETY: As above, and only the current thread writes its own stall state while
        // preemption is disabled. `current_thread` is running on this CPU, so its `last_cpu` is
        // this CPU's number, as required when entering `ThreadStallState::Stalling`.
        unsafe { set_memory_stall_state(current_thread, ThreadStallState::Stalling) };
        crate::kernel::percpu::PerCpu::get_current().memory_stall_accumulator.update(-1, 1);
        Self { _not_send_sync: PhantomData }
    }
}

impl Drop for ScopedMemoryStall {
    fn drop(&mut self) {
        let current_thread = current_get();

        let _preempt_disable = AutoPreemptDisabler::new();

        // SAFETY: `current_thread` is the running thread, so it is alive, and preemption is
        // disabled by `_preempt_disable`, which guards its `memory_stall_state_`.
        let state = unsafe { memory_stall_state(current_thread) };
        if state == ThreadStallState::IgnoredKernelOnly {
            return;
        }

        debug_assert!(state == ThreadStallState::Stalling);
        // SAFETY: As above, and only the current thread writes its own stall state while
        // preemption is disabled.
        unsafe { set_memory_stall_state(current_thread, ThreadStallState::Progressing) };
        crate::kernel::percpu::PerCpu::get_current().memory_stall_accumulator.update(1, -1);
    }
}

/// RAII helper that installs/removes an exception context and saves/restores user register state.
/// The struct operates on the current thread.
///
/// When a thread takes an exception, this struct is used to make user register state available to
/// debuggers and exception handlers.
///
/// Note, `ScopedThreadExceptionContext` keeps track of whether the state has already been saved so
/// it's safe to nest calls to [`with_exception_context`]:
///
/// ```ignore
/// fn foo() {
///     with_exception_context(context, || {
///         bar();
///     });
/// }
///
/// fn bar() {
///     with_exception_context(context, || {
///         baz();
///     });
/// }
/// ```
///
/// Kept private behind [`with_exception_context`] so safe code cannot call `core::mem::forget` on
/// the guard and leave `Thread::arch().suspended_general_regs` dangling into popped stack memory.
struct ScopedThreadExceptionContext {
    // Safety invariant: points to the valid, currently executing user `Thread` on the calling CPU
    // (`NonNull<Thread>` is `!Send + !Sync`).
    thread: NonNull<Thread>,
    need_to_remove: bool,
    need_to_restore: bool,
}

impl ScopedThreadExceptionContext {
    /// Installs `context` and saves user state on the current thread.
    ///
    /// # Safety
    ///
    /// Same requirements as [`with_exception_context`].
    unsafe fn new(context: &crate::arch_rs::ArchExceptionContext) -> Self {
        // SAFETY: Caller guarantees `current_get()` is a valid, non-null running user `Thread`.
        let thread = unsafe { NonNull::new_unchecked(current_get()) };
        // SAFETY: `thread` is the valid, live current user thread.
        let thread_ref = unsafe { thread.as_ref() };
        let (need_to_remove, need_to_restore) = {
            crate::kconcurrent::single_chain_lock_guard_owned!(
                guard,
                thread_ref,
                IRQ_SAVE_OPTION,
                clt_tag!("ScopedThreadExceptionContext")
            );
            let mut proof = guard.proof();

            // It's possible that the context and state have been installed/saved earlier in the
            // call chain. If so, then it's some other object's responsibility to remove/restore.
            //
            // SAFETY: `thread` is the valid current thread with its lock held, and the caller
            // guarantees `context` (and any non-null `context.frame`) is valid and outlives this
            // guard.
            let need_to_remove =
                unsafe { crate::arch_rs::arch_install_exception_context(thread.as_ptr(), context) };
            // SAFETY: Interrupts are disabled by `IRQ_SAVE_OPTION`, `thread` is the current user
            // thread with initialized user-state storage, and `proof` proves its lock is held.
            let need_to_restore = unsafe { proof.save_user_state_locked(thread.as_ptr()) };
            (need_to_remove, need_to_restore)
        };
        Self { thread, need_to_remove, need_to_restore }
    }
}

impl Drop for ScopedThreadExceptionContext {
    fn drop(&mut self) {
        let thread = self.thread;
        let need_to_restore = self.need_to_restore;
        let need_to_remove = self.need_to_remove;
        // SAFETY: By `self.thread`'s safety invariant, `thread` points to the valid, live current
        // user thread on this CPU.
        let thread_ref = unsafe { thread.as_ref() };
        crate::kconcurrent::single_chain_lock_guard_owned!(
            guard,
            thread_ref,
            IRQ_SAVE_OPTION,
            clt_tag!("~ScopedThreadExceptionContext")
        );
        let mut proof = guard.proof();

        // Did we save the state?  If so, then it's our job to restore it.
        if need_to_restore {
            // SAFETY: Interrupts are disabled by `IRQ_SAVE_OPTION`, and `need_to_restore` is true
            // only when `save_user_state_locked()` in `ScopedThreadExceptionContext::new` saved
            // the user state on `thread`.
            unsafe { proof.restore_user_state_locked(thread.as_ptr()) };
        }
        // Did we install the exception context? If so, then it's our job to remove it.
        if need_to_remove {
            // SAFETY: `need_to_remove` is true only when `arch_install_exception_context` in
            // `ScopedThreadExceptionContext::new` installed the exception context on `thread`.
            unsafe { crate::arch_rs::arch_remove_exception_context(thread.as_ptr()) };
        }
    }
}

/// Installs `context` on the current user thread for the duration of `f`, making its user register
/// state available to debuggers and exception handlers while the thread is in an exception.
///
/// # Safety
///
/// * `current_get()` must point to a valid, initialized running user [`Thread`]
///   (`!user_thread().is_null()`).
/// * `context` must be a valid, initialized `arch_exception_context_t` for the current thread.
/// * If `context.frame` is non-null, it must point to a valid, initialized, writable `iframe_t`
///   that outlives this call with no conflicting Rust references while installed.
/// * Neither the current thread's lock nor an active `ChainLockTransaction` may be held on the
///   current CPU when entering `with_exception_context` or when `f` returns (or unwinds), and `f`
///   must not leave the current thread's saved user state or installed exception context
///   unbalanced when `f` returns (or unwinds).
#[inline]
pub unsafe fn with_exception_context<R>(
    context: &crate::arch_rs::ArchExceptionContext,
    f: impl FnOnce() -> R,
) -> R {
    // SAFETY: Forwarded from the caller of `with_exception_context`.
    let guard = unsafe { ScopedThreadExceptionContext::new(context) };
    let result = f();
    drop(guard);
    result
}

/// Yield the CPU to another thread (`Thread::Current::Yield`).
///
/// This function places the current thread at the end of the run queue and yields the CPU to
/// another waiting thread (if any).
///
/// This function will return at some later time. Possibly immediately if no other threads are
/// waiting to execute.
///
/// # Panics
///
/// Must be called from a non-idle thread context after threading is initialized, with blocking
/// allowed (`!blocking_disallowed()`), no spinlocks held, and no active [`ChainLockTransaction`]
/// on the current CPU.
pub fn r#yield() {
    let current_thread = current_get();

    // SAFETY: `current_thread` is the valid, live thread currently executing on this CPU.
    unsafe { Thread::assert_canary_ptr(current_thread) };
    // This is a safe fn, and both preconditions are decided by the caller, so they are checked in
    // all builds rather than trusted. The spinlock check also covers `queue_lock_`, which is a
    // spinlock and must not be held when entering the scheduler; nothing else enforces that in
    // release builds.
    assert!(
        !crate::arch_rs::blocking_disallowed() && crate::arch_rs::ops::num_spinlocks_held() == 0
    );

    // SAFETY: Project only the `lock` field without forming a whole-struct `&Thread` across the
    // context switch inside `scheduler::yield_thread`.
    let lock: &ChainLock = unsafe { (*Thread::lock_ptr(current_thread)).as_chain_lock() };
    single_chain_lock_guard!(_guard, IRQ_SAVE_OPTION, lock, clt_tag!("Thread::Current::Yield"));
    // SAFETY: `current_thread` is locked by `_guard`.
    debug_assert!(unsafe { is_running(current_thread) });

    crate::kernel::stats::inc_yields();
    // SAFETY: `current_thread` is the running thread on this CPU with its lock held as the only
    // chain lock in the active transaction, interrupts are disabled by `IRQ_SAVE_OPTION`, and no
    // `&Thread` or `&mut Thread` is live across the call. The assert above established that
    // blocking is allowed and that no spinlock, and therefore no `queue_lock_`, is held.
    unsafe { scheduler::yield_thread(current_thread) };
}

/// Preempt the current thread from an interrupt (`Thread::Current::Preempt`).
///
/// This function places the current thread at the head of the run queue and then yields the CPU to
/// another thread.
///
/// # Panics
///
/// Must be called from thread context after threading is initialized, with blocking allowed
/// (`!blocking_disallowed()`) and no active [`ChainLockTransaction`] on the current CPU.
pub fn preempt() {
    let current_thread = current_get();

    // SAFETY: `current_thread` is the valid, live thread currently executing on this CPU.
    unsafe { Thread::assert_canary_ptr(current_thread) };
    debug_assert!(!crate::arch_rs::blocking_disallowed());

    // SAFETY: `current_thread` is valid and `flags` is an atomic field.
    if !unsafe { Thread::is_idle_ptr(current_thread) } {
        // only track when a meaningful preempt happens
        crate::kernel::stats::inc_preempts();
    }

    // SAFETY: `current_thread` was verified above with blocking allowed, and no chain locks are
    // held on the current CPU.
    unsafe { scheduler::preempt(scheduler::PreemptType::Irq) };
}

/// Reevaluate the run queue on the current CPU.
///
/// This function places the current thread at the head of the run queue and then yields the CPU to
/// another thread. Similar to [`preempt`], but intended to be used at non-interrupt context.
///
/// # Panics
///
/// Must be called from thread context after threading is initialized, with blocking allowed
/// (`!blocking_disallowed()`) and no active [`ChainLockTransaction`] on the current CPU.
pub fn reschedule() {
    let current_thread = current_get();

    // SAFETY: `current_thread` is the valid, live thread currently executing on this CPU.
    unsafe { Thread::assert_canary_ptr(current_thread) };
    // This is a safe fn, and whether blocking is allowed here is decided by the caller, so the
    // precondition is checked in all builds rather than trusted.
    assert!(!crate::arch_rs::blocking_disallowed());

    // SAFETY: Project only the `lock` field without forming a whole-struct `&Thread` across the
    // context switch inside `scheduler::reschedule`.
    let lock: &ChainLock = unsafe { (*Thread::lock_ptr(current_thread)).as_chain_lock() };
    single_chain_lock_guard!(
        _guard,
        IRQ_SAVE_OPTION,
        lock,
        clt_tag!("Thread::Current::Reschedule")
    );

    // SAFETY: `current_thread` is locked by `_guard`.
    debug_assert!(unsafe { is_running(current_thread) });
    // SAFETY: `current_thread` is the running thread on this CPU with its lock held as the only
    // chain lock in the active transaction, interrupts are disabled by `IRQ_SAVE_OPTION`, and no
    // `&Thread` or `&mut Thread` is live across the call. Blocking is allowed per the assert
    // above.
    unsafe { scheduler::reschedule(current_thread) };
}

/// Timer callback to wake up a sleeping thread.
///
/// # Safety
///
/// `timer` must point to a valid [`Timer`] in an active timer callback context, `arg` must be a
/// non-null pointer to the valid, live [`Thread`] associated with `timer` (which remains live
/// until either `timer.trylock_or_cancel` observes cancellation or [`ThreadState::unsleep`]
/// releases its lock), and no [`ChainLockTransaction`] may be active on the current CPU.
unsafe extern "C" fn sleep_handler(timer: *mut Timer, now: zx_instant_mono_t, arg: *mut c_void) {
    debug_assert!(!timer.is_null());
    debug_assert!(!arg.is_null());
    // SAFETY: The caller guarantees `timer` points to a valid `Timer` in an active timer
    // callback, and all mutable `Timer` state uses interior mutability.
    let timer = unsafe { &*timer };
    // SAFETY: The caller guarantees `arg` is a non-null pointer to a valid, live `Thread`.
    let t = unsafe { ThreadPtr::from_raw(arg.cast::<Thread>()).unwrap_unchecked() };
    // SAFETY: Forwarded from the timer callback preconditions.
    unsafe { Thread::handle_sleep(t, timer, InstantMono(now)) };
}

pub(super) const MIN_SLEEP_SLACK: DurationMono = DurationMono::from_micros(1);
pub(super) const MAX_SLEEP_SLACK: DurationMono = DurationMono::from_seconds(1);
const DIV_SLEEP_SLACK: i64 = 10;

/// Computes the amount of slack the `thread_sleep` timer will use.
pub(super) fn sleep_slack(deadline: InstantMono, now: InstantMono) -> DurationMono {
    if deadline < now {
        return MIN_SLEEP_SLACK;
    }
    let slack = DurationMono((deadline - now).0 / DIV_SLEEP_SLACK);
    MIN_SLEEP_SLACK.max(slack.min(MAX_SLEEP_SLACK))
}

/// Put thread to sleep; deadline specified in ns.
///
/// This function puts the current thread to sleep until the specified `deadline` has occurred.
///
/// Note that this function could continue to sleep after the specified deadline if other threads
/// are running. When the deadline occurs, this thread will be placed at the head of the run queue.
///
/// `interruptible` argument allows this routine to return early if the thread was signaled
/// for something (`ZX_ERR_INTERNAL_INTR_RETRY`), or killed (`ZX_ERR_INTERNAL_INTR_KILLED`).
///
/// # Panics
///
/// Must be called from a non-idle thread context after threading is initialized, with blocking
/// allowed (`!blocking_disallowed()`), no spinlocks held, and no active [`ChainLockTransaction`]
/// on the current CPU.
pub fn sleep_etc(
    deadline: &Deadline,
    interruptible: Interruptible,
    now: InstantMono,
) -> Result<(), Status> {
    let current_thread_ptr = current_get();
    // SAFETY: `current_thread_ptr` is the valid, running `Thread` on this CPU and stays alive for
    // the entire duration of `sleep_etc` (the current thread cannot exit while inside `sleep_etc`).
    let current_thread = unsafe { &*current_thread_ptr };

    current_thread.assert_canary();
    debug_assert!(!current_thread.is_idle());
    debug_assert!(!crate::arch_rs::blocking_disallowed());

    // Skip all of the work if the deadline has already passed.
    if deadline.when().0 <= now.0 {
        return Ok(());
    }

    pin_init::stack_pin_init!(let timer = Timer::init(ZX_CLOCK_MONOTONIC));
    let timer = timer.as_ref();
    let final_blocked_status;
    {
        // SAFETY: `current_thread.lock()` is only acquired by `guard` here; no overlapping
        // `OwnerGuard` or `ChainLockProof` for `current_thread` exists on the stack.
        single_chain_lock_guard!(
            guard,
            IRQ_SAVE_OPTION,
            unsafe { current_thread.lock().as_chain_lock() },
            clt_tag!("Thread::Current::SleepEtc")
        );
        let clt_token = guard.token();
        // SAFETY: `guard` just acquired `current_thread.lock()` for the active transaction, and no
        // other guard or proof for `current_thread` is live.
        let mut proof = unsafe { ChainLockProof::assume_held_unchecked(current_thread) };
        debug_assert!(proof.state() == ThreadStateKind::Running);

        // if we've been killed and going in interruptible, abort here
        if interruptible == Interruptible::Yes {
            let signals = current_thread.signals();
            if signals != 0 {
                core::hint::cold_path();
                if signals & THREAD_SIGNAL_KILL != 0 {
                    return Err(ZX_ERR_INTERNAL_INTR_KILLED);
                } else {
                    return Err(ZX_ERR_INTERNAL_INTR_RETRY);
                }
            }
        }

        // set a one shot timer to wake us up and reschedule
        // SAFETY: `sleep_handler` is a valid timer callback for `current_thread_ptr`, `timer` is
        // pinned on the stack, and `timer.cancel()` is called below before `timer` is dropped.
        unsafe {
            timer.set_deadline(deadline, sleep_handler, current_thread_ptr.cast::<c_void>());
        }

        proof.set_sleeping();
        let wq_state = proof.wait_queue_state();
        // SAFETY: `current_thread` is the currently executing thread on this CPU in
        // `ThreadStateKind::Sleeping`, its lock is the only chain lock held by the finalized
        // transaction `clt_token`, and blocking is permitted on the current CPU.
        unsafe { wq_state.block(&mut proof, interruptible, Ok(()), clt_token) };

        // Once we wake up again, we will be holding the current thread's lock once
        // again. That said, the lock had been dropped, and was re-acquired while we
        // were blocked. Stash our `blocked_status` while we are still holding our lock,
        // but make sure to drop the lock before we call into `timer.cancel()`.
        //
        // When we call into `timer.cancel()`, if we discover a timer callback in
        // flight, we are going to spin until the timer callback flags itself as
        // completed, ensuring that it is safe for the `Timer` on our stack to be
        // destroyed. The timer callback is going to need this lock as well, if it
        // gets run, however. So, if we are still holding our lock when we call
        // cancel, we risk deadlock.
        //
        // always cancel the timer, since we may be racing with the timer tick on
        // other CPUs
        final_blocked_status = wq_state.blocked_status(proof.token());
    }
    let _ = timer.cancel();
    final_blocked_status
}

/// Non-interruptible version of [`sleep_etc`] (`Thread::Current::Sleep`).
pub fn sleep(deadline: InstantMono) -> Result<(), Status> {
    let now = current_mono_time();
    sleep_etc(&Deadline::no_slack(deadline.into()), Interruptible::No, now)
}

/// Non-interruptible relative delay version of [`sleep`] (`Thread::Current::SleepRelative`).
pub fn sleep_relative(delay: DurationMono) -> Result<(), Status> {
    let now = current_mono_time();
    let deadline = Deadline::no_slack((now + delay).into());
    sleep_etc(&deadline, Interruptible::No, now)
}

/// Interruptible version of [`sleep`].
pub fn sleep_interruptible(deadline: InstantMono) -> Result<(), Status> {
    let now = current_mono_time();
    let slack = TimerSlack::new(sleep_slack(deadline, now).into(), SlackMode::Late);
    let slack_deadline = Deadline::new(deadline.into(), slack);
    sleep_etc(&slack_deadline, Interruptible::Yes, now)
}

/// Handles a virtual memory fault in the address space that contains `va`. If there is no aspace
/// that contains `va`, or we don't have access to it, `Status::NOT_FOUND` is returned. On x86-64
/// and AArch64, a normal-mode `fault::flag::INSTRUCTION` fault (without `fault::flag::ACCESS`)
/// targeting the process's restricted address space returns `Status::ACCESS_DENIED`.
///
/// # Safety
///
/// * Must be called from thread context (`current_get()` non-null and initialized).
/// * If `va` is not a kernel address (`!is_kernel_address(va)`), the current thread must either be
///   a user thread or a kernel thread that has explicitly attached an initialized, non-unified
///   `Type::User` `VmAspace` (e.g. in unit tests via [`current_switch_aspace`]).
/// * The caller must satisfy `resolve_fault`'s locking and blocking preconditions.
#[inline]
unsafe fn current_fault(
    va: usize,
    flags: u32,
    resolve_fault: impl FnOnce(&VmAspace) -> Result<(), Status>,
) -> Result<(), Status> {
    if crate::arch_rs::vm::is_kernel_address(va) {
        core::hint::cold_path();
        // Kernel addresses should never fault.
        return Err(Status::NOT_FOUND);
    }

    // If this thread is a kernel thread, then it must be running a unit test that set `aspace`
    // explicitly, so use `aspace` to resolve the fault.
    //
    // If this is a user thread in restricted mode, then `aspace` is set to the restricted address
    // space and should be used to resolve the fault.
    //
    // Otherwise, this is a user thread running in normal mode. Therefore, we must consult the
    // process' `aspace_at` function to resolve the fault.
    let t = current_get();
    debug_assert!(!t.is_null());
    // SAFETY: Caller guarantees fault resolution is invoked from thread context on a valid,
    // running `Thread` that cannot be concurrently torn down.
    let t_ref = unsafe { &*t };
    // `Relaxed` ordering suffices because `set_usermode_thread` runs once under `t.get_lock()`
    // while in `Initial` before `resume()`, establishing happens-before with the thread's own
    // execution.
    let user_thread = t_ref.user_thread.load(Ordering::Relaxed);
    // SAFETY: `t` is the running current thread on this CPU, and only the current thread mutates
    // its own `restricted_state` and `in_restricted` flag.
    let containing_aspace: &VmAspace = if user_thread.is_null() || unsafe { in_restricted(t) } {
        let aspace = t_ref.aspace.load(Ordering::Relaxed).cast::<VmAspace>().cast_const();
        debug_assert!(!aspace.is_null(), "fault on pure kernel thread with no aspace");
        // SAFETY: By caller's `# Safety` contract (and rules #1 and #3 on
        // `Thread::get_aspace_ref`), `aspace` is non-null and kept alive by the thread's process
        // (or the caller that attached a test address space via `current_switch_aspace`) for the
        // duration of this fault call.
        unsafe { aspace.as_ref_unchecked() }
    } else {
        // SAFETY: `user_thread` is non-null and holds a strong `RefPtr<ThreadDispatcher>` owned by
        // the running current thread `t` for the duration of this call.
        let user_thread = unsafe { &*user_thread };
        let proc = user_thread.process();
        let aspace = proc.aspace_at(va);
        // On x86-64 and AArch64, unified page tables mark mirrored restricted-region top-level
        // entries non-executable (`NX` on x86-64 PML4Es, `UXNTable` on AArch64 L0 descriptors) so
        // normal mode cannot execute code in restricted memory. Reject normal-mode instruction
        // fetches targeting the restricted aspace here so they fail with `Status::ACCESS_DENIED`
        // instead of being resolved against an executable restricted mapping and livelocking.
        // Access-flag faults (`ACCESS`) are excluded so AArch64 can first restore the leaf AF bit
        // (which hardware checks before `UXNTable`) and re-trap with a permission fault instead
        // of leaking an internal access-flag fault code to userspace.
        if cfg!(any(target_arch = "x86_64", target_arch = "aarch64"))
            && (flags & (crate::vm::fault::flag::INSTRUCTION | crate::vm::fault::flag::ACCESS))
                == crate::vm::fault::flag::INSTRUCTION
            && proc.restricted_aspace().is_some_and(|r| core::ptr::eq(r, aspace))
        {
            core::hint::cold_path();
            return Err(Status::ACCESS_DENIED);
        }
        aspace
    };

    // Call the appropriate fault function on the containing address space.
    resolve_fault(containing_aspace)
}

/// Handles a page fault on the address space containing `va` for the current thread.
///
/// If there is no address space that contains `va`, or we don't have access to it,
/// `Status::NOT_FOUND` is returned. On x86-64 and AArch64, a normal-mode `fault::flag::INSTRUCTION`
/// fault (without `fault::flag::ACCESS`) targeting the process's restricted address space returns
/// `Status::ACCESS_DENIED`.
///
/// # Safety
///
/// * Must be called from thread context (`current_get()` non-null, initialized, and in
///   `THREAD_RUNNING`) with interrupts enabled (`!ints_disabled()`, once the scheduler is active on
///   the calling CPU), blocking permitted (`!blocking_disallowed()`), and no spinlocks or active
///   `ChainLockTransaction` held.
/// * If `va` is not a kernel address (`!is_kernel_address(va)`), the current thread must either be
///   a user thread or a kernel thread with an attached initialized, non-unified `Type::User`
///   `VmAspace` (calling this on a pure kernel thread with no `aspace` for a non-kernel address is
///   undefined behavior).
/// * Unless `flags` contains [`fault::flag::ACCESS`](crate::vm::fault::flag::ACCESS), may block on
///   page requests and drain any installed
///   [`DeferredDeleteScope`](crate::kernel::deferred_deleter::DeferredDeleteScope): must be called
///   without lockdep-tracked locks or untracked locks conflicting with fault resolution or queued
///   deferred-deletion object destructors (no `VmObject` lock, spinlock, `ChainLockTransaction`, or
///   conflicting lock), and any installed `DeferredDeleteScope` on the calling thread must have no
///   aliasing Rust references. An access fault only updates the accessed flag (see
///   [`VmAspace::accessed_fault`]) and never blocks on page requests or drains deferred deletions,
///   so it only requires that no locks conflicting with `ArchVmAspace`'s internal lock are held.
#[inline]
pub unsafe fn page_fault(va: usize, flags: u32) -> Result<(), Status> {
    let resolve = |aspace: &VmAspace| {
        // SAFETY: `current_fault` returns early on kernel addresses and selects a live,
        // initialized, non-unified `Type::User` `VmAspace` (`aspace_at(va)` / `restricted_aspace`
        // for user threads, or the caller's attached initialized, non-unified `Type::User`
        // `VmAspace` for kernel threads). The caller upholds the thread-state, interrupt,
        // blocking, locking (including queued deferred-deletion destructor locks on non-`ACCESS`
        // faults), and unaliased-`DeferredDeleteScope` preconditions of `VmAspace::page_fault`.
        unsafe { aspace.page_fault(va, flags) }
    };
    // SAFETY: Discharged by the caller: called from thread context on a valid running `Thread`,
    // with an attached initialized, non-unified `Type::User` `VmAspace` if a kernel thread faults
    // on a non-kernel address, and satisfying `resolve`'s locking, blocking, and
    // `DeferredDeleteScope` preconditions.
    unsafe { current_fault(va, flags, resolve) }
}

/// Handles a soft fault on the address space containing `va` for the current thread.
///
/// If there is no address space that contains `va`, or the thread does not have access to it,
/// `Status::NOT_FOUND` is returned. On x86-64 and AArch64, a normal-mode `fault::flag::INSTRUCTION`
/// fault (without `fault::flag::ACCESS`) targeting the process's restricted address space returns
/// `Status::ACCESS_DENIED`.
///
/// # Safety
///
/// * Must be called from thread context (`current_get()` non-null, initialized, and in
///   `THREAD_RUNNING`) with interrupts enabled (`!ints_disabled()`, once the scheduler is active on
///   the calling CPU), blocking permitted (`!blocking_disallowed()`), and no spinlocks or active
///   `ChainLockTransaction` held.
/// * If `va` is not a kernel address (`!is_kernel_address(va)`), the current thread must either be
///   a user thread or a kernel thread with an attached initialized, non-unified `Type::User`
///   `VmAspace` (calling this on a pure kernel thread with no `aspace` for a non-kernel address is
///   undefined behavior).
/// * Must be called without locks held (no `VmObject` lock, spinlock, `ChainLockTransaction`,
///   lockdep-tracked lock, or lock conflicting with fault resolution or queued deferred-deletion
///   object destructors), even if `flags` contains
///   [`fault::flag::ACCESS`](crate::vm::fault::flag::ACCESS). Unless `flags` contains `ACCESS`,
///   may block on page requests and drain any installed
///   [`DeferredDeleteScope`](crate::kernel::deferred_deleter::DeferredDeleteScope), so any
///   installed `DeferredDeleteScope` on the calling thread must have no aliasing Rust references.
#[cold]
pub unsafe fn soft_fault(va: usize, flags: u32) -> Result<(), Status> {
    lockdep::assert_no_locks_held();
    let resolve = |aspace: &VmAspace| {
        // SAFETY: `current_fault` returns early on kernel addresses and selects a live,
        // initialized, non-unified `Type::User` `VmAspace`. The caller upholds the thread-state,
        // interrupt, blocking, locking (including queued deferred-deletion destructor locks on
        // non-`ACCESS` faults), and unaliased-`DeferredDeleteScope` preconditions of
        // `VmAspace::soft_fault`.
        unsafe { aspace.soft_fault(va, flags) }
    };
    // SAFETY: Discharged by the caller: called from thread context on a valid running `Thread`,
    // with an attached initialized, non-unified `Type::User` `VmAspace` if a kernel thread faults
    // on a non-kernel address, and satisfying `resolve`'s locking, blocking, and
    // `DeferredDeleteScope` preconditions.
    unsafe { current_fault(va, flags, resolve) }
}

/// Handles a soft fault in `[va, va + len)` on the address space containing `va` for the current
/// thread.
///
/// If there is no address space that contains `va`, or we don't have access to it,
/// `Status::NOT_FOUND` is returned. On x86-64 and AArch64, a normal-mode `fault::flag::INSTRUCTION`
/// fault (without `fault::flag::ACCESS`) targeting the process's restricted address space returns
/// `Status::ACCESS_DENIED`.
///
/// # Safety
///
/// * Must be called from thread context (`current_get()` non-null, initialized, and in
///   `THREAD_RUNNING`) with interrupts enabled (`!ints_disabled()`, once the scheduler is active on
///   the calling CPU), blocking permitted (`!blocking_disallowed()`), and no spinlocks or active
///   `ChainLockTransaction` held.
/// * If `va` is not a kernel address (`!is_kernel_address(va)`), the current thread must either be
///   a user thread or a kernel thread with an attached initialized, non-unified `Type::User`
///   `VmAspace` (calling this on a pure kernel thread with no `aspace` for a non-kernel address is
///   undefined behavior).
/// * Must not be called with locks held other than an untracked outer mutex disjoint from VM
///   fault, page-request, and queued deferred-deletion object destructor locks (no `VmObject`
///   lock, spinlock, `ChainLockTransaction`, lockdep-tracked lock, or conflicting lock), even if
///   `flags` contains [`fault::flag::ACCESS`](crate::vm::fault::flag::ACCESS). Unless `flags`
///   contains `ACCESS`, may block on page requests and drain any installed
///   [`DeferredDeleteScope`](crate::kernel::deferred_deleter::DeferredDeleteScope), so any
///   installed `DeferredDeleteScope` on the calling thread must have no aliasing Rust references.
#[inline]
pub unsafe fn soft_fault_in_range(va: usize, flags: u32, len: usize) -> Result<(), Status> {
    lockdep::assert_no_locks_held();
    let resolve = |aspace: &VmAspace| {
        // SAFETY: `current_fault` returns early on kernel addresses and selects a live,
        // initialized, non-unified `Type::User` `VmAspace`. The caller upholds the thread-state,
        // interrupt, blocking, locking (including queued deferred-deletion destructor locks on
        // non-`ACCESS` faults), and unaliased-`DeferredDeleteScope` preconditions of
        // `VmAspace::soft_fault_in_range`.
        unsafe { aspace.soft_fault_in_range(va, flags, len) }
    };
    // SAFETY: Discharged by the caller: called from thread context on a valid running `Thread`,
    // with an attached initialized, non-unified `Type::User` `VmAspace` if a kernel thread faults
    // on a non-kernel address, and satisfying `resolve`'s locking, blocking, and
    // `DeferredDeleteScope` preconditions.
    unsafe { current_fault(va, flags, resolve) }
}

/// Handles an accessed fault on the address space containing `va` for the current thread.
///
/// If there is no address space that contains `va`, or we don't have access to it,
/// `Status::NOT_FOUND` is returned.
///
/// # Safety
///
/// * Must be called from thread context (`current_get()` non-null and initialized).
/// * If `va` is not a kernel address (`!is_kernel_address(va)`), the current thread must either be
///   a user thread or a kernel thread with an attached initialized, non-unified `Type::User`
///   `VmAspace` (calling this on a pure kernel thread with no `aspace` for a non-kernel address is
///   undefined behavior).
/// * Must not hold any locks that conflict with `ArchVmAspace`'s internal lock.
#[inline]
pub unsafe fn accessed_fault(va: usize) -> Result<(), Status> {
    // SAFETY: Upheld by the caller.
    unsafe { current_fault(va, 0, |aspace| aspace.accessed_fault(va)) }
}

/// Returns the raw pointer to the current thread.
///
/// Callers must ensure that `construct_first_thread` has completed on the calling CPU before
/// dereferencing the returned pointer (before then, x86-64 returns null and arm64/riscv64 return
/// a base-shifted fake `Thread` address). On x86-64, this must not be called from early-boot code
/// before `IA32_GS_BASE` is initialized (`post_handoff_bootstrap` on CPU 0, `secondary_entry` on
/// APs). On arm64 and riscv64, the underlying register read uses `options(pure, nomem)` for CSE,
/// so this must not be called in the same post-inlining function as a mutating
/// `ops::thread_construct_first` / `init_early` / `secondary_cpu_init_early` (before or after);
/// early-boot code spanning thread-pointer installation must isolate the transition and
/// post-install continuation behind `#[inline(never)]` boundaries or use
/// [`crate::arch_rs::get_current_compiler_thread_pointer`].
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline]
pub fn current_get() -> *mut Thread {
    // SAFETY: Ambient kernel execution invariant (matching `arch_curr_cpu_num` and
    // `num_spinlocks_held`): normal kernel code runs only after early CPU bootstrap has installed
    // `%gs.base` (`post_handoff_bootstrap` on CPU 0, `secondary_entry` on APs) on x86-64 and an
    // 8-byte-aligned `tpidr_el1`/`tp` on arm64/riscv64, with `current_thread` holding either null
    // or a properly aligned, exposed-provenance `Thread` pointer on x86-64. On arm64 and riscv64,
    // invariance of `tpidr_el1`/`tp` across the enclosing post-inlining function is enforced by
    // the counterpart `# Safety` contracts on all `tpidr_el1`/`tp`-mutating `unsafe fn`s
    // (`arch_set_current_thread`, `arch_thread_construct_first`, `ops::thread_construct_first`,
    // `construct_first_thread`, `init_early`, and `secondary_cpu_init_early`), together with
    // `#[inline(never)]` boundaries on `arch_thread_construct_first`, `init_early`,
    // `secondary_cpu_init_early`, `lk_main_post_thread_init`, and
    // `arm64_secondary_entry_post_thread_init`.
    unsafe { crate::arch_rs::get_current_thread() }
}

/// Returns the current thread's associated `ThreadDispatcher`, or null if the current thread
/// is a kernel-only thread.
///
/// Uses `Relaxed` ordering via [`Thread::user_thread_ptr`] because
/// [`Thread::set_usermode_thread`] and `resume()` under the thread's lock already
/// happened-before the thread's own execution.
///
/// # Safety
///
/// The calling CPU must have a valid, initialized current [`Thread`].
#[inline]
pub unsafe fn current_user_thread() -> *mut crate::object::ThreadDispatcher {
    let t = current_get();
    debug_assert!(!t.is_null());
    // SAFETY: Caller guarantees `t` is the valid, live current `Thread` on this CPU.
    unsafe { Thread::user_thread_ptr(t) }
}

/// Returns the total runtime of the current thread.
///
/// # Safety
///
/// - The calling CPU must have a valid, initialized current [`Thread`].
/// - The caller must not hold the current thread's lock or have an active chain lock transaction on
///   the current CPU (`Thread::runtime` acquires the thread's lock via
///   `single_chain_lock_guard_owned!`, which panics if a `ChainLockTransaction` is already active).
#[inline]
pub unsafe fn current_runtime() -> DurationMono {
    // SAFETY: Caller guarantees `current_get` returns a valid pointer to the running thread, which
    // cannot exit while executing this call, and upholds the locking preconditions of
    // `Thread::runtime`.
    unsafe { (*current_get()).runtime() }
}

/// Returns the current thread's restricted mode state pointer.
///
/// # Safety
///
/// The calling CPU must have a valid, initialized current [`Thread`].
#[inline]
pub unsafe fn current_restricted_state() -> *mut RestrictedState {
    let t = current_get();
    debug_assert!(!t.is_null());
    // SAFETY: Caller guarantees `t` is the running current thread on this CPU, and
    // `restricted_state` is only mutated by the current thread itself.
    unsafe { (*(*t).restricted_state.get()).cast::<RestrictedState>() }
}

/// Returns the currently active address space, which is the address space currently hosting page
/// tables for the current thread.
///
/// The active address space should be used only when context switching. It should not be used for
/// resolving faults, as it may be a unified aspace that does not keep track of its own mappings.
///
/// Kernel-only thread -- This will return `None`, unless a caller has explicitly set `aspace_`
/// using [`current_switch_aspace`], which is done by a few kernel unittests.
///
/// User thread -- If the thread is in Restricted Mode, this will return the restricted aspace.
/// Otherwise, it will return the process's normal aspace.
///
/// Note, the normal aspace is, by definition, the aspace that's active when a thread is in Normal
/// Mode. All threads not in Restricted Mode are said to be in Normal Mode. See
/// `ProcessDispatcher::normal_aspace()` for more information.
///
/// # Safety
///
/// - The calling CPU must have a valid, initialized current [`Thread`].
/// - The caller must ensure that the returned address space reference remains valid for lifetime
///   `'a`.
#[inline]
pub unsafe fn current_active_aspace<'a>() -> Option<&'a VmAspace> {
    // SAFETY: Caller guarantees the calling CPU has a valid current thread and that the returned
    // address space reference remains valid for `'a`.
    unsafe { current_active_aspace_ptr().map(|aspace| aspace.as_ref()) }
}

/// # Safety
///
/// The calling CPU must have a valid, initialized current [`Thread`].
#[inline]
pub unsafe fn current_active_aspace_ptr() -> Option<NonNull<VmAspace>> {
    // SAFETY: Caller guarantees `current_get()` is a valid current thread.
    NonNull::new(unsafe { active_aspace(current_get()) })
}

/// Replaces `thread`'s address space pointer with `aspace` and returns the previous pointer without
/// performing a hardware context switch.
///
/// Used by [`set_active_aspace`](crate::vm::vmm::set_active_aspace) so it can reuse an already
/// fetched `current_get()` pointer and avoid branching on `Some`/`None`.
///
/// # Safety
///
/// - `thread` must be the calling CPU's valid, initialized current [`Thread`].
/// - If `aspace` is `Some`, it must point to a valid `VmAspace` that remains alive while attached
///   to `thread`.
/// - If `aspace` is `None`, `thread` must be able to safely run without an attached user address
///   space.
/// - Any replaced address space must remain valid until any hardware MMU switch or reschedule away
///   from it completes.
#[inline(always)]
pub unsafe fn switch_aspace(
    thread: *mut Thread,
    aspace: Option<NonNull<VmAspace>>,
) -> *mut VmAspace {
    let ptr = aspace.map_or(core::ptr::null_mut(), NonNull::as_ptr);
    // SAFETY: Discharged by caller: `thread` is the valid current `Thread`, `ptr` is null or
    // remains valid while attached, and any replaced address space remains valid until any hardware
    // MMU switch or reschedule completes.
    unsafe { switch_aspace_raw(thread, ptr) }
}

/// Switches the current thread's address space pointer without performing a hardware context
/// switch.
///
/// # Safety
///
/// The calling CPU must have a valid, initialized current [`Thread`], and the caller must ensure
/// `aspace` remains valid while attached to the current thread and that any replaced address space
/// remains valid until any hardware MMU switch or reschedule away from it completes.
#[inline]
pub unsafe fn current_switch_aspace(aspace: &fbl::RefPtr<VmAspace>) -> *mut VmAspace {
    let ptr = fbl::RefPtr::as_ptr(aspace).cast_mut();
    // SAFETY: Caller guarantees a valid current `Thread` and that `aspace` remains valid while
    // attached to it.
    unsafe { switch_aspace_raw(current_get(), ptr) }
}

/// Clears the current thread's address space pointer without performing a hardware context
/// switch.
///
/// Note: This helper is only used by test and kernel debugging code (such as `k vmm` console
/// commands) to detach a test address space from a kernel thread.
///
/// # Safety
///
/// The calling CPU must have a valid, initialized current [`Thread`], the caller must ensure the
/// current thread can safely run without an attached user address space, and any replaced address
/// space must remain valid until any hardware MMU switch or reschedule away from it completes.
#[inline]
pub unsafe fn current_clear_aspace() -> *mut VmAspace {
    // SAFETY: Caller guarantees a valid current `Thread` and that clearing its address space
    // pointer (and keeping any replaced address space valid until switch/reschedule completes) is
    // valid.
    unsafe { switch_aspace_raw(current_get(), core::ptr::null_mut()) }
}

/// Replaces `thread`'s `aspace` pointer with `aspace` and returns the previous pointer.
///
/// # Safety
///
/// `thread` must be the calling CPU's valid, initialized current [`Thread`], `aspace` must be null
/// or remain valid while attached to `thread`, and any replaced address space must remain valid
/// until any hardware MMU switch or reschedule away from it completes and as rule #1 on
/// [`Thread::get_aspace_ref`] requires (owned by the thread's process until `Death`, or static):
/// a reader on another CPU may have loaded it before the switch and not yet taken a reference.
#[inline(always)]
pub(super) unsafe fn switch_aspace_raw(
    thread: *mut Thread,
    aspace: *mut VmAspace,
) -> *mut VmAspace {
    debug_assert!(!thread.is_null());
    // `(*thread).aspace` is only mutated by the current thread (so no concurrent writers exist, and
    // atomic load/store avoids data races without holding `thread`'s lock or the scheduler lock),
    // so the load is `Relaxed`. Cross-CPU readers (`ChainLockProof::get_aspace_ref_locked`, called
    // by `Thread::get_aspace_ref`, and `dump_thread_full_raw`) may load it concurrently. The store
    // is `Release` because it is made without `thread`'s lock: it makes the initialization of
    // `*aspace` visible to the `Acquire` load in `ChainLockProof::get_aspace_ref_locked` on
    // another CPU. It orders initialization, not reclamation: a reader may have loaded the old
    // pointer and not yet taken a reference, so callers must keep any detached `VmAspace` alive as
    // rule #1 on `Thread::get_aspace_ref` requires, not only until any hardware MMU switch or
    // reschedule completes.
    // SAFETY: Caller guarantees `thread` is the live current `Thread`; raw field projection avoids
    // forming `&Thread`.
    unsafe {
        let old = (*thread).aspace.load(Ordering::Relaxed).cast::<VmAspace>();
        (*thread).aspace.store(aspace.cast::<c_void>(), Ordering::Release);
        old
    }
}

/// Sets the current thread's restricted mode state pointer.
///
/// # Safety
///
/// - The calling CPU must have a valid, initialized current [`Thread`].
/// - `raw_rs` must be null or a valid `RestrictedState` raw pointer allocated by
///   `RestrictedState::create` (via `Box::into_raw`), and there must be no live references to the
///   current thread's existing `RestrictedState` (if any).
#[inline]
pub unsafe fn current_set_restricted_state(raw_rs: *mut RestrictedState) {
    let t = current_get();
    debug_assert!(!t.is_null());
    // SAFETY: Caller guarantees `t` is the running current thread on this CPU, and
    // `restricted_state` is only mutated by the current thread itself. Replacing the pointer before
    // dropping `old` matches `ktl::unique_ptr::reset`.
    let old = unsafe {
        core::ptr::replace((*t).restricted_state.get(), raw_rs.cast::<c_void>())
            .cast::<RestrictedState>()
    };
    if !old.is_null() {
        // SAFETY: `old` was previously installed via `current_set_restricted_state` from a
        // `Box<RestrictedState>` and is no longer referenced.
        unsafe {
            let _ = kalloc::Box::from_raw(old);
        }
    }
}

/// The current thread's [`MemoryAllocationState`] (`Thread::Current::memory_allocation_state()`),
/// as a pointer to the field alone so that no `&Thread` is formed.
///
/// The returned pointer remains valid for dereferencing as long as the calling thread continues
/// executing.
///
/// # Safety
///
/// The calling CPU's current `Thread` pointer must have been initialized (i.e., after
/// `ConstructFirstThread` on the calling CPU).
#[inline]
pub unsafe fn current_memory_allocation_state() -> *const MemoryAllocationState {
    let current = current_get();
    // SAFETY: Caller guarantees `current` is the valid, live current thread; projecting the field
    // through the raw pointer forms no reference.
    unsafe { &raw const (*current).memory_allocation_state }
}

/// Returns `true` if memory allocation is allowed on the current thread.
#[inline]
pub fn current_memory_allocation_state_is_enabled() -> bool {
    // SAFETY: Only called on an initialized thread; the temporary reference does not escape this
    // call.
    unsafe { (*current_memory_allocation_state()).is_enabled() }
}

/// Migrates the current thread to the CPU identified by `target_cpu`, and hard-pins it there.
///
/// # Safety
///
/// The caller must ensure that:
/// - `target_cpu` is a valid, currently active CPU.
/// - This function is called from normal thread context where blocking/rescheduling is allowed,
///   with no spinlocks or active `ChainLockTransaction` held on the current CPU.
#[inline]
pub unsafe fn migrate_to_cpu(target_cpu: cpu_num_t) {
    // SAFETY: `ThreadPtr::current()` is the running current thread, and the caller guarantees
    // `target_cpu` is active and that the calling context is a normal thread context with no active
    // `ChainLockTransaction` or spinlocks held.
    let _ = unsafe {
        ThreadPtr::current().set_cpu_affinity(crate::kernel::types::cpu_num_to_mask(target_cpu))
    };
}
