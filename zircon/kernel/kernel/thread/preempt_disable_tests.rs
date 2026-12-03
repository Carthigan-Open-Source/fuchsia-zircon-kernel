// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

// This file was split out of the parent module without changing the code in it. The glob
// import keeps the single namespace that the code had in one file, so that the move did not
// depend on writing a new import list for each file. It can be narrowed to explicit imports.
use super::*;

/// Preemption disable and timeslice extension unit tests.
#[cfg(ktest)]
#[unittest::suite(name = "preempt_disable_tests_rust")]
mod preempt_disable_tests {
    use super::{
        AnnotatedAutoEagerReschedDisabler, AutoEagerReschedDisabler, AutoExpiringPreemptDisabler,
        AutoPreemptDisabler, DEFAULT_PRIORITY, PreemptionState, ThreadLockGuard, ThreadPtr,
        create_with_priority, current_get, current_preemption_state, preempt, reschedule,
        sleep_relative, r#yield,
    };
    use crate::arch_rs::{InterruptDisableGuard, curr_cpu_num};
    use crate::kconcurrent::clt_tag;
    use crate::kernel::deadline::{Deadline, TimerSlack};
    use crate::kernel::event::Event;
    use crate::kernel::interrupt::{IntHandlerSavedState, int_handler_finish, int_handler_start};
    use crate::kernel::mp::CPU_MASK_ALL;
    use crate::kernel::mutex::CriticalMutex;
    use crate::kernel::scheduler;
    use crate::kernel::timer::{Timer, ZX_CLOCK_MONOTONIC};
    use crate::kernel::types::{BOOT_CPU_ID, cpu_mask_t, cpu_num_to_mask};
    use crate::platform_rs::timer::{DurationMono, InstantMono, zx_usec};
    use core::ffi::c_void;
    use core::ptr::NonNull;
    use core::sync::atomic::{AtomicBool, Ordering};
    use pin_init::{pin_init, stack_pin_init};
    use unittest::{
        assert_eq, assert_ne, assert_true, expect_eq, expect_false, expect_ne, expect_true,
        subtest, unwrap_ok,
    };
    use zx_types::zx_instant_mono_t;

    /// Mirror of C++ `PreemptDisableTestAccess::State`.
    struct State {
        preempts_pending: cpu_mask_t,
    }

    /// Mirror of C++ `PreemptDisableTestAccess::SaveState`.
    fn save_state(preemption_state: &PreemptionState) -> State {
        State { preempts_pending: preemption_state.preempts_pending() }
    }

    /// Mirror of C++ `PreemptDisableTestAccess::RestoreState`.
    fn restore_state(preemption_state: &PreemptionState, state: State) {
        preemption_state.preempts_pending.store(state.preempts_pending);
    }

    /// Mirror of C++ `PreemptDisableTestAccess::ClearPending`.
    fn clear_pending(preemption_state: &PreemptionState) {
        preemption_state.preempts_pending.store(0);
    }

    /// Test that PreemptDisable is set for timer callbacks and that, in this
    /// context, preempts_pending will get set by some functions.
    ///
    /// # Safety
    ///
    /// `arg` must point to the `Event` that `test_in_timer_callback` keeps alive until the timer
    /// has been cancelled, and this must run as a `Timer` callback (interrupt context).
    unsafe extern "C" fn timer_callback_func(
        _timer: *mut Timer,
        _now: zx_instant_mono_t,
        arg: *mut c_void,
    ) {
        // SAFETY: `arg` is the pinned `Event` that `test_in_timer_callback` keeps alive until the
        // timer has been cancelled.
        let event = unsafe { &*arg.cast::<Event>() };

        // The timer should run in interrupt context.  (`assert!` panics like the C++ `ASSERT`;
        // the unittest `expect_*` macros are only usable from the test body itself.)
        assert!(crate::arch_rs::ints_disabled());
        assert!(crate::arch_rs::blocking_disallowed());

        // Entry into interrupt context should disable preemption and eager
        // reschedules.
        // SAFETY: The interrupted thread is the current thread and stays alive for the callback;
        // `PreemptionState` is all relaxed atomics.
        let preemption_state = unsafe { &*current_preemption_state() };
        assert!(preemption_state.preempt_disable_count() > 0);
        assert!(preemption_state.eager_resched_disable_count() > 0);
        let state = save_state(preemption_state);

        // Test that scheduler::reschedule sets the preempt_pending flag when
        // PreemptDisable is set.
        clear_pending(preemption_state);
        assert!(preemption_state.preempts_pending() == 0);
        {
            let current_thread = current_get();
            thread_lock_guard!(
                _guard,
                // SAFETY: `current_thread` is the live current thread (stays live past this
                // scope), no chain lock transaction is active in this timer callback, and we do
                // not block.
                unsafe {
                    ThreadLockGuard::target(
                        current_thread,
                        clt_tag!("PreemptDisableTests timer_callback"),
                    )
                }
            );
            // SAFETY: `current_thread` is the current CPU's active thread, `_guard` holds its lock
            // as the sole lock of a finalized transaction with interrupts disabled and no
            // conflicting `ChainLockProof` or live borrow of `current_thread`'s lock-protected
            // state, and no `queue_lock_` is held in a timer callback.
            unsafe { scheduler::reschedule(current_thread) };
        }
        assert!(preemption_state.preempts_pending() != 0);

        // Test that preemption_state.PreemptSetPending() sets preempts_pending.
        clear_pending(preemption_state);
        assert!(preemption_state.preempts_pending() == 0);

        preemption_state.preempt_set_pending(cpu_num_to_mask(curr_cpu_num()));
        assert!(preemption_state.preempts_pending() != 0);

        restore_state(preemption_state, state);
        event.signal();
    }

    /// Schedule a timer callback and wait for it to complete.
    //
    // Most of the testing is done in the timer callback.
    #[test]
    fn test_in_timer_callback() {
        stack_pin_init!(let event = Event::init_unsignaled());
        stack_pin_init!(let timer = Timer::init(ZX_CLOCK_MONOTONIC));

        // SAFETY: `timer` and `event` are stack-pinned and outlive the timer, which `_cancel`
        // cancels before either goes out of scope (also on an early return from a failed
        // assertion); `timer_callback_func` is a valid timer callback.
        unsafe {
            timer.as_ref().set_oneshot(
                0,
                timer_callback_func,
                core::ptr::from_ref(&*event).cast_mut().cast(),
            );
        }
        // Make sure the timer has fully completed prior to letting it go out of scope.
        let _cancel = zr::defer(|| {
            timer.cancel();
        });
        assert_true!(event.wait_infinite().is_ok());
    }

    /// Test incrementing and decrementing the PreemptDisable and EagerReschedDisable counts.
    #[test]
    fn test_inc_dec_disable_counts() {
        // SAFETY: The current thread stays alive for the duration of this test, and
        // `PreemptionState` is all relaxed atomics; no `&Thread` is formed.
        let preemption_state = unsafe { &*current_preemption_state() };

        // Test initial conditions.
        expect_eq!(preemption_state.preempt_disable_count(), 0);
        expect_eq!(preemption_state.eager_resched_disable_count(), 0);
        expect_true!(preemption_state.preempt_is_enabled());
        // While preemption is allowed, a preemption should not be pending.
        expect_eq!(preemption_state.preempts_pending(), 0);

        // Test incrementing and decrementing of PreemptDisable.
        preemption_state.preempt_disable();
        expect_eq!(preemption_state.preempt_disable_count(), 1);
        expect_false!(preemption_state.preempt_is_enabled());
        // SAFETY: `preemption_state` is the current thread's, tests may block, this pairs with
        // the `preempt_disable()` above, and no `PreemptDisabledToken` exists in this test.
        unsafe { preemption_state.preempt_reenable() };
        expect_eq!(preemption_state.preempt_disable_count(), 0);
        expect_true!(preemption_state.preempt_is_enabled());

        // Test incrementing and decrementing of EagerReschedDisable.
        preemption_state.eager_resched_disable();
        expect_eq!(preemption_state.eager_resched_disable_count(), 1);
        expect_false!(preemption_state.preempt_is_enabled());
        // SAFETY: `preemption_state` is the current thread's, tests may block, this pairs with
        // the `eager_resched_disable()` above, and no `PreemptDisabledToken` exists in this test.
        unsafe { preemption_state.eager_resched_reenable() };
        expect_eq!(preemption_state.eager_resched_disable_count(), 0);
        expect_true!(preemption_state.preempt_is_enabled());

        // Test nesting: multiple increments and decrements.
        preemption_state.preempt_disable();
        preemption_state.preempt_disable();
        expect_eq!(preemption_state.preempt_disable_count(), 2);
        expect_false!(preemption_state.preempt_is_enabled());
        // SAFETY: As above; each call pairs with one of the two `preempt_disable()`s above.
        unsafe { preemption_state.preempt_reenable() };
        expect_eq!(preemption_state.preempt_disable_count(), 1);
        expect_false!(preemption_state.preempt_is_enabled());
        // SAFETY: As above.
        unsafe { preemption_state.preempt_reenable() };
        expect_eq!(preemption_state.preempt_disable_count(), 0);
        expect_true!(preemption_state.preempt_is_enabled());

        // Test nesting: multiple increments and decrements.
        preemption_state.eager_resched_disable();
        preemption_state.eager_resched_disable();
        expect_eq!(preemption_state.eager_resched_disable_count(), 2);
        expect_false!(preemption_state.preempt_is_enabled());
        // SAFETY: As above; each call pairs with one of the two `eager_resched_disable()`s above.
        unsafe { preemption_state.eager_resched_reenable() };
        expect_eq!(preemption_state.eager_resched_disable_count(), 1);
        expect_false!(preemption_state.preempt_is_enabled());
        // SAFETY: As above.
        unsafe { preemption_state.eager_resched_reenable() };
        expect_eq!(preemption_state.eager_resched_disable_count(), 0);
        expect_true!(preemption_state.preempt_is_enabled());

        // Every disable above is paired with its reenable and `expect_*` never returns early, so
        // the counts are back to zero however the checks went.
        expect_eq!(preemption_state.preempt_disable_count(), 0);
        expect_eq!(preemption_state.eager_resched_disable_count(), 0);
        expect_eq!(preemption_state.preempts_pending(), 0);
    }

    /// Mirror of C++ `test_decrement_clears_preempt_pending`: reenabling flushes pending bits.
    #[test]
    fn test_decrement_clears_preempt_pending() {
        // SAFETY: The current thread stays alive for the duration of this test, and
        // `PreemptionState` is all relaxed atomics; no `&Thread` is formed.
        let preemption_state = unsafe { &*current_preemption_state() };
        assert_true!(preemption_state.preempt_is_enabled());
        assert_eq!(preemption_state.preempts_pending(), 0);

        // Test that preemption_state.preempt_reenable() clears preempt_pending.
        preemption_state.preempt_disable();
        reschedule();
        expect_ne!(preemption_state.preempts_pending(), 0);
        // SAFETY: `preemption_state` is the current thread's, this pairs with the
        // `preempt_disable()` above, and no `PreemptDisabledToken` exists in this test.
        unsafe { preemption_state.preempt_reenable() };
        expect_eq!(preemption_state.preempts_pending(), 0);

        // Test that preemption_state.eager_resched_reenable() clears preempt_pending.
        preemption_state.eager_resched_disable();
        reschedule();
        expect_ne!(preemption_state.preempts_pending(), 0);
        // SAFETY: `preemption_state` is the current thread's, this pairs with the
        // `eager_resched_disable()` above, and no `PreemptDisabledToken` exists in this test.
        unsafe { preemption_state.eager_resched_reenable() };
        expect_eq!(preemption_state.preempts_pending(), 0);
    }

    /// Mirror of C++ `test_blocking_clears_preempt_pending`: blocking clears pending bits.
    #[test]
    fn test_blocking_clears_preempt_pending() {
        // SAFETY: The current thread stays alive for the duration of this test, and
        // `PreemptionState` is all relaxed atomics; no `&Thread` is formed.
        let preemption_state = unsafe { &*current_preemption_state() };

        // It is OK to block while preemption is disabled. In this case, blocking
        // should clear a pending local preemption.
        preemption_state.preempt_disable();
        reschedule();
        expect_ne!(preemption_state.preempts_pending(), 0);
        {
            let _int_state = InterruptDisableGuard::new();
            let _ = sleep_relative(DurationMono::from_millis(10));
            // Read preempts_pending with interrupts disabled because otherwise an
            // interrupt handler could set it.
            expect_eq!(preemption_state.preempts_pending(), 0);
        }
        // SAFETY: `preemption_state` is the current thread's, this pairs with the
        // `preempt_disable()` above, and no `PreemptDisabledToken` exists in this test.
        unsafe { preemption_state.preempt_reenable() };

        // It is OK to block while eager rescheduling is disabled. In this case,
        // blocking should clear all pending preemptions.
        preemption_state.eager_resched_disable();
        reschedule();
        {
            let _int_state = InterruptDisableGuard::new();
            let _ = sleep_relative(DurationMono::from_millis(10));
            // Read preempts_pending with interrupts disabled because otherwise an
            // interrupt handler could set it.
            expect_eq!(preemption_state.preempts_pending(), 0);
        }
        // SAFETY: `preemption_state` is the current thread's, this pairs with the
        // `eager_resched_disable()` above, and no `PreemptDisabledToken` exists in this test.
        unsafe { preemption_state.eager_resched_reenable() };
    }

    /// Mirror of C++ `test_interrupt_preserves_preempt_pending`.
    //
    // Test that preempts_pending is preserved across an interrupt handler when
    // EagerReschedDisable is set and when the interrupt handler does not cause a
    // preemption. This tests the int_handler_start()/finish() routines rather than
    // the full interrupt handler.
    #[test]
    fn test_interrupt_preserves_preempt_pending() {
        // SAFETY: The current thread stays alive for the duration of this test, and
        // `PreemptionState` is all relaxed atomics; no `&Thread` is formed.
        let preemption_state = unsafe { &*current_preemption_state() };

        preemption_state.eager_resched_disable();
        {
            // Do this with interrupts disabled so that a real interrupt does not
            // clear preempts_pending.
            let _int_state = InterruptDisableGuard::new();
            reschedule();

            // Simulate an interrupt handler invocation.
            let mut state = IntHandlerSavedState::default();
            // SAFETY: The test runs on a valid current thread with interrupts disabled by
            // `_int_state`, and `int_handler_finish` is called below with the same `state`.
            unsafe { int_handler_start(&mut state) };
            expect_eq!(preemption_state.preempt_disable_count(), 1);
            // SAFETY: Pairs with the `int_handler_start` above, interrupts are still disabled,
            // and no `PreemptDisabledToken` exists in this test.
            let do_preempt = unsafe { int_handler_finish(&mut state) };

            expect_false!(do_preempt);
            expect_ne!(preemption_state.preempts_pending(), 0);
        }
        // SAFETY: `preemption_state` is the current thread's, this pairs with the
        // `eager_resched_disable()` above, and no `PreemptDisabledToken` exists in this test.
        unsafe { preemption_state.eager_resched_reenable() };
        expect_eq!(preemption_state.preempts_pending(), 0);
    }

    /// Timer callback used for testing.
    ///
    /// # Safety
    ///
    /// `arg` must point to the `AtomicBool` that `test_interrupt_with_preempt_disable` keeps alive
    /// until the timer has been cancelled, and this must run as a `Timer` callback.
    unsafe extern "C" fn timer_set_preempt_pending(
        _timer: *mut Timer,
        _now: zx_instant_mono_t,
        arg: *mut c_void,
    ) {
        // SAFETY: `arg` is the `AtomicBool` that `test_interrupt_with_preempt_disable` keeps
        // alive until the timer has been cancelled.
        let timer_ran = unsafe { &*arg.cast::<AtomicBool>() };

        // SAFETY: The interrupted thread is the current thread and stays alive for the callback;
        // `PreemptionState` is all relaxed atomics.
        unsafe {
            (*current_preemption_state()).preempt_set_pending(cpu_num_to_mask(curr_cpu_num()))
        };
        timer_ran.store(true, Ordering::SeqCst);
    }

    /// Mirror of C++ `test_interrupt_with_preempt_disable`.
    #[test]
    fn test_interrupt_with_preempt_disable() {
        // SAFETY: The current thread stays alive for the duration of this test, and
        // `PreemptionState` is all relaxed atomics; no `&Thread` is formed.
        let preemption_state = unsafe { &*current_preemption_state() };

        // Test that interrupt handlers honor PreemptDisable.
        //
        // We test that by setting a timer callback that will set
        // preempt_pending from inside an interrupt handler.  preempt_pending
        // should remain set after the interrupt handler returns.
        //
        // This assumes that timer_set() will run the callback on the same CPU
        // that we invoked it from.  This also assumes that we don't
        // accidentally call any blocking operations that cause our thread to
        // be rescheduled to another CPU.
        preemption_state.preempt_disable();
        let timer_ran = AtomicBool::new(false);
        stack_pin_init!(let timer = Timer::init(ZX_CLOCK_MONOTONIC));
        let deadline = Deadline::after_mono(DurationMono(zx_usec(100)), TimerSlack::none());
        // SAFETY: `timer` is stack-pinned and `timer_ran` outlives it: `_cancel` cancels the timer
        // before either goes out of scope (also on an early return from a failed assertion);
        // `timer_set_preempt_pending` is a valid timer callback.
        unsafe {
            timer.as_ref().set_deadline(
                &deadline,
                timer_set_preempt_pending,
                core::ptr::from_ref(&timer_ran).cast_mut().cast(),
            );
        }
        // Make sure the timer has fully completed prior to letting it go out of scope.
        let _cancel = zr::defer(|| {
            timer.cancel();
        });
        // Spin until timer_ran is set by the interrupt handler.
        while !timer_ran.load(Ordering::SeqCst) {
            libarch::r#yield();
        }
        expect_eq!(preemption_state.preempts_pending(), cpu_num_to_mask(curr_cpu_num()));
        // SAFETY: `preemption_state` is the current thread's, this pairs with the
        // `preempt_disable()` above, and no `PreemptDisabledToken` exists in this test.
        unsafe { preemption_state.preempt_reenable() };
    }

    /// Shared with the `waiter` thread of `test_local_preempt_pending`.
    struct Args {
        event: *const Event,
        started: AtomicBool,
    }

    extern "C" fn waiter(void_args: *mut c_void) -> i32 {
        // SAFETY: `void_args` is the `Args` that `setup_and_run_with` keeps alive (along with the
        // `Event` it points at) until it has joined this thread.
        let (args, event) = unsafe {
            let args = &*void_args.cast::<Args>();
            (args, &*args.event)
        };
        // Let the other thread know that we're up and running and then wait to be signaled.
        args.started.store(true, Ordering::SeqCst);
        let _ = event.wait_infinite();
        0
    }

    /// The common code used in all cases of `test_local_preempt_pending`.
    ///
    /// `setup_and_run_with` is used to setup test conditions and run the `func` test case.
    ///
    /// `func` receives an Event that it should signal to unblock the `waiter` thread (see above).
    fn setup_and_run_with(func: &dyn Fn(&Event) -> bool) -> bool {
        (subtest!(|func: &dyn Fn(&Event) -> bool| {
            // Make sure we restore this thread's affinity.
            // SAFETY: Threading is initialized by the time unit tests run.
            let current = unsafe { ThreadPtr::current() };
            // SAFETY: The current thread is alive for the duration of this test.
            let affinity = unsafe { current.get_cpu_affinity() };
            let _cleanup = zr::defer(move || {
                // SAFETY: The current thread is alive for the duration of this test.
                unsafe { current.set_cpu_affinity(affinity) };
            });

            stack_pin_init!(let event = Event::init_unsignaled());
            let args =
                Args { event: core::ptr::from_ref(&*event), started: AtomicBool::new(false) };

            let target_cpu = BOOT_CPU_ID;

            // Migrate the current thread to the target CPU and bind a |waiter| thread to the same
            // CPU.
            let mask = cpu_num_to_mask(target_cpu);
            // SAFETY: The current thread is alive for the duration of this test.
            unsafe { current.set_cpu_affinity(mask) };
            // SAFETY: `waiter` is a valid thread entry point, and `args` and `event` outlive the
            // thread, which `_cleanup_waiter` joins below.
            let t = unwrap_ok!(unsafe {
                create_with_priority(
                    c"test_local_preempt_pending".as_ptr(),
                    waiter,
                    core::ptr::from_ref(&args).cast_mut().cast(),
                    DEFAULT_PRIORITY,
                )
            });
            let _cleanup_waiter = zr::defer(|| {
                event.signal();
                // SAFETY: `t` is joined exactly once, here.
                let _ = unsafe { t.join(InstantMono::INFINITE) };
            });
            // SAFETY: `t` has not been joined yet.
            unsafe { t.set_cpu_affinity(mask) };

            // Start the |waiter| and spin until we know that it has started running and then
            // blocked.
            // SAFETY: `t` was just created and has not been resumed or joined yet.
            unsafe { t.resume() };
            loop {
                r#yield();
                // SAFETY: `t` has not been joined yet.  (`is_blocked` checks the scheduler state
                // under `t`'s lock, as the C++ `SingleChainLockGuard` scope does.)
                if args.started.load(Ordering::SeqCst) && unsafe { t.is_blocked() } {
                    break;
                }
            }

            // At this point we know the |waiter| is blocked on the event.
            expect_true!(func(&event));
        }))(func)
    }

    /// Unblocking a thread pinned to the current CPU marks the CPU for preemption.
    //
    // Verify that in certain contexts where preemption cannot immediately occur, unblocking a
    // thread pinned to the current CPU will mark the CPU for preemption.
    //
    // This test covers four cases:
    //
    // 1. preemption is disabled
    // 2. eager resched is disabled
    // 3. timeslice extension
    // 4. a spinlock is held
    //
    // See https://fxbug.dev/42051271 for motivation.
    #[test]
    fn test_local_preempt_pending() {
        // Now test each case using the common code above.

        // 1. Preemption disabled should cause a preemption event to become pending.
        expect_true!(setup_and_run_with(&subtest!(|event: &Event| {
            let _apd = AutoPreemptDisabler::new();
            // Unblock the |waiter|.  Because we've got preemption disabled, a preemption event
            // for the local CPU should become pending.
            event.signal();
            // SAFETY: The current thread stays alive for the duration of this test, and
            // `PreemptionState` is all relaxed atomics; no `&Thread` is formed.
            let pending = unsafe { (*current_preemption_state()).preempts_pending() };
            expect_ne!(0, pending);
            expect_true!((pending | cpu_num_to_mask(curr_cpu_num())) != 0);
        })));

        // 2. Eager resched disabled should cause a preemption event to become pending.
        expect_true!(setup_and_run_with(&subtest!(|event: &Event| {
            let _aerd = AutoEagerReschedDisabler::new();
            // Unblock the |waiter|.  Because we've got eager resched disabled (which implies
            // preempt disable), a preemption event for the local CPU should become pending.
            event.signal();
            // SAFETY: As in case 1.
            let pending = unsafe { (*current_preemption_state()).preempts_pending() };
            expect_ne!(0, pending);
            expect_true!((pending | cpu_num_to_mask(curr_cpu_num())) != 0);
        })));

        // 3. A timeslice extension should cause a preemption event to become pending.
        expect_true!(setup_and_run_with(&subtest!(|event: &Event| {
            let _guard = AutoExpiringPreemptDisabler::new(DurationMono::INFINITE);
            // Unblock the |waiter|.  Because we've got eager resched disabled (which implies
            // preempt disable), a preemption event for the local CPU should become pending.
            event.signal();
            // SAFETY: As in case 1.
            let pending = unsafe { (*current_preemption_state()).preempts_pending() };
            expect_ne!(0, pending);
            expect_true!((pending | cpu_num_to_mask(curr_cpu_num())) != 0);
        })));

        // 4. Holding a spinlock should cause a preemption event to become pending.
        expect_true!(setup_and_run_with(&subtest!(|event: &Event| {
            crate::ksync_kernel::declare_singleton_monitored_spinlock!(LocalLock);
            ksync::lock!(let _guard = LocalLock::get().lock_with(ksync::source_tag!()));
            // Unblock the |waiter|.  Because we're holding a spinlock, a preemption event for the
            // local CPU should become pending.
            event.signal();
            // SAFETY: As in case 1.
            let pending = unsafe { (*current_preemption_state()).preempts_pending() };
            expect_ne!(0, pending);
            expect_true!((pending | cpu_num_to_mask(curr_cpu_num())) != 0);
        })));
    }

    /// Mirror of C++ `test_evaluate_timeslice_extension`: extension activation and expiry.
    #[test]
    fn test_evaluate_timeslice_extension() {
        // Nothing preventing preemption.
        // SAFETY: The current thread stays alive for the duration of this test, and
        // `PreemptionState` is all relaxed atomics; no `&Thread` is formed.
        let preemption_state = unsafe { &*current_preemption_state() };
        expect_true!(preemption_state.preempt_is_enabled());
        expect_true!(preemption_state.evaluate_timeslice_extension());
        expect_true!(preemption_state.preempt_is_enabled());

        // Disabled (by count).
        {
            let _apd = AutoPreemptDisabler::new();
            expect_false!(preemption_state.preempt_is_enabled());
            expect_false!(preemption_state.evaluate_timeslice_extension());
            expect_false!(preemption_state.preempt_is_enabled());
        }
        expect_true!(preemption_state.preempt_is_enabled());

        // Disabled (by eager resched count).
        {
            let _aerd = AnnotatedAutoEagerReschedDisabler::new();
            expect_false!(preemption_state.preempt_is_enabled());
            expect_false!(preemption_state.evaluate_timeslice_extension());
            expect_false!(preemption_state.preempt_is_enabled());
        }
        expect_true!(preemption_state.preempt_is_enabled());

        // Disabled (by infinite timeslice extension).
        {
            let _guard = AutoExpiringPreemptDisabler::new(DurationMono::INFINITE);
            expect_false!(preemption_state.preempt_is_enabled());
            expect_false!(preemption_state.evaluate_timeslice_extension());
            expect_false!(preemption_state.preempt_is_enabled());
        }
        expect_true!(preemption_state.preempt_is_enabled());

        // In the tests below, the current thread will defer preemption for
        // EPSILON_DURATION and sleep for EPSILON_DURATION.  The only requirement for
        // correctness is that this value is greater than zero.  We use the value 1 to
        // minimize test runtime.
        const EPSILON_DURATION: DurationMono = DurationMono(1);

        // See that the timeslice extension expires.
        {
            let _guard = AutoExpiringPreemptDisabler::new(EPSILON_DURATION);
            // Note, we cannot reliably assert that preemption is disabled at this point
            // because a preemption request may have already occurred and
            // EPSILON_DURATION may have already elapsed.
            reschedule();
            let _ = sleep_relative(EPSILON_DURATION);
            expect_true!(preemption_state.evaluate_timeslice_extension());
            expect_true!(preemption_state.preempt_is_enabled());
        }
        expect_true!(preemption_state.preempt_is_enabled());

        // AutoPreemptDisabler inside an expired AutoExpiringPreemptDisabler.
        {
            let _guard1 = AutoExpiringPreemptDisabler::new(EPSILON_DURATION);
            let _guard2 = AutoPreemptDisabler::new();
            expect_false!(preemption_state.preempt_is_enabled());
            reschedule();
            let _ = sleep_relative(EPSILON_DURATION);
            expect_false!(preemption_state.evaluate_timeslice_extension());
            // Still false because of the APD.
            expect_false!(preemption_state.preempt_is_enabled());
        }
        expect_true!(preemption_state.preempt_is_enabled());

        // AutoEagerReschedDisabler inside an expired AutoExpiringPreemptDisabler.
        {
            let _guard1 = AutoExpiringPreemptDisabler::new(EPSILON_DURATION);
            let _guard2 = AnnotatedAutoEagerReschedDisabler::new();
            expect_false!(preemption_state.preempt_is_enabled());
            reschedule();
            let _ = sleep_relative(EPSILON_DURATION);
            expect_false!(preemption_state.evaluate_timeslice_extension());
            // Still false because of the AERD.
            expect_false!(preemption_state.preempt_is_enabled());
        }
        expect_true!(preemption_state.preempt_is_enabled());
        expect_eq!(preemption_state.preempts_pending(), 0);
    }

    /// An AutoPreemptDisabler inside a CriticalMutex does not clear the mutex's extension.
    //
    // Verify that an AutoPreemptDisabler inside a CriticalMutex with a non-expired
    // timeslice extension does not clear the CriticalMutex's extension.
    #[test]
    fn test_apd_in_critical_mutex() {
        // SAFETY: The current thread stays alive for the duration of this test, and
        // `PreemptionState` is all relaxed atomics; no `&Thread` is formed.
        let preemption_state = unsafe { &*current_preemption_state() };

        let mutex = CriticalMutex::new();
        expect_true!(preemption_state.preempt_is_enabled());

        {
            // Use an infinite timeslice extension so a preemption request and slow execution
            // (e.g. under emulation or sanitizers) cannot expire the extension mid-test.
            //
            // SAFETY: Kernel unit tests run in blockable thread context with no spinlocks held
            // and no `ChainLockTransaction` active, `mutex` is not held, and `_release` releases
            // it before `mutex` is dropped.
            let should_clear = unsafe { mutex.acquire(DurationMono::INFINITE) };
            let _release = zr::defer(|| {
                // SAFETY: Nothing in this block releases `mutex`, enters a non-blockable context,
                // or starts a `ChainLockTransaction`, so when `_release` drops `mutex` is still
                // held by the current thread with `should_clear` from `acquire` above. `mutex`
                // lives in the enclosing scope and is dropped only after `release` returns, and
                // holding `&mutex` across `release` is sound because `CriticalMutex` is
                // `#[repr(transparent)]` over `Mutex`, which has no `Freeze` bytes.
                unsafe { CriticalMutex::release(NonNull::from(&mutex), should_clear) };
            });

            expect_true!(should_clear);
            mutex.assert_held();
            expect_false!(preemption_state.preempt_is_enabled());
            expect_false!(preemption_state.evaluate_timeslice_extension());
            expect_false!(preemption_state.preempt_is_enabled());

            {
                let _apd = AutoPreemptDisabler::new();
                expect_false!(preemption_state.preempt_is_enabled());
                expect_false!(preemption_state.evaluate_timeslice_extension());
                expect_false!(preemption_state.preempt_is_enabled());
            }

            // Dropping `_apd` must not clear the mutex's non-expired timeslice extension.
            expect_false!(preemption_state.preempt_is_enabled());
        }
        expect_true!(preemption_state.preempt_is_enabled());
    }

    /// Holder for the `KMutex<TrackedCriticalMutex>` check in
    /// `test_critical_mutex_release_clears_timeslice_extension`.
    #[ksync::guarded]
    struct CriticalMutexHolder {
        #[mutex]
        mutex: ksync::KMutex<crate::ksync_kernel::TrackedCriticalMutex>,
    }

    /// Releasing a `CriticalMutex` clears its own timeslice extension and preserves an outer one.
    #[test]
    fn test_critical_mutex_release_clears_timeslice_extension() {
        // SAFETY: The current thread stays alive for the duration of this test, and
        // `PreemptionState` is all relaxed atomics; no `&Thread` is formed.
        let preemption_state = unsafe { &*current_preemption_state() };

        let mutex = CriticalMutex::new();

        expect_true!(preemption_state.preempt_is_enabled());
        // Acquire twice with an infinite timeslice extension so a preemption request and slow
        // execution cannot expire the extension mid-test, and check that the first release left
        // no extension behind that would prevent the second acquisition from setting its own.
        for _ in 0..2 {
            {
                // SAFETY: Kernel unit tests run in blockable thread context with no spinlocks
                // held and no `ChainLockTransaction` active, `mutex` is not held, and `_release`
                // releases it before the next iteration or dropping `mutex`.
                let should_clear = unsafe { mutex.acquire(DurationMono::INFINITE) };
                let _release = zr::defer(|| {
                    // SAFETY: Nothing in this block releases `mutex`, enters a non-blockable
                    // context, or starts a `ChainLockTransaction`, so when `_release` drops
                    // `mutex` is still held by the current thread with `should_clear` from
                    // `acquire` above. `mutex` lives outside the loop and is dropped only after
                    // `release` returns, and holding `&mutex` across `release` is sound because
                    // `CriticalMutex` is `#[repr(transparent)]` over `Mutex` (no `Freeze` bytes).
                    unsafe { CriticalMutex::release(NonNull::from(&mutex), should_clear) };
                });
                expect_true!(should_clear);
                expect_false!(preemption_state.preempt_is_enabled());
            }
            expect_true!(preemption_state.preempt_is_enabled());
        }

        // Acquiring and releasing a `KMutex<TrackedCriticalMutex>` while a timeslice extension is
        // already present must preserve the outer extension (`should_clear == false`).
        stack_pin_init!(let holder = pin_init!(CriticalMutexHolder {
            mutex <- ksync::KMutex::init(),
        }));
        {
            let _ext = AutoExpiringPreemptDisabler::new(DurationMono::INFINITE);
            {
                ksync::lock!(let _guard = holder.lock_mutex());
                expect_false!(preemption_state.preempt_is_enabled());
            }
            expect_false!(preemption_state.preempt_is_enabled());
        }
        expect_true!(preemption_state.preempt_is_enabled());

        // Acquiring and releasing a `KMutex<TrackedCriticalMutex>` without an outer extension must
        // not leave a timeslice extension behind. Do not assert `!preempt_is_enabled()` while
        // holding `_guard`, as its 150 us extension could expire under emulation.
        {
            ksync::lock!(let _guard = holder.lock_mutex());
        }
        expect_true!(preemption_state.preempt_is_enabled());
    }

    /// Mirror of C++ `test_flush_race`: reenabling with an inactive timeslice extension in place.
    #[test]
    fn test_flush_race() {
        // This test simulates a race condition where a preemption is requested (via IPI
        // or timer) concurrent with reenabling preemption / eager rescheduling while an
        // inactive timeslice extension is in place.
        // SAFETY: The current thread stays alive for the duration of this test, and
        // `PreemptionState` is all relaxed atomics; no `&Thread` is formed.
        let preemption_state = unsafe { &*current_preemption_state() };
        expect_true!(preemption_state.preempt_is_enabled());

        // In each block below, dropping `_guard` clears the extension with the counts at zero and
        // so flushes the pending local bit the block left behind, as in C++.

        // Test PreemptReenable.
        {
            let _guard = AutoExpiringPreemptDisabler::new(DurationMono::INFINITE);
            let curr_mask = cpu_num_to_mask(curr_cpu_num());
            {
                let _apd = AutoPreemptDisabler::new();
                expect_false!(preemption_state.preempt_is_enabled());

                // We'll simulate a race by marking the current CPU as pending for
                // preemption without going through the normal PreemptSetPending path
                // because we want to test the behavior when the extension is
                // inactive, and PreemptSetPending will activate it.
                preemption_state.preempts_pending_add(curr_mask);
                // When we leave this scope and reenable preemption, we'd better not flush.
            }
            expect_false!(preemption_state.preempt_is_enabled());
            // See that we did not flush.
            expect_eq!(curr_mask, preemption_state.preempts_pending());
        }

        // Test PreemptReenableDelayFlush.
        {
            let _guard = AutoExpiringPreemptDisabler::new(DurationMono::INFINITE);
            let curr_mask = cpu_num_to_mask(curr_cpu_num());
            let should_preempt = {
                let _irqd = InterruptDisableGuard::new();
                crate::arch_rs::set_blocking_disallowed(true);
                let _cleanup = zr::defer(|| crate::arch_rs::set_blocking_disallowed(false));
                preemption_state.preempt_disable();
                preemption_state.preempts_pending_add(curr_mask);
                // SAFETY: `preemption_state` is the current thread's state, interrupts are
                // disabled and blocking is disallowed, this pairs with the `preempt_disable()`
                // just above, and no `PreemptDisabledToken` exists in this test.
                unsafe { preemption_state.preempt_reenable_delay_flush() }
            };
            expect_false!(preemption_state.preempt_is_enabled());
            expect_false!(should_preempt);
        }

        // Test EagerReschedReenable.
        {
            let _guard = AutoExpiringPreemptDisabler::new(DurationMono::INFINITE);
            let curr_mask = cpu_num_to_mask(curr_cpu_num());
            {
                let _aerd = AnnotatedAutoEagerReschedDisabler::new();
                expect_false!(preemption_state.preempt_is_enabled());
                preemption_state.preempts_pending_add(CPU_MASK_ALL);
            }
            expect_false!(preemption_state.preempt_is_enabled());
            // See that we flushed the remote CPUs, but not the local.
            expect_eq!(curr_mask, preemption_state.preempts_pending());
        }

        expect_true!(preemption_state.preempt_is_enabled());
        expect_eq!(preemption_state.preempts_pending(), 0);
        expect_false!(crate::arch_rs::blocking_disallowed());
    }

    /// Verify that it's legal to call preempt while holding a spinlock.
    //
    // This is a regression test for https://fxbug.dev/473600952.
    #[test]
    fn test_preempt_with_spinlock() {
        crate::ksync_kernel::declare_singleton_monitored_spinlock!(SpinlockForTest);

        {
            ksync::lock!(let _guard = SpinlockForTest::get().lock_with(ksync::source_tag!()));
            preempt();
            // SAFETY: The current thread stays alive for the duration of this test, and
            // `PreemptionState` is all relaxed atomics; no `&Thread` is formed.
            let pending = unsafe { (*current_preemption_state()).preempts_pending() };
            assert_ne!(0, pending & cpu_num_to_mask(curr_cpu_num()));
        }
    }
}
