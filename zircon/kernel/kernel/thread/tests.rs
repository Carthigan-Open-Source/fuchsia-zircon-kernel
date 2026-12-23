// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

/// Unit tests for Thread.
#[unittest::suite(name = "thread")]
mod tests {
    use super::super::current::{
        MAX_SLEEP_SLACK, MIN_SLEEP_SLACK, ScopedMemoryAllocationDisabled, ScopedMemoryStall,
        accessed_fault, current_get, current_memory_allocation_state, current_runtime, page_fault,
        reschedule, sleep, sleep_etc, sleep_interruptible, sleep_relative, sleep_slack, soft_fault,
        soft_fault_in_range, r#yield,
    };
    use super::super::dump::{
        current_get_backtrace, current_get_backtrace_with_fp, thread_state_to_str,
    };
    use super::super::handle::{NewThreadHandle, ThreadBuilder, ThreadHandle, TimedOut};
    use super::super::init::format_cpu_name;
    use super::super::lifecycle::{
        DEFAULT_PRIORITY, HIGH_PRIORITY, LOW_PRIORITY, create_etc, create_with_priority,
        current_exit,
    };
    use super::super::locked::{ThreadLockGuard, thread_lock_guard};
    use super::super::preempt::eager_resched_disable_count;
    use super::super::{
        ContextSwitchFn, MigrateFn, MigrateStage, THREAD_DETACHED_EXIT_COUNT, Thread, ThreadPtr,
        ThreadStallState, ZX_ERR_INTERNAL_INTR_KILLED, ZX_ERR_INTERNAL_INTR_RETRY,
        thread_id_to_thread_slow,
    };
    use crate::arch_rs::{curr_cpu_num, enable_ints};
    use crate::backtrace::Backtrace;
    use crate::kconcurrent::{
        ChainLockProof, ChainLockTransaction, ChainLocked, DONE, IRQ_SAVE_OPTION, OwnerGuard,
        SingleChainLockGuard, clt_tag, single_chain_lock_guard_owned,
    };
    use crate::kernel::auto_preempt_disabler::{
        AnnotatedAutoEagerReschedDisabler, AnnotatedAutoPreemptDisabler, AutoPreemptDisabler,
    };
    use crate::kernel::deadline::{Deadline, TimerSlack};
    use crate::kernel::event::Event;
    use crate::kernel::mp::{CPU_MASK_ALL, INVALID_CPU, cpu_num_to_mask, get_online_mask};
    use crate::kernel::owned_wait_queue::{DefaultWakeHooks, OwnedWaitQueue};
    use crate::kernel::scheduler::{Scheduler, peek_active_mask, trampoline_lock_handoff};
    use crate::kernel::scheduler_state::{SchedulerStateBaseProfile, ThreadStateKind};
    use crate::kernel::spinlock::SpinLock;
    use crate::kernel::types::{
        BOOT_CPU_ID, cpu_mask_t, cpu_num_t, highest_cpu_set, lowest_cpu_set,
    };
    use crate::kernel::wait_queue::{
        BlockedThreadTreeTag, Interruptible, MinRelativeDeadlineTraits, PRIMARY_KEY_ZERO,
        ResourceOwnership,
    };
    use crate::platform_rs::timer::{DurationMono, InstantMono, current_mono_time};
    use core::cell::{Cell, RefCell};
    use core::ffi::{CStr, c_void};
    use core::marker::{PhantomData, PhantomPinned};
    use core::mem::DropGuard;
    use core::pin::Pin;
    use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, AtomicU64, Ordering};
    use fbl::{WavlTreeAugmentedInvariantObserverTraits, WavlTreeContainable, WavlTreeKeyable};
    use kalloc::prelude::*;
    use kprint::kprintln;
    use pin_init::{PinInit, pin_data, pinned_drop};
    use rand::rngs::SmallRng;
    use rand::{RngExt as _, SeedableRng as _};
    use unittest::{
        assert_eq, assert_false, assert_gt, assert_ne, assert_true, expect_eq, expect_err,
        expect_false, expect_ge, expect_ne, expect_ok, expect_true, unwrap_ok, unwrap_some,
    };
    use zx_status::Status;
    use zx_types::{ZX_ERR_BAD_STATE, ZX_ERR_TIMED_OUT, ZX_KOID_INVALID, ZX_MAX_NAME_LEN, ZX_OK};

    /// Verifies AnnotatedAutoEagerReschedDisabler and ThreadPtr accessors on the current thread.
    #[test]
    fn eager_resched_disabler_and_thread_accessors() {
        let base_count = eager_resched_disable_count();
        {
            let mut disabler = AnnotatedAutoEagerReschedDisabler::new();
            assert_eq!(eager_resched_disable_count(), base_count + 1);
            disabler.enable();
            assert_eq!(eager_resched_disable_count(), base_count);
            // A second `enable` is a no-op.
            disabler.enable();
            assert_eq!(eager_resched_disable_count(), base_count);

            let _default_disabler = AnnotatedAutoEagerReschedDisabler::default();
            assert_eq!(eager_resched_disable_count(), base_count + 1);
        }
        assert_eq!(eager_resched_disable_count(), base_count);

        // SAFETY: Called in a running kernel test thread context.
        let current = unsafe { ThreadPtr::current() };
        // SAFETY: `current` points to the valid current thread.
        let _tid = unsafe { current.tid() };
        // SAFETY: `current` points to the valid current thread.
        let _user_thread: *mut crate::object::ThreadDispatcher =
            unsafe { current.user_thread_raw() };

        // SAFETY: `current` points to the valid current thread.
        let flow1 = unsafe { current.take_next_lock_flow_id() };
        // SAFETY: `current` points to the valid current thread.
        let flow_obs = unsafe { current.lock_flow_id() };
        assert_eq!(flow1, flow_obs);

        // SAFETY: `current` points to the valid current thread.
        let flow2 = unsafe { current.take_next_lock_flow_id() };
        assert_ne!(flow1, flow2);

        {
            // SAFETY: `current` points to the valid current thread, which outlives `lock`.
            let lock = unsafe { current.get_lock() };
            let (held, tx_token) = SingleChainLockGuard::scope(
                IRQ_SAVE_OPTION,
                lock,
                clt_tag!("thread_rust_test"),
                |guard| (lock.is_held(guard.token()), guard.transaction().token()),
            );
            assert_true!(held);
            // Another CPU may transiently acquire the live running thread's lock once released, so
            // verify our transaction's unique token no longer holds it rather than `is_unlocked()`.
            assert_false!(lock.is_held_by_token(tx_token));
        }
    }

    /// Verifies `ThreadLockGuard::proof` and `OwnerGuard::<Thread>` on the current `Thread`.
    #[test]
    fn thread_lock_proof_and_owner_guard() {
        let current_ptr = current_get();
        // SAFETY: `current_ptr` is non-null, aligned, and points to the live running `Thread` for
        // the duration of this test. `Thread::lock_ptr` projects only the interior-mutable
        // `ClassedChainLock` field without forming a whole-struct `&Thread`.
        let current_lock = unsafe { &*Thread::lock_ptr(current_ptr) };

        let (guard_thread, guard_token, guard_held, guard_owner_matches) = {
            thread_lock_guard!(
                guard,
                // SAFETY: `current_ptr` stays live past this scope, no CLT is active, and we do
                // not block.
                unsafe {
                    ThreadLockGuard::target(current_ptr, clt_tag!("thread_lock_guard_proof"))
                }
            );
            let thread = guard.thread();
            // SAFETY: `thread_lock_guard!` disables interrupts and registers its stack-pinned
            // `ChainLockTransaction` as active on this CPU; by `PerCpu::set_active_cl_transaction`
            // contract, the returned pointer is aligned, initialized, dereferenceable, and free of
            // mutable aliases while interrupts remain disabled.
            let tx_token =
                ChainLockTransaction::active().map(|active| unsafe { active.as_ref().token() });
            let held = tx_token.is_some_and(|tok| current_lock.is_held_by_token(tok));
            let owner_matches = core::ptr::eq(guard.proof().owner(), current_ptr);
            (thread, tx_token, held, owner_matches)
        };
        let guard_token = unwrap_some!(guard_token);
        expect_eq!(guard_thread, current_ptr);
        expect_true!(guard_held);
        expect_true!(guard_owner_matches);
        // Another CPU may transiently acquire the live running thread's lock once released, so
        // verify our transaction's unique token no longer holds it rather than `is_unlocked()`.
        expect_false!(current_lock.is_held_by_token(guard_token));

        let (scope_held, scope_owner_matches, scope_token) = {
            let _preempt = AutoPreemptDisabler::new();
            // SAFETY: `current_ptr` is non-null, aligned, and points to the initialized, live
            // running `Thread` with no `&mut Thread` aliases. Preemption is disabled by
            // `_preempt`, nothing in this block enters the scheduler, and `current` does not
            // escape this block, so no whole-struct `&Thread` is live across a scheduler entry.
            let current: &Thread = unsafe { &*current_ptr };
            single_chain_lock_guard_owned!(
                scope,
                current,
                IRQ_SAVE_OPTION,
                clt_tag!("thread_owned_scope")
            );
            let held = current.lock().is_held(scope.token());
            let tx_token = scope.transaction().token();
            let owner_matches = core::ptr::eq(scope.proof().owner(), current_ptr);
            (held, owner_matches, tx_token)
        };
        expect_true!(scope_held);
        expect_true!(scope_owner_matches);
        expect_false!(current_lock.is_held_by_token(scope_token));

        let mut held = false;
        let mut owner_matches = false;
        let mut released_in_tx = false;
        ChainLockTransaction::until_done(
            IRQ_SAVE_OPTION,
            clt_tag!("thread_owner_guard"),
            |token| {
                {
                    // SAFETY: `current_ptr` is non-null, aligned, and points to the initialized,
                    // live running `Thread` with no `&mut Thread` aliases. Interrupts are disabled
                    // by `IRQ_SAVE_OPTION` and nothing here enters the scheduler, while `current`
                    // is re-formed on each `until_done` attempt and ends before the closure
                    // returns, so no whole-struct `&Thread` is live across a scheduler entry or
                    // across the IRQ-enabled `relax()` between attempts.
                    let current: &Thread = unsafe { &*current_ptr };
                    let mut guard = OwnerGuard::new(current, token);
                    ChainLockTransaction::finalize(token);
                    held = guard.is_held() && current.lock().is_held(token);
                    owner_matches = core::ptr::eq(guard.proof().owner(), current_ptr);
                    guard.release();
                }
                // Check release against this transaction's token rather than `is_unlocked()`,
                // since another CPU may transiently acquire the running thread's lock once free.
                released_in_tx = !current_lock.is_held(token);
                DONE
            },
        );
        expect_true!(held);
        expect_true!(owner_matches);
        expect_true!(released_in_tx);
    }

    /// Verifies the `ChainLockProof<'_, Thread>` accessors on the (unblocked) running thread.
    #[test]
    fn thread_proof_guarded_fields() {
        let current_ptr = current_get();
        // SAFETY: `current_ptr` is non-null, aligned, and points to the live running `Thread` for
        // the duration of this test. `Thread::lock_ptr` projects only the interior-mutable
        // `ClassedChainLock` field without forming a whole-struct `&Thread`.
        let current_lock = unsafe { &*Thread::lock_ptr(current_ptr) };
        // The lock is the `ChainLockable` base subobject, so it lives at the thread's address.
        expect_eq!(core::ptr::from_ref(current_lock).addr(), current_ptr.addr());
        let (canary_valid, sig_ok, sig_mask0_ok, sig_mask_max_ok) = {
            let _preempt = AutoPreemptDisabler::new();
            // SAFETY: `current_ptr` is non-null, aligned, and points to the initialized, live
            // running `Thread` with no `&mut Thread` aliases. Preemption is disabled by
            // `_preempt`, nothing in this block enters the scheduler, and `current` does not
            // escape this block, so no whole-struct `&Thread` is live across a scheduler entry.
            let current: &Thread = unsafe { &*current_ptr };
            let canary_valid = current.canary.valid();
            current.assert_canary();
            (
                canary_valid,
                current.check_kill_or_suspend_signal().is_ok(),
                current.check_kill_or_suspend_signal_mask(0).is_ok(),
                current.check_kill_or_suspend_signal_mask(u32::MAX).is_ok(),
            )
        };
        expect_true!(canary_valid);
        expect_true!(sig_ok);
        expect_true!(sig_mask0_ok);
        expect_true!(sig_mask_max_ok);

        let mut running = false;
        let mut state_transitions_match = false;
        let mut not_blocked = false;
        let mut interruptible = Interruptible::Yes;
        let mut no_owned_wait_queues = false;
        let mut can_own_wait_queues = false;
        let mut user_state_saved = true;
        let mut migrate_pending = true;
        let mut policy_exception = (u32::MAX, u32::MAX);
        let mut released_in_tx = false;
        ChainLockTransaction::until_done(
            IRQ_SAVE_OPTION,
            clt_tag!("thread_proof_guarded_fields"),
            |token| {
                {
                    // SAFETY: `current_ptr` is non-null, aligned, and points to the initialized,
                    // live running `Thread` with no `&mut Thread` aliases. Interrupts are disabled
                    // by `IRQ_SAVE_OPTION` and nothing here enters the scheduler, while `current`
                    // is re-formed on each `until_done` attempt and ends before the closure
                    // returns, so no whole-struct `&Thread` is live across a scheduler entry or
                    // across the IRQ-enabled `relax()` between attempts.
                    let current: &Thread = unsafe { &*current_ptr };
                    let mut guard = OwnerGuard::new(current, token);
                    ChainLockTransaction::finalize(token);
                    let mut proof = guard.proof();

                    let orig_state = proof.state();
                    running = orig_state == ThreadStateKind::Running;
                    proof.set_blocked();
                    let blocked_ok = proof.state() == ThreadStateKind::Blocked;
                    proof.set_blocked_read_lock();
                    let blocked_read_ok = proof.state() == ThreadStateKind::BlockedReadLock;
                    proof.set_sleeping();
                    let sleeping_ok = proof.state() == ThreadStateKind::Sleeping;
                    proof.set_state(orig_state);
                    state_transitions_match =
                        blocked_ok && blocked_read_ok && sleeping_ok && proof.state() == orig_state;

                    // `ThreadState` members (wait_queue.rs accessors).
                    let wq_state = proof.wait_queue_state();
                    not_blocked = !wq_state.in_wait_queue(proof.token())
                        && wq_state.blocking_wait_queue(proof.token()).is_none();
                    // `blocked_status` keeps the last wake status until the next block, so only
                    // check that it reads back.
                    let _ = wq_state.blocked_status(proof.token());
                    interruptible = wq_state.interruptible(proof.token());

                    // `Thread` members.
                    no_owned_wait_queues = proof.owned_wait_queues().is_empty()
                        && proof.owned_wait_queues_mut().is_empty();
                    can_own_wait_queues = proof.can_own_wait_queues();
                    user_state_saved = proof.user_state_saved();
                    migrate_pending = proof.migrate_pending();
                    policy_exception =
                        (proof.extra_policy_exception_code(), proof.extra_policy_exception_data());

                    // Writing the current values back through the `_mut` accessors leaves the
                    // thread unchanged.
                    *proof.extra_policy_exception_code_mut() = policy_exception.0;
                    *proof.extra_policy_exception_data_mut() = policy_exception.1;
                    *proof.can_own_wait_queues_mut() = can_own_wait_queues;
                    *proof.user_state_saved_mut() = user_state_saved;
                    *proof.migrate_pending_mut() = migrate_pending;
                    guard.release();
                }
                // Check release against this transaction's token rather than `is_unlocked()`,
                // since another CPU may transiently acquire the running thread's lock once free.
                released_in_tx = !current_lock.is_held(token);
                DONE
            },
        );
        expect_true!(running);
        expect_true!(state_transitions_match);
        expect_true!(not_blocked);
        expect_eq!(interruptible, Interruptible::No);
        expect_true!(no_owned_wait_queues);
        expect_true!(can_own_wait_queues);
        expect_false!(user_state_saved);
        expect_false!(migrate_pending);
        expect_eq!(policy_exception.0, 0);
        expect_eq!(policy_exception.1, 0);
        expect_true!(released_in_tx);
    }

    /// Verifies WAVL tree traits and `MinRelativeDeadlineTraits` on an unqueued `Thread`.
    #[test]
    fn wavl_tree_traits_on_thread() {
        let current_ptr = current_get();
        // SAFETY: `current_get()` returns a valid pointer to the running thread, which stays alive
        // for the duration of this test.
        let current: &Thread = unsafe { &*current_ptr };

        // The running test thread is not in any wait queue.
        let node = <Thread as WavlTreeContainable<Thread, BlockedThreadTreeTag>>::get_node(current);
        expect_false!(node.in_container());

        let mut key: (InstantMono, usize) = (InstantMono::INFINITE, 0);
        let mut node_deadline = DurationMono::ZERO;
        let mut subtree_deadline = DurationMono::ZERO;
        ChainLockTransaction::until_done(
            IRQ_SAVE_OPTION,
            clt_tag!("wavl_tree_traits_on_thread"),
            |token| {
                let mut guard = OwnerGuard::new(current, token);
                ChainLockTransaction::finalize(token);
                let _proof = guard.proof();
                // SAFETY: The current thread is not in any wait queue and we hold its lock, which
                // satisfies the synchronization preconditions of the WAVL tree trait hooks.
                unsafe {
                    key = <Thread as WavlTreeKeyable<(InstantMono, usize)>>::get_key(current);
                    node_deadline = MinRelativeDeadlineTraits::get_node_value(current);
                    subtree_deadline = MinRelativeDeadlineTraits::get_subtree_value(current);
                }
                guard.release();
                DONE
            },
        );
        // `WaitQueueCollection::Remove` only resets the sort key in debug builds, so a thread
        // that has blocked before may carry a stale key in release builds.
        if cfg!(debug_assertions) {
            expect_eq!(key.0.0, PRIMARY_KEY_ZERO.0);
        }
        expect_eq!(key.1, current_ptr.addr());
        // The running test thread has a fair profile, so its relative deadline is `INFINITE`.
        expect_eq!(node_deadline.0, DurationMono::INFINITE.0);
        expect_eq!(subtree_deadline.0, DurationMono::INFINITE.0);
        expect_eq!(
            MinRelativeDeadlineTraits::combine_values(
                DurationMono::from_millis(10),
                DurationMono::INFINITE
            )
            .0,
            DurationMono::from_millis(10).0
        );
    }

    /// Shared with a helper thread that waits on `event` until `deadline` (monotonic) and exits
    /// with `retcode`, or with the raw status `wait` returned on failure.
    struct WaitCtx {
        event: *const Event,
        deadline: InstantMono,
        retcode: i32,
    }

    impl WaitCtx {
        /// A generous but finite deadline, so a failed test self-terminates via the wait queue's
        /// timeout instead of wedging the join.
        fn ten_seconds(event: &Event) -> Self {
            Self {
                event: core::ptr::from_ref(event),
                deadline: InstantMono(current_mono_time().0 + 10 * 1_000_000_000),
                retcode: zx_types::ZX_OK,
            }
        }
    }

    extern "C" fn wait_entry(arg: *mut c_void) -> i32 {
        // SAFETY: `arg` is the `WaitCtx` the spawning test keeps alive until it joins us.
        let ctx = unsafe { &*arg.cast::<WaitCtx>() };
        // SAFETY: As above for the event the context points at.
        let event = unsafe { &*ctx.event };
        match event.wait_deadline(ctx.deadline, super::super::Interruptible::No) {
            Ok(()) => ctx.retcode,
            Err(status) => status.into_raw(),
        }
    }

    /// Waits for `waiter` to enter `THREAD_BLOCKED` in a wait queue.
    fn wait_until_blocked(waiter: super::super::ThreadPtr) -> bool {
        for _ in 0..5000 {
            // SAFETY: Callers have not joined `waiter` yet.
            if unsafe { waiter.is_blocked() } {
                return true;
            }
            let _ = super::super::sleep_relative(DurationMono(1_000_000)); // 1ms
        }
        false
    }

    /// A helper thread parked in `ctx`'s event queue. Its `Thread` can be inspected and poked
    /// through [`ParkedWaiter::thread`] while it sits there; it is signaled and joined exactly
    /// once, either by [`ParkedWaiter::join`] or on drop, so an early test return never leaves
    /// it live.
    struct ParkedWaiter<'a> {
        ctx: &'a WaitCtx,
        thread: Option<super::super::ThreadPtr>,
    }

    impl<'a> ParkedWaiter<'a> {
        /// Spawns the waiter and waits for it to block; `None` if either step fails.
        fn spawn(ctx: &'a WaitCtx) -> Option<Self> {
            // SAFETY: `ctx` outlives the thread, which `join`/`Drop` joins.
            let thread = unsafe {
                super::super::spawn(
                    c"thread_rust_waiter".as_ptr(),
                    wait_entry,
                    core::ptr::from_ref(ctx).cast_mut().cast(),
                )
            }
            .ok()?;
            let waiter = Self { ctx, thread: Some(thread) };
            wait_until_blocked(thread).then_some(waiter)
        }

        fn thread(&self) -> &super::super::Thread {
            // SAFETY: The waiter has not been joined (it is still in `self.thread`), so its
            // `Thread` is alive for as long as `self` is borrowed.
            unsafe { &*self.ptr().as_ptr() }
        }

        fn ptr(&self) -> super::super::ThreadPtr {
            self.thread.expect("only `join`/`joined_elsewhere` take the thread, consuming self")
        }

        /// Gives up the waiter without joining it, because some other thread already did.
        fn joined_elsewhere(mut self) {
            self.thread = None;
        }

        /// Opens the event and joins the waiter, returning its exit status.
        fn join(mut self) -> Result<i32, zx_status::Status> {
            let thread = self.thread.take().expect("only `join` takes the thread");
            // SAFETY: `self.event` outlives `self`.
            unsafe { &*self.ctx.event }.signal();
            // SAFETY: The thread was taken out of `self.thread`, so it is joined exactly once.
            unsafe { thread.join(InstantMono::INFINITE) }
        }
    }

    impl Drop for ParkedWaiter<'_> {
        fn drop(&mut self) {
            if let Some(thread) = self.thread.take() {
                // SAFETY: `self.event` outlives `self`.
                unsafe { &*self.ctx.event }.signal();
                // SAFETY: The thread was taken out of `self.thread`, so it is joined exactly once.
                let _ = unsafe { thread.join(InstantMono::INFINITE) };
            }
        }
    }

    /// Verifies the flag getters and setters on a parked helper thread, restoring its flags.
    // A helper is used rather than the running thread because a blocked thread's flags are not
    // concurrently modified by other systems, while the running thread's might be. Toggling
    // `FREE_STRUCT`, `IDLE`, and `DETACHED` here is safe because `waiter` is parked on `event` and
    // neither exits nor is scheduled until `waiter.join()`, after every flag is restored.
    #[test]
    fn test_thread_flags() {
        pin_init::stack_pin_init!(let event = Event::init_unsignaled());
        let ctx = WaitCtx { deadline: InstantMono::INFINITE, ..WaitCtx::ten_seconds(&event) };
        let waiter = ParkedWaiter::spawn(&ctx);
        assert_true!(waiter.is_some(), "failed to spawn and park the waiter");
        let waiter = waiter.expect("checked above");
        let thread = waiter.thread();
        let saved = thread.flags();
        // Put every bit back however the test exits.
        let _restore = zr::defer(|| {
            // SAFETY: Restores the parked waiter's original flags before `waiter` is dropped.
            unsafe {
                thread.set_free_struct(saved & super::super::THREAD_FLAG_FREE_STRUCT != 0);
                thread.set_idle(saved & super::super::THREAD_FLAG_IDLE != 0);
                thread.set_detached(saved & super::super::THREAD_FLAG_DETACHED != 0);
            }
            thread.set_vcpu(saved & super::super::THREAD_FLAG_VCPU != 0);
        });

        expect_false!(thread.is_idle());
        // SAFETY: `thread` is a valid `Thread`.
        expect_false!(unsafe { Thread::is_idle_ptr(core::ptr::from_ref(thread)) });

        // SAFETY: `waiter` is parked in `event` and all flags are restored before it wakes/exits.
        unsafe { thread.set_free_struct(true) };
        expect_true!(thread.free_struct());
        expect_true!(thread.flags() & super::super::THREAD_FLAG_FREE_STRUCT != 0);
        // SAFETY: As above.
        unsafe { thread.set_free_struct(false) };
        expect_false!(thread.free_struct());
        // SAFETY: As above.
        unsafe { thread.set_free_struct(saved & super::super::THREAD_FLAG_FREE_STRUCT != 0) };
        expect_eq!(thread.free_struct(), saved & super::super::THREAD_FLAG_FREE_STRUCT != 0);

        // SAFETY: As above.
        unsafe { thread.set_idle(true) };
        expect_true!(thread.is_idle());
        // SAFETY: `thread` is a valid `Thread`.
        expect_true!(unsafe { Thread::is_idle_ptr(core::ptr::from_ref(thread)) });
        expect_true!(thread.flags() & super::super::THREAD_FLAG_IDLE != 0);
        // SAFETY: As above.
        unsafe { thread.set_idle(false) };
        expect_false!(thread.is_idle());
        // SAFETY: `thread` is a valid `Thread`.
        expect_false!(unsafe { Thread::is_idle_ptr(core::ptr::from_ref(thread)) });
        // SAFETY: As above.
        unsafe { thread.set_idle(saved & super::super::THREAD_FLAG_IDLE != 0) };
        expect_eq!(thread.is_idle(), saved & super::super::THREAD_FLAG_IDLE != 0);

        thread.set_vcpu(true);
        expect_true!(thread.vcpu());
        expect_true!(thread.flags() & super::super::THREAD_FLAG_VCPU != 0);
        thread.set_vcpu(false);
        expect_false!(thread.vcpu());
        thread.set_vcpu(saved & super::super::THREAD_FLAG_VCPU != 0);
        expect_eq!(thread.vcpu(), saved & super::super::THREAD_FLAG_VCPU != 0);

        // SAFETY: As above.
        unsafe { thread.set_detached(true) };
        expect_true!(thread.detached());
        expect_true!(thread.flags() & super::super::THREAD_FLAG_DETACHED != 0);
        // SAFETY: As above.
        unsafe { thread.set_detached(false) };
        expect_false!(thread.detached());
        // SAFETY: As above.
        unsafe { thread.set_detached(saved & super::super::THREAD_FLAG_DETACHED != 0) };
        expect_eq!(thread.detached(), saved & super::super::THREAD_FLAG_DETACHED != 0);

        expect_eq!(thread.flags(), saved);
        drop(_restore);
        expect_eq!(waiter.join().unwrap_or(ZX_ERR_BAD_STATE), ZX_OK);
    }

    /// Verifies the signal accessors and `check_kill_or_suspend_signal` on a parked helper thread.
    #[test]
    fn test_thread_signals() {
        pin_init::stack_pin_init!(let event = Event::init_unsignaled());
        let ctx = WaitCtx::ten_seconds(&event);
        let waiter = ParkedWaiter::spawn(&ctx);
        assert_true!(waiter.is_some(), "failed to spawn and park the waiter");
        let waiter = waiter.expect("checked above");
        let thread = waiter.thread();
        let initial = thread.signals();
        expect_ok!(thread.check_kill_or_suspend_signal());

        thread.set_signals(super::super::THREAD_SIGNAL_KILL);
        expect_true!(thread.signals() & super::super::THREAD_SIGNAL_KILL != 0);
        expect_err!(
            thread.check_kill_or_suspend_signal(),
            super::super::ZX_ERR_INTERNAL_INTR_KILLED
        );
        thread.clear_signals(super::super::THREAD_SIGNAL_KILL);
        expect_true!(thread.signals() & super::super::THREAD_SIGNAL_KILL == 0);

        thread.set_signals(super::super::THREAD_SIGNAL_SUSPEND);
        expect_err!(
            thread.check_kill_or_suspend_signal(),
            super::super::ZX_ERR_INTERNAL_INTR_RETRY
        );
        expect_err!(
            thread.check_kill_or_suspend_signal_mask(0),
            super::super::ZX_ERR_INTERNAL_INTR_RETRY
        );
        expect_ok!(thread.check_kill_or_suspend_signal_mask(super::super::THREAD_SIGNAL_SUSPEND));

        // When both KILL and SUSPEND are raised, KILL takes precedence unless masked.
        thread.set_signals(super::super::THREAD_SIGNAL_KILL);
        expect_err!(
            thread.check_kill_or_suspend_signal(),
            super::super::ZX_ERR_INTERNAL_INTR_KILLED
        );
        expect_err!(
            thread.check_kill_or_suspend_signal_mask(super::super::THREAD_SIGNAL_SUSPEND),
            super::super::ZX_ERR_INTERNAL_INTR_KILLED
        );
        expect_err!(
            thread.check_kill_or_suspend_signal_mask(super::super::THREAD_SIGNAL_KILL),
            super::super::ZX_ERR_INTERNAL_INTR_RETRY
        );
        expect_ok!(thread.check_kill_or_suspend_signal_mask(
            super::super::THREAD_SIGNAL_KILL | super::super::THREAD_SIGNAL_SUSPEND
        ));
        thread
            .clear_signals(super::super::THREAD_SIGNAL_KILL | super::super::THREAD_SIGNAL_SUSPEND);
        expect_ok!(thread.check_kill_or_suspend_signal());
        expect_eq!(thread.signals(), initial);

        expect_eq!(waiter.join().unwrap_or(ZX_ERR_BAD_STATE), ZX_OK);
    }

    /// Verifies `set_name` truncation and zero-fill on the current thread, restoring its name.
    #[test]
    fn test_thread_name() {
        let current_ptr = super::super::current_get();
        // SAFETY: `current_get()` returns a valid pointer to the running thread, which stays alive
        // for the duration of this test.
        let current: &super::super::Thread = unsafe { &*current_ptr };
        let saved = current.name();
        let _restore = zr::defer(|| {
            current.set_name(saved.as_bytes());
        });

        current.set_name(b"short");
        let mut expected = [0u8; ZX_MAX_NAME_LEN];
        expected[..5].copy_from_slice(b"short");
        let mut buf = [0u8; ZX_MAX_NAME_LEN];
        current.name_bytes(&mut buf);
        expect_true!(buf == expected);
        let mut ptr_buf = [0u8; ZX_MAX_NAME_LEN];
        // SAFETY: `current_ptr` points to the live current thread.
        unsafe { Thread::name_bytes_ptr(current_ptr, &mut ptr_buf) };
        expect_true!(ptr_buf == expected);
        // SAFETY: `current_ptr` points to the live current thread.
        expect_true!(unsafe { Thread::name_copy_ptr(current_ptr) }.as_bytes() == b"short");
        expect_true!(current.name().as_bytes() == b"short");

        let exact = [b'a'; ZX_MAX_NAME_LEN - 1];
        current.set_name(&exact);
        let mut expected = [b'a'; ZX_MAX_NAME_LEN];
        expected[ZX_MAX_NAME_LEN - 1] = 0;
        current.name_bytes(&mut buf);
        expect_true!(buf == expected);
        expect_eq!(current.name().as_bytes().len(), ZX_MAX_NAME_LEN - 1);

        let long = [b'b'; ZX_MAX_NAME_LEN + 8];
        current.set_name(&long);
        let mut expected = [b'b'; ZX_MAX_NAME_LEN];
        expected[ZX_MAX_NAME_LEN - 1] = 0;
        current.name_bytes(&mut buf);
        expect_true!(buf == expected);
        expect_eq!(current.name().as_bytes().len(), ZX_MAX_NAME_LEN - 1);

        // Embedded NUL bytes and non-UTF-8 bytes are copied verbatim into the buffer.
        current.set_name(b"ab\0cd");
        let mut expected = [0u8; ZX_MAX_NAME_LEN];
        expected[..5].copy_from_slice(b"ab\0cd");
        current.name_bytes(&mut buf);
        expect_true!(buf == expected);
        expect_true!(current.name().as_bytes() == b"ab");

        current.set_name(b"a\xffb");
        let mut expected = [0u8; ZX_MAX_NAME_LEN];
        expected[..3].copy_from_slice(b"a\xffb");
        current.name_bytes(&mut buf);
        expect_true!(buf == expected);
        expect_true!(current.name().as_bytes() == b"a\xffb");

        current.set_name(b"");
        current.name_bytes(&mut buf);
        expect_true!(buf == [0u8; ZX_MAX_NAME_LEN]);
        expect_true!(current.name().as_bytes().is_empty());

        // `ThreadPtr::{set_name, name}` delegates to the underlying `Thread` buffer.
        // SAFETY: Threading is initialized during ktests and `thread_ptr` is the live current
        // thread.
        unsafe {
            let thread_ptr = super::super::ThreadPtr::current();
            thread_ptr.set_name(b"via-ptr");
            expect_true!(thread_ptr.name().as_bytes() == b"via-ptr");
        }
    }

    /// Verifies that a kernel thread has a nonzero tid and no pid.
    #[test]
    fn test_thread_tid_pid() {
        let current_ptr = super::super::current_get();
        // SAFETY: `current_get()` returns a valid pointer to the running thread, which stays alive
        // for the duration of this test.
        let current: &super::super::Thread = unsafe { &*current_ptr };
        expect_true!(current.tid() != 0);
        // SAFETY: `current_ptr` points to the valid current thread.
        expect_eq!(current.tid(), unsafe { super::super::ThreadPtr::current().tid() });
        expect_eq!(current.pid(), ZX_KOID_INVALID);
        // SAFETY: `current_ptr` points to the valid current thread.
        expect_eq!(current.pid(), unsafe { super::super::ThreadPtr::current().pid() });
    }

    /// Shared with a helper thread that joins `target` with `deadline` (monotonic) and exits with
    /// the target's retcode, or with the raw status `join` returned on failure; `joined` records
    /// whether the helper's join succeeded (and so consumed `target`).
    struct JoinCtx {
        target: super::super::ThreadPtr,
        deadline: InstantMono,
        joined: AtomicBool,
    }

    extern "C" fn join_entry(arg: *mut c_void) -> i32 {
        // SAFETY: `arg` is the `JoinCtx` the spawning test keeps alive until it joins us.
        let ctx = unsafe { &*arg.cast::<JoinCtx>() };
        // SAFETY: The spawning test joins `target` itself only if `joined` stays false.
        match unsafe { ctx.target.join(ctx.deadline) } {
            Ok(retcode) => {
                ctx.joined.store(true, Ordering::Release);
                retcode
            }
            Err(status) => status.into_raw(),
        }
    }

    extern "C" fn double_entry(arg: *mut c_void) -> i32 {
        2 * (arg.addr() as i32)
    }

    /// Verifies a created thread's `TaskState` before it runs and its retcode after the trampoline.
    #[test]
    fn test_thread_spawn_and_join() {
        // SAFETY: `double_entry` only uses the value of `arg`.
        let thread = unsafe {
            super::super::create(
                c"thread_rust_double".as_ptr(),
                double_entry,
                core::ptr::without_provenance_mut(21),
            )
        };
        assert_true!(thread.is_ok(), "failed to create the thread");
        let thread = thread.expect("checked above");
        {
            // SAFETY: The thread is created but not resumed or joined, so its `Thread` is alive
            // and nothing else touches its task state.
            let task_state = unsafe { (*thread.as_ptr()).task_state() };
            expect_true!(task_state.entry().is_some());
            expect_eq!(task_state.arg().addr(), 21);
            // SAFETY: The thread has not started running, so nothing writes the retcode.
            expect_eq!(unsafe { task_state.retcode() }, 0);
        }
        // SAFETY: The thread has not been joined or destroyed.
        unsafe { thread.resume() };
        // SAFETY: The thread is joined exactly once.
        let retcode = unsafe { thread.join(InstantMono::INFINITE) };
        expect_eq!(retcode.unwrap_or(ZX_ERR_BAD_STATE), 42);
    }

    /// Creates and resumes a thread running `double_entry`, then waits until it has exited.
    ///
    /// The thread is neither joined nor detached, so it stays in `THREAD_DEATH` and keeps its
    /// memory until the caller joins or detaches it.
    fn create_exited_thread() -> Option<super::super::ThreadPtr> {
        // SAFETY: `double_entry` only uses the value of `arg`.
        let thread = unsafe {
            super::super::create(
                c"thread_rust_exited".as_ptr(),
                double_entry,
                core::ptr::without_provenance_mut(21),
            )
        }
        .ok()?;
        // SAFETY: The thread has not been joined or destroyed.
        unsafe { thread.resume() };
        wait_for_cond(|| {
            // SAFETY: The thread has been neither joined nor detached, so its `Thread` is alive.
            let t: &super::super::Thread = unsafe { &*thread.as_ptr() };
            single_chain_lock_guard_owned!(
                scope,
                t,
                IRQ_SAVE_OPTION,
                clt_tag!("create_exited_thread")
            );
            scope.proof().state() == ThreadStateKind::Death
        });
        Some(thread)
    }

    /// Verifies that `Thread::Detach` joins and frees a thread that has already exited.
    #[test]
    fn test_thread_detach_exited() {
        let thread = create_exited_thread();
        assert_true!(thread.is_some(), "failed to create the thread");
        let thread = thread.expect("checked above");
        // SAFETY: The thread has exited but has been neither joined nor detached, so it is alive.
        let tid = unsafe { thread.tid() };
        // SAFETY: The thread has been neither joined nor detached, and `thread` is not used again.
        expect_true!(unsafe { thread.detach() }.is_ok());
        expect_false!(on_thread_list(tid));
    }

    /// Verifies that `Thread::DetachAndResume` frees an exited thread without resuming it.
    #[test]
    fn test_thread_detach_and_resume_exited() {
        let thread = create_exited_thread();
        assert_true!(thread.is_some(), "failed to create the thread");
        let thread = thread.expect("checked above");
        // SAFETY: The thread has exited but has been neither joined nor detached, so it is alive.
        let tid = unsafe { thread.tid() };
        // SAFETY: The thread has been neither joined nor detached, and `thread` is not used again.
        expect_true!(unsafe { thread.detach_and_resume() }.is_ok());
        expect_false!(on_thread_list(tid));
    }

    /// Verifies that a joiner blocked in `TaskState::join` is woken with the target's retcode.
    #[test]
    fn test_thread_join_wakes_joiner() {
        pin_init::stack_pin_init!(let event = Event::init_unsignaled());
        let ctx = WaitCtx { retcode: 7, ..WaitCtx::ten_seconds(&event) };
        let target = ParkedWaiter::spawn(&ctx);
        assert_true!(target.is_some(), "failed to spawn and park the target");
        let target = target.expect("checked above");

        let join_ctx = JoinCtx {
            target: target.ptr(),
            deadline: ctx.deadline,
            joined: AtomicBool::new(false),
        };
        // SAFETY: `join_ctx` outlives the joiner, which is joined below before returning.
        let joiner = unsafe {
            super::super::spawn(
                c"thread_rust_joiner".as_ptr(),
                join_entry,
                core::ptr::from_ref(&join_ctx).cast_mut().cast(),
            )
        };
        assert_true!(joiner.is_ok(), "failed to spawn the joiner");
        let joiner = joiner.expect("checked above");
        // No early returns from here until the joiner is joined.
        let joiner_blocked = wait_until_blocked(joiner);
        // Let the target exit; its `current_exit` wakes the joiner with its retcode.
        event.signal();
        // SAFETY: The joiner is joined exactly once.
        let joiner_retcode = unsafe { joiner.join(InstantMono::INFINITE) };
        let target_joined = join_ctx.joined.load(Ordering::Acquire);
        if target_joined {
            target.joined_elsewhere();
        }
        expect_true!(joiner_blocked);
        expect_eq!(joiner_retcode.unwrap_or(ZX_ERR_BAD_STATE), 7);
        expect_true!(target_joined);
    }

    /// Verifies that a detached exiting thread unlinks itself and cleans up via `free_dpc`.
    #[test]
    fn test_thread_detached_exit_runs_free_dpc() {
        let before_detached_exits = THREAD_DETACHED_EXIT_COUNT.sum_across_all_cpus();
        let started = AtomicBool::new(false);

        extern "C" fn detached_entry(arg: *mut c_void) -> i32 {
            // SAFETY: `arg` points to `started`, which the parent does not drop until this
            // `Release` store is observed via `Acquire` load.
            let started = unsafe { &*arg.cast::<AtomicBool>() };
            started.store(true, Ordering::Release);
            0
        }

        let started_ptr: *mut c_void = core::ptr::from_ref(&started).cast_mut().cast();
        // SAFETY: `detached_entry` performs a single `Release` store to `started`, and the parent
        // waits unconditionally to observe it via `Acquire` load before dropping `started`.
        let thread = unsafe {
            super::super::create(c"thread_detached_exit".as_ptr(), detached_entry, started_ptr)
        };
        assert_true!(thread.is_ok(), "failed to create detached thread");
        let thread = thread.expect("checked above");
        // SAFETY: `thread` has not been resumed or detached yet.
        let tid = unsafe { thread.tid() };
        expect_true!(on_thread_list(tid));
        // SAFETY: `thread` has been neither joined nor detached, and is not used afterwards if
        // `detach_and_resume` succeeds.
        let detach_res = unsafe { thread.detach_and_resume() };
        expect_ok!(detach_res);
        if detach_res.is_err() {
            // SAFETY: `detach_and_resume` failed before resuming `thread`, so it is still in
            // `Initial` state and owned solely by this test.
            unsafe { thread.forget() };
        } else {
            // Wait unconditionally until `detached_entry` finishes its sole access to `started` so
            // `started` can never be dropped while the detached thread still holds a pointer to
            // it.
            wait_for_cond(|| started.load(Ordering::Acquire));

            let poll_deadline =
                InstantMono(current_mono_time().0 + DurationMono::from_seconds(10).0);
            while on_thread_list(tid) && current_mono_time().0 < poll_deadline.0 {
                let _ = sleep_relative(DurationMono::from_millis(1));
            }
            expect_false!(on_thread_list(tid));
            expect_ge!(THREAD_DETACHED_EXIT_COUNT.sum_across_all_cpus(), before_detached_exits + 1);
        }
    }

    /// Verifies that `current_exit` disowns any `OwnedWaitQueue` owned by the exiting thread.
    #[test]
    fn test_thread_exit_disowns_owned_wait_queues() {
        pin_init::stack_pin_init!(let owq = OwnedWaitQueue::init());
        pin_init::stack_pin_init!(let owner_release = Event::init_unsignaled());

        let owner_ctx = WaitCtx {
            event: core::ptr::from_ref(&*owner_release),
            deadline: InstantMono::INFINITE,
            retcode: ZX_OK,
        };
        let owner = ParkedWaiter::spawn(&owner_ctx);
        assert_true!(owner.is_some(), "failed to spawn and park owner");
        let owner = owner.expect("checked above");
        let owner_ptr = owner.ptr();

        struct WaiterCtx<'a> {
            owq: &'a OwnedWaitQueue,
            owner: ThreadPtr,
        }

        extern "C" fn owq_waiter_entry(arg: *mut c_void) -> i32 {
            // SAFETY: `arg` points to `waiter_ctx`, which outlives this thread (joined below).
            let ctx = unsafe { &*arg.cast::<WaiterCtx<'_>>() };
            let aapd = AnnotatedAutoPreemptDisabler::new();
            // SAFETY: `ctx.owner` is a joinable thread that remains allocated until joined after
            // this thread returns.
            let owner_ref = unsafe { ctx.owner.as_ref() };
            let deadline = Deadline::no_slack(
                InstantMono(current_mono_time().0 + DurationMono::from_seconds(30).0).into(),
            );
            // SAFETY: `ctx.owq` is pinned on the test stack and outlives this thread, `owner_ref`
            // is a valid live `Thread`, preemption is disabled (`aapd.token()`), and no locks or
            // `ChainLockTransaction` are held.
            let res = unsafe {
                ctx.owq.block_and_assign_owner(
                    &deadline,
                    Some(owner_ref),
                    ResourceOwnership::Normal,
                    Interruptible::No,
                    aapd.token(),
                )
            };
            Status::result_into_raw(res)
        }

        let waiter_ctx = WaiterCtx { owq: &owq, owner: owner_ptr };
        // SAFETY: `waiter_ctx` outlives `waiter`, which is joined below before returning.
        let waiter = unsafe {
            super::super::spawn(
                c"thread_owq_waiter".as_ptr(),
                owq_waiter_entry,
                core::ptr::from_ref(&waiter_ctx).cast_mut().cast(),
            )
        };
        assert_true!(waiter.is_ok(), "failed to spawn owq waiter");
        let waiter = waiter.expect("checked above");

        let observe_owner = || {
            single_chain_lock_guard_owned!(
                scope,
                &*owq,
                IRQ_SAVE_OPTION,
                clt_tag!("thread_exit_owq_observe_owner")
            );
            scope.proof().queue_owner()
        };

        let waiter_blocked = wait_until_blocked(waiter);
        expect_true!(waiter_blocked);
        expect_true!(observe_owner() == Some(owner_ptr));

        // Let the owner exit while still owning `owq`. Do not join `owner` until after `waiter`
        // returns from `block_and_assign_owner`, so `owner` remains allocated for that call.
        owner_release.signal();
        let death_deadline = InstantMono(current_mono_time().0 + DurationMono::from_seconds(10).0);
        let mut owner_dead = false;
        while current_mono_time().0 < death_deadline.0 {
            let is_dead = {
                // SAFETY: `owner` is joinable and has not been joined yet.
                let owner_ref = unsafe { owner_ptr.as_ref() };
                single_chain_lock_guard_owned!(
                    scope,
                    owner_ref,
                    IRQ_SAVE_OPTION,
                    clt_tag!("thread_exit_owq_wait_death")
                );
                scope.proof().state() == ThreadStateKind::Death
            };
            if is_dead {
                owner_dead = true;
                break;
            }
            let _ = sleep_relative(DurationMono::from_millis(1));
        }
        expect_true!(owner_dead);
        expect_true!(observe_owner().is_none());

        let mut hooks = DefaultWakeHooks;
        let wake_res = owq.wake_threads(1, &mut hooks);
        expect_eq!(wake_res.woken, 1);

        // SAFETY: `waiter` is joined exactly once.
        let waiter_ret = unsafe { waiter.join(InstantMono::INFINITE) };
        expect_eq!(waiter_ret.unwrap_or(ZX_ERR_BAD_STATE), 0);
        // `owner` is joined by `ParkedWaiter::drop` here.
    }

    /// Verifies that `TaskState::join` with an already-past deadline fails with `ZX_ERR_TIMED_OUT`.
    #[test]
    fn test_thread_join_timeout() {
        pin_init::stack_pin_init!(let event = Event::init_unsignaled());
        let ctx = WaitCtx { retcode: 7, ..WaitCtx::ten_seconds(&event) };
        let target = ParkedWaiter::spawn(&ctx);
        assert_true!(target.is_some(), "failed to spawn and park the target");
        let target = target.expect("checked above");

        let join_ctx = JoinCtx {
            target: target.ptr(),
            deadline: InstantMono(current_mono_time().0 - 1),
            joined: AtomicBool::new(false),
        };
        // SAFETY: `join_ctx` outlives the joiner, which is joined below before returning.
        let joiner = unsafe {
            super::super::spawn(
                c"thread_rust_joiner".as_ptr(),
                join_entry,
                core::ptr::from_ref(&join_ctx).cast_mut().cast(),
            )
        };
        assert_true!(joiner.is_ok(), "failed to spawn the joiner");
        let joiner = joiner.expect("checked above");
        // SAFETY: The joiner is joined exactly once.
        let joiner_retcode = unsafe { joiner.join(InstantMono::INFINITE) };
        let target_joined = join_ctx.joined.load(Ordering::Acquire);
        // The target is normally still parked; release it and collect its retcode ourselves.
        let target_retcode = if target_joined {
            target.joined_elsewhere();
            None
        } else {
            Some(target.join().unwrap_or(ZX_ERR_BAD_STATE))
        };
        expect_eq!(joiner_retcode.unwrap_or(ZX_ERR_BAD_STATE), ZX_ERR_TIMED_OUT);
        expect_false!(target_joined);
        expect_eq!(target_retcode.unwrap_or(ZX_ERR_BAD_STATE), 7);
    }

    /// Returns whether a thread with `tid` is on the global thread list.
    fn on_thread_list(tid: zx_types::zx_koid_t) -> bool {
        ksync::lock!(
            let list_guard = Thread::get_list_lock().lock_policy::<super::super::IrqSavePolicy>()
        );
        // SAFETY: `init_early()` completed during early boot before kernel tests run.
        unsafe { super::super::thread_id_to_thread_slow(tid, list_guard.token()) }.is_some()
    }

    /// Verifies `create` lists the thread globally and `forget` unlists and frees it.
    #[test]
    fn test_thread_create_and_forget() {
        // SAFETY: `double_entry` only uses the value of `arg`; the thread is never resumed.
        let thread = unwrap_ok!(unsafe {
            super::super::create(
                c"thread_rust_forget".as_ptr(),
                double_entry,
                core::ptr::null_mut(),
            )
        });
        // SAFETY: The thread is alive until it is forgotten below.
        let tid = unsafe { thread.tid() };
        let listed_before = on_thread_list(tid);
        // SAFETY: The thread was never resumed, so it is in no wait queue and nothing else
        // references it; `thread` is not used afterwards.
        unsafe { thread.forget() };
        expect_true!(listed_before);
        expect_false!(on_thread_list(tid));
    }

    /// Verifies that joining a detached thread fails with `ZX_ERR_BAD_STATE`.
    #[test]
    fn test_thread_join_detached_fails() {
        // SAFETY: `double_entry` only uses the value of `arg`.
        let thread = unwrap_ok!(unsafe {
            super::super::create(
                c"thread_rust_detached".as_ptr(),
                double_entry,
                core::ptr::null_mut(),
            )
        });
        // SAFETY: The thread is still in its initial state, so it stays alive until resumed below.
        let tid = unsafe { thread.tid() };
        // SAFETY: The thread has not been joined or detached, and it stays in its initial state
        // (so alive) until it is resumed below.
        let detached = unsafe { thread.detach() };
        unwrap_ok!(detached);
        // SAFETY: As above; nothing else joins or resumes the thread.
        let joined = unsafe { thread.join(InstantMono::INFINITE) };
        assert_eq!(joined.err().map_or(ZX_OK, Status::into_raw), ZX_ERR_BAD_STATE);
        // SAFETY: The detached thread is still in its initial state and frees itself once it
        // exits; `thread` is not used afterwards.
        unsafe { thread.resume() };
        wait_for_cond(|| !on_thread_list(tid));
    }

    /// Verifies that resuming a thread that has already exited is a no-op.
    #[test]
    fn test_thread_resume_after_exit() {
        let thread = create_exited_thread();
        assert_true!(thread.is_some(), "failed to create the thread");
        let thread = thread.expect("checked above");
        // SAFETY: The thread has exited but has not been joined, so it is still alive.
        unsafe { thread.resume() };
        // SAFETY: The thread is joined exactly once.
        let retcode = unsafe { thread.join(InstantMono::INFINITE) };
        expect_eq!(retcode.unwrap_or(ZX_ERR_BAD_STATE), 42);
    }

    /// Verifies `create_etc` and `join` on caller-supplied `Thread` storage.
    #[test]
    fn test_thread_create_etc_with_storage() {
        // The `Thread` is constructed in place without `THREAD_FLAG_FREE_STRUCT`, so `join` runs
        // its destructor but leaves the storage to its owner.
        let mut storage = unwrap_ok!(kalloc::Box::<Thread>::try_new_uninit());
        let t = storage.as_mut_ptr();
        let profile = SchedulerStateBaseProfile::fair(DEFAULT_PRIORITY, true);
        // SAFETY: `t` is suitably aligned storage for a `Thread` that nothing else uses and that
        // outlives the thread (joined below), and `double_entry` only uses the value of `arg`.
        let thread = unwrap_ok!(unsafe {
            create_etc(
                t,
                b"thread_rust_storage",
                Some(double_entry),
                core::ptr::without_provenance_mut(5),
                &profile,
                None,
            )
        });
        expect_eq!(thread.as_raw(), t);
        // SAFETY: The thread is alive until it is joined below.
        expect_false!(unsafe { thread.as_ref() }.free_struct());
        // SAFETY: The thread has not been joined or destroyed.
        unsafe { thread.resume() };
        // SAFETY: The thread is joined exactly once.
        let retcode = unwrap_ok!(unsafe { thread.join(InstantMono::INFINITE) });
        expect_eq!(retcode, 10);
        // `join` ran the `Thread` destructor in place, so `storage` is freed as plain memory.
        drop(storage);
    }

    /// Wait for condition `cond` to become true, polling with slow exponential backoff
    /// to avoid pegging the CPU.
    fn wait_for_cond(mut cond: impl FnMut() -> bool) {
        let mut wait_duration = DurationMono::from_micros(1);
        while !cond() {
            let _ = sleep_relative(wait_duration);
            // Increase wait_duration time by ~10%.
            wait_duration = DurationMono(wait_duration.0 + (wait_duration.0 / 10 + 1));
        }
    }

    /// Create and manage a spinning thread.
    #[pin_data(PinnedDrop)]
    struct WorkerThread {
        name: Cell<&'static CStr>,
        worker_iterations: AtomicI32,
        worker_should_stop: AtomicI32,
        thread: Cell<Option<ThreadPtr>>,
        #[pin]
        _pin: PhantomData<PhantomPinned>,
    }

    impl WorkerThread {
        fn new(name: &'static CStr) -> impl PinInit<Self> {
            pin_init::pin_init!(Self {
                name: Cell::new(name),
                worker_iterations: AtomicI32::new(0),
                worker_should_stop: AtomicI32::new(0),
                thread: Cell::new(None),
                _pin: PhantomData,
            })
        }

        fn start(&self) {
            let thread = self.thread();
            // SAFETY: `thread` is valid and has not yet been resumed or joined.
            unsafe { thread.resume() };
        }

        fn join(&self) {
            if let Some(thread) = self.thread.take() {
                self.worker_should_stop.store(1, Ordering::SeqCst);
                // SAFETY: `thread` was taken from `self.thread`, so it is joined at most once.
                let result = unsafe { thread.join(InstantMono::INFINITE) };
                assert!(result.is_ok());
            }
        }

        fn wait_for_worker_progress(&self) {
            let start_iterations = self.worker_iterations();
            wait_for_cond(|| start_iterations != self.worker_iterations());
        }

        fn thread(&self) -> ThreadPtr {
            if let Some(thread) = self.thread.get() {
                return thread;
            }
            // SAFETY: `self` is pinned in place and all fields of `WorkerThread` are wrapped in
            // `UnsafeCell` (`Cell` / `AtomicI32`) or ZST (`PhantomData`), so
            // `(&raw const *self).cast_mut()` has shared-read-write provenance and remains valid
            // until `PinnedDrop::drop` joins the worker thread.
            let thread = unsafe {
                create_with_priority(
                    self.name.get().as_ptr(),
                    Self::worker_body,
                    (&raw const *self).cast_mut().cast(),
                    LOW_PRIORITY,
                )
            }
            .expect("Thread::Create failed");
            self.thread.set(Some(thread));
            thread
        }

        fn worker_iterations(&self) -> i32 {
            self.worker_iterations.load(Ordering::SeqCst)
        }

        extern "C" fn worker_body(arg: *mut c_void) -> i32 {
            let this = arg.cast::<WorkerThread>();
            // SAFETY: `this` points to a pinned `WorkerThread` that outlives this thread (joined
            // before `WorkerThread` is dropped). Projecting directly to the atomic fields avoids
            // forming a shared reference to the whole `WorkerThread` while the owner thread may
            // mutate `this.thread`.
            let (should_stop, iterations) =
                unsafe { (&(*this).worker_should_stop, &(*this).worker_iterations) };
            while should_stop.load(Ordering::SeqCst) == 0 {
                iterations.fetch_add(1, Ordering::SeqCst);
            }
            0
        }
    }

    #[pinned_drop]
    impl PinnedDrop for WorkerThread {
        fn drop(self: Pin<&mut Self>) {
            self.join();
        }
    }

    /// Tests setting CPU affinity on the current thread across online CPUs.
    #[test]
    fn set_affinity_self_test() {
        // Our worker thread will attempt to schedule itself onto each core, one at
        // a time, and ensure it landed in the right location.
        let mut online_cpus: cpu_mask_t = get_online_mask();
        assert_ne!(online_cpus, 0u32, "Expected at least one CPU to be online.");
        extern "C" fn worker_body(arg: *mut c_void) -> i32 {
            // SAFETY: `arg` points to `online_cpus` on the caller's stack, which remains valid
            // until the caller joins this thread.
            let online_cpus = unsafe { *(arg as *const cpu_mask_t) };
            // SAFETY: Called in a running kernel worker thread context.
            let this = unsafe { ThreadPtr::current() };

            for c in 0..=highest_cpu_set(online_cpus) {
                // Skip offline CPUs.
                if (cpu_num_to_mask(c) & online_cpus) == 0 {
                    continue;
                }

                // Set affinity to the given core.
                // SAFETY: `this` points to the valid current thread.
                let _ = unsafe { this.set_cpu_affinity(cpu_num_to_mask(c)) };

                // Ensure we are on the correct CPU.
                let current_cpu: cpu_num_t = curr_cpu_num();
                if current_cpu != c {
                    kprintln!(
                        "Expected to be running on CPU {}, but actually running on {}.",
                        c,
                        current_cpu
                    );
                    return Status::INTERNAL.into_raw();
                }
            }

            Status::result_into_raw(Ok(()))
        }
        // SAFETY: `worker_body` is a valid thread entry point and `online_cpus` outlives the
        // worker thread (joined below).
        let worker = unwrap_ok!(
            unsafe {
                create_with_priority(
                    c"set_affinity_self_test_worker".as_ptr(),
                    worker_body,
                    (&raw mut online_cpus).cast(),
                    DEFAULT_PRIORITY,
                )
            },
            "thread_create failed."
        );
        // SAFETY: `worker` has just been created and not yet resumed or joined.
        unsafe { worker.resume() };

        // Wait for the worker thread to test itself.
        // SAFETY: `worker` is valid and has not been joined yet.
        let worker_retcode =
            unwrap_ok!(unsafe { worker.join(InstantMono::INFINITE) }, "Failed to join thread.");
        expect_eq!(worker_retcode, Status::result_into_raw(Ok(())), "Worker thread failed.");
    }

    /// Tests migrating another running worker thread across online CPUs via `set_cpu_affinity`.
    #[test]
    fn set_affinity_other_test() {
        struct WorkerState {
            current_cpu: AtomicU32,
            should_stop: AtomicI32,
        }
        let mut state = WorkerState {
            current_cpu: AtomicU32::new(INVALID_CPU),
            should_stop: AtomicI32::new(0),
        };

        // Start a worker, which reports the CPU it is running on.
        extern "C" fn worker_body(arg: *mut c_void) -> i32 {
            // SAFETY: `arg` points to `state` on the caller's stack, which remains valid until the
            // caller joins this thread.
            let state = unsafe { &*(arg as *const WorkerState) };
            while state.should_stop.load(Ordering::SeqCst) != 1 {
                state.current_cpu.store(curr_cpu_num(), Ordering::SeqCst);
            }
            0
        }
        // SAFETY: `worker_body` is a valid thread entry point and `state` outlives the worker
        // thread (joined below).
        let worker = unwrap_ok!(
            unsafe {
                create_with_priority(
                    c"set_affinity_other_test_worker".as_ptr(),
                    worker_body,
                    (&raw mut state).cast(),
                    LOW_PRIORITY,
                )
            },
            "thread_create failed."
        );
        // SAFETY: `worker` has just been created and not yet resumed or joined.
        unsafe { worker.resume() };

        // Migrate the worker task amongst different threads.
        let online_cpus: cpu_mask_t = get_online_mask();
        assert_ne!(online_cpus, 0u32, "Expected at least one CPU to be online.");
        for c in 0..=highest_cpu_set(online_cpus) {
            // Skip offline CPUs.
            if (cpu_num_to_mask(c) & online_cpus) == 0 {
                continue;
            }

            // Set affinity to the given core.
            // SAFETY: `worker` is valid and has not been joined yet.
            let _ = unsafe { worker.set_cpu_affinity(cpu_num_to_mask(c)) };

            // Wait for it to land on the correct CPU.
            wait_for_cond(|| state.current_cpu.load(Ordering::SeqCst) == c);
        }

        // Done.
        state.should_stop.store(1, Ordering::SeqCst);
        // SAFETY: `worker` is valid and has not been joined yet.
        let _worker_retcode =
            unwrap_ok!(unsafe { worker.join(InstantMono::INFINITE) }, "Failed to join thread.");
    }

    /// Tests that `last_cpu` returns `INVALID_CPU` on a newly created, unstarted thread.
    #[test]
    fn thread_last_cpu_new_thread() {
        // Create a worker, but don't start it.
        pin_init::stack_pin_init!(let worker = WorkerThread::new(c"last_cpu_new_thread"));

        // Ensure we get INVALID_CPU as last cpu.
        assert_eq!(
            // SAFETY: `worker` has not been joined yet.
            unsafe { worker.thread().last_cpu() },
            INVALID_CPU,
            "Last CPU on unstarted thread invalid."
        );

        // Clean up the thread.
        worker.start();
        worker.join();
    }

    /// Tests that `last_cpu` reports the expected CPU as a running thread migrates across cores.
    #[test]
    fn thread_last_cpu_running_thread() {
        pin_init::stack_pin_init!(let worker = WorkerThread::new(c"last_cpu_running_thread"));
        worker.start();

        // Migrate the worker task across different CPUs.
        let online_cpus: cpu_mask_t = get_online_mask();
        assert_ne!(online_cpus, 0u32, "Expected at least one CPU to be online.");
        for c in 0..=highest_cpu_set(online_cpus) {
            // Skip offline CPUs.
            if (cpu_num_to_mask(c) & online_cpus) == 0 {
                continue;
            }

            // Set affinity to the given core.
            // SAFETY: Calling thread does not hold `worker`'s lock or an active chain lock
            // transaction.
            let _ = unsafe { worker.thread().set_cpu_affinity(cpu_num_to_mask(c)) };

            // Ensure it is reported at the correct CPU.
            // SAFETY: `worker` has not been joined yet.
            wait_for_cond(|| unsafe { worker.thread().last_cpu() } == c);
        }
    }

    /// Tests that setting an empty soft CPU affinity mask still allows the thread to make progress.
    #[test]
    fn thread_empty_soft_affinity_mask() {
        pin_init::stack_pin_init!(let worker = WorkerThread::new(c"empty_soft_affinity_mask"));
        worker.start();

        // Wait for the thread to start running.
        worker.wait_for_worker_progress();

        // Set affinity to an invalid (empty) mask.
        // SAFETY: Calling thread does not hold `worker`'s lock or an active chain lock transaction.
        let _ = unsafe { worker.thread().set_soft_cpu_affinity(0) };

        // Ensure that the thread is still running.
        worker.wait_for_worker_progress();
    }

    /// Tests interaction between conflicting soft and hard CPU affinity masks.
    #[test]
    fn thread_conflicting_soft_and_hard_affinity() {
        // Find two different CPUs to run our tests on.
        let online: cpu_mask_t = get_online_mask();
        assert_true!(online != 0, "No CPUs online.");
        let a: cpu_num_t = highest_cpu_set(online);
        let b: cpu_num_t = lowest_cpu_set(online);
        if a == b {
            // Skip test on single CPU machines.
            kprintln!("Only 1 CPU active in this machine. Skipping test.");
            return true;
        }

        pin_init::stack_pin_init!(
            let worker = WorkerThread::new(c"conflicting_soft_and_hard_affinity")
        );
        worker.start();

        // Set soft affinity to CPU A, wait for the thread to start running there.
        // SAFETY: Calling thread does not hold `worker`'s lock or an active chain lock transaction.
        let _ = unsafe { worker.thread().set_soft_cpu_affinity(cpu_num_to_mask(a)) };
        // SAFETY: `worker` has not been joined yet.
        wait_for_cond(|| unsafe { worker.thread().last_cpu() } == a);

        // Set hard affinity to CPU B, ensure the thread migrates there.
        // SAFETY: Calling thread does not hold `worker`'s lock or an active chain lock transaction.
        let _ = unsafe { worker.thread().set_cpu_affinity(cpu_num_to_mask(b)) };
        // SAFETY: `worker` has not been joined yet.
        wait_for_cond(|| unsafe { worker.thread().last_cpu() } == b);

        // Remove the hard affinity. Make sure the thread migrates back to CPU A.
        // SAFETY: Calling thread does not hold `worker`'s lock or an active chain lock transaction.
        let _ = unsafe { worker.thread().set_cpu_affinity(CPU_MASK_ALL) };
        // SAFETY: `worker` has not been joined yet.
        wait_for_cond(|| unsafe { worker.thread().last_cpu() } == a);
    }

    /// Test-only `Send` wrapper for raw pointers to stack/heap state that outlives a worker thread.
    struct SendPtr<T>(*mut T);

    impl<T> SendPtr<T> {
        #[inline]
        fn as_ptr(&self) -> *mut T {
            self.0
        }
    }

    // SAFETY: Tests using `SendPtr` join the worker thread (destroying any installed callbacks)
    // before reading or dropping the pointed-to state, and synchronize concurrent access via the
    // owning `Thread`'s lock or atomics.
    unsafe impl<T> Send for SendPtr<T> {}

    /// Tests that `set_migrate_fn` invokes the migration callback across Save, Restore, and Exit.
    #[test]
    fn set_migrate_fn_test() {
        let active_cpus: cpu_mask_t = peek_active_mask();
        if active_cpus == 0 || active_cpus.is_power_of_two() {
            kprintln!("Expected multiple CPUs to be active.");
            return true;
        }

        // The worker thread will attempt to migrate to another CPU.
        extern "C" fn worker_body(_arg: *mut c_void) -> i32 {
            let current_cpu: cpu_num_t = curr_cpu_num();
            // SAFETY: Called in a running kernel worker thread context.
            let this = unsafe { ThreadPtr::current() };
            // SAFETY: `this` points to the valid current thread.
            let _ =
                unsafe { this.set_cpu_affinity(peek_active_mask() ^ cpu_num_to_mask(current_cpu)) };

            let target_cpu: cpu_num_t = curr_cpu_num();
            if current_cpu == target_cpu {
                kprintln!(
                    "Expected to be running on CPU {}, but actually running on {}.",
                    target_cpu,
                    current_cpu
                );
                return Status::INTERNAL.into_raw();
            }

            Status::result_into_raw(Ok(()))
        }
        // SAFETY: `worker_body` is a valid thread entry point that ignores its argument.
        let worker = unwrap_ok!(
            unsafe {
                create_with_priority(
                    c"set_migrate_fn_test_worker".as_ptr(),
                    worker_body,
                    core::ptr::null_mut(),
                    DEFAULT_PRIORITY,
                )
            },
            "thread_create failed."
        );

        // Set the migrate function, and begin execution.
        struct MigrateState {
            count: i32,
            last_cpu: cpu_num_t,
            next_stage: MigrateStage,
            success: bool,
        }
        let mut migrate_state = MigrateState {
            count: 0,
            last_cpu: INVALID_CPU,
            next_stage: MigrateStage::Save,
            success: true,
        };
        let state_ptr = SendPtr(&raw mut migrate_state);

        let migrate_fn = MigrateFn::new(move |thread: &Thread, stage: MigrateStage| {
            // SAFETY: `set_migrate_fn` callbacks are always invoked by the scheduler with an
            // active `ChainLockTransaction` and `thread`'s lock held, serializing access to
            // `migrate_state`, which outlives `worker` (joined below before being read).
            let state = unsafe { &mut *state_ptr.as_ptr() };
            let token = unsafe { ChainLockTransaction::assert_active() };
            thread.lock().assert_held(&token);
            state.count += 1;

            let current_cpu: cpu_num_t = curr_cpu_num();
            if (stage == MigrateStage::Restore) && (state.last_cpu == current_cpu) {
                kprintln!("Expected to have migrated CPU.");
                state.success = false;
            }
            state.last_cpu = current_cpu;

            if state.next_stage != stage {
                kprintln!(
                    "Expected migrate stage {}, but received migrate stage {}.",
                    state.next_stage as i32,
                    stage as i32
                );
                state.success = false;
            }

            match state.next_stage {
                MigrateStage::Save => {
                    state.next_stage = MigrateStage::Restore;
                }
                MigrateStage::Restore => {
                    state.next_stage = MigrateStage::Exiting;
                    // SAFETY: `thread.lock().assert_held(&token)` above verified that
                    // `thread`'s lock is held under `token`.
                    let proof = unsafe { ChainLockProof::assume_held(thread, &token) };
                    if proof.scheduler_state().last_cpu() != current_cpu {
                        kprintln!("Expected last CPU to be current CPU after migrate.");
                        state.success = false;
                    }
                }
                MigrateStage::Exiting => {}
            }
        });
        // SAFETY: `worker` is valid and has not yet been resumed.
        unsafe {
            worker.set_migrate_fn(Some(migrate_fn));
            worker.resume();
        }

        // Wait for the worker thread to test itself.
        // SAFETY: `worker` is valid and has not been joined yet.
        let worker_retcode =
            unwrap_ok!(unsafe { worker.join(InstantMono::INFINITE) }, "Failed to join thread.");
        expect_eq!(worker_retcode, Status::result_into_raw(Ok(())), "Worker thread failed.");
        expect_eq!(migrate_state.count, 3, "Migrate function was not called 3 times.");
        expect_true!(
            migrate_state.success,
            "Migrate function was not called with the expected state."
        );
    }

    /// Tests migrating `THREAD_READY` threads queued behind the running thread on the same CPU.
    #[test]
    fn set_migrate_ready_threads_test() {
        let active_cpus: cpu_mask_t = peek_active_mask();
        if active_cpus == 0 || active_cpus.is_power_of_two() {
            kprintln!("Expected multiple CPUs to be active.");
            return true;
        }

        const STARTING_CPU: cpu_num_t = 0;
        const TARGET_CPU: cpu_num_t = 1;

        // The worker thread will validate that it is running on the target CPU.
        extern "C" fn worker_body(_arg: *mut c_void) -> i32 {
            let current_cpu: cpu_num_t = curr_cpu_num();
            if current_cpu != TARGET_CPU {
                kprintln!(
                    "Expected to be running on CPU {}, but actually running on {}.",
                    TARGET_CPU,
                    current_cpu
                );
                return Status::INTERNAL.into_raw();
            }
            Status::result_into_raw(Ok(()))
        }

        let mut workers: [Option<ThreadPtr>; 4] = [None, None, None, None];

        for worker_slot in &mut workers {
            // SAFETY: `worker_body` is a valid thread entry point that ignores its argument.
            let worker = unwrap_ok!(
                unsafe {
                    create_with_priority(
                        c"set_migrate_ready_threads_test_worker".as_ptr(),
                        worker_body,
                        core::ptr::null_mut(),
                        DEFAULT_PRIORITY,
                    )
                },
                "thread_create failed."
            );
            // SAFETY: `worker` was just created and is not locked.
            let _ = unsafe { worker.set_cpu_affinity(cpu_num_to_mask(STARTING_CPU)) };
            *worker_slot = Some(worker);
        }
        let workers: [ThreadPtr; 4] = workers.map(|w| w.expect("initialized above"));

        // Move the test thread to the same CPU that the workers will start on.
        // SAFETY: Called in a running kernel test thread context with no locks held.
        let current_thread = unsafe { ThreadPtr::current() };
        // SAFETY: `current_thread` is the valid running thread.
        let original_affinity: cpu_mask_t = unsafe { current_thread.get_cpu_affinity() };
        // SAFETY: Current thread is not locked and no chain lock transaction is active.
        let _ = unsafe { current_thread.set_cpu_affinity(cpu_num_to_mask(STARTING_CPU)) };
        assert_eq!(curr_cpu_num(), STARTING_CPU, "Failed to move test thread to the starting CPU.");

        let _cleanup = zr::defer(|| {
            // Restore original CPU affinity of the test thread.
            // SAFETY: Current thread is not locked and no chain lock transaction is active.
            let _ = unsafe { current_thread.set_cpu_affinity(original_affinity) };
        });

        {
            let _preempt_disabled_guard = AutoPreemptDisabler::new();
            // SAFETY: Preemption is disabled by `_preempt_disabled_guard`, so the current CPU's
            // `PerCpu` stats remain valid for this read.
            let context_switches_before = unsafe {
                crate::kernel::stats::CpuStats::read_atomic_fields_relaxed(
                    crate::kernel::percpu::PerCpu::get_current().stats.get(),
                )
            }
            .context_switches;

            // Resume the workers with preemption disabled. The workers should stack up
            // behind the current thread in the run queue. BE CAREFUL not to do anything
            // that would block until the workers are validated.
            for worker in workers {
                // SAFETY: `worker` has not yet been resumed or joined.
                unsafe { worker.resume() };

                // Validate the thread state.
                // SAFETY: `worker` is valid and alive until joined below.
                let worker_ref = unsafe { &*worker.as_ptr() };
                let (state, curr_cpu) = {
                    single_chain_lock_guard_owned!(
                        guard,
                        worker_ref,
                        IRQ_SAVE_OPTION,
                        clt_tag!("set_migrate_ready_threads_test")
                    );
                    let proof = guard.proof();
                    (proof.state(), proof.scheduler_state().curr_cpu())
                };
                assert_eq!(state, ThreadStateKind::Ready, "The worker was in the wrong state.");
                assert_eq!(curr_cpu, STARTING_CPU, "The worker was assigned to the wrong CPU.");
            }

            // Migrate the ready threads to a different CPU. BE CAREFUL not to do
            // anything that would block until the workers are migrated.
            for worker in workers {
                // SAFETY: `worker` is valid and alive until joined below.
                let _ = unsafe { worker.set_cpu_affinity(cpu_num_to_mask(TARGET_CPU)) };
            }

            // SAFETY: Preemption is disabled by `_preempt_disabled_guard`, so the current CPU's
            // `PerCpu` stats remain valid for this read.
            let context_switches_after = unsafe {
                crate::kernel::stats::CpuStats::read_atomic_fields_relaxed(
                    crate::kernel::percpu::PerCpu::get_current().stats.get(),
                )
            }
            .context_switches;
            assert_eq!(
                context_switches_before, context_switches_after,
                "The test thread context switched during the critical section."
            );
        }

        // Wait for the worker thread results.
        for worker in workers {
            // SAFETY: `worker` is valid and joined exactly once here.
            let worker_retcode =
                unwrap_ok!(unsafe { worker.join(InstantMono::INFINITE) }, "Failed to join thread.");
            expect_eq!(worker_retcode, Status::result_into_raw(Ok(())), "Worker thread failed.");
        }
    }

    /// Tests `Scheduler::migrate_unpinned_threads_curr_cpu` via a custom trampoline thread.
    #[test]
    fn migrate_unpinned_threads_test() {
        let active_cpus: cpu_mask_t = peek_active_mask();
        if active_cpus == 0 || active_cpus.is_power_of_two() {
            kprintln!("Expected multiple CPUs to be active.");
            return true;
        }

        const STARTING_CPU: cpu_num_t = 1;
        #[repr(u8)]
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum TestState {
            WaitingForWorkerStart = 0,
            WaitingForMigration = 1,
            MigrationDone = 2,
        }
        let test_state = AtomicU8::new(TestState::WaitingForWorkerStart as u8);

        // Setup the thread that will be migrated.
        extern "C" fn worker_body(arg: *mut c_void) -> i32 {
            // SAFETY: `arg` points to `test_state` on the caller's stack, which outlives this
            // worker thread (joined below).
            let test_state = unsafe { &*(arg as *const AtomicU8) };

            debug_assert!(
                test_state.load(Ordering::SeqCst) == TestState::WaitingForWorkerStart as u8
            );
            test_state.store(TestState::WaitingForMigration as u8, Ordering::SeqCst);
            while test_state.load(Ordering::SeqCst) != TestState::MigrationDone as u8 {
                let _ = sleep_relative(DurationMono::from_micros(100));
            }
            0
        }

        let state_ptr = SendPtr((&raw const test_state).cast_mut());
        let fn_ = MigrateFn::new(move |_: &Thread, _: MigrateStage| {
            // SAFETY: `test_state` on the caller's stack outlives `worker` (joined below).
            unsafe { &*state_ptr.as_ptr() }.store(TestState::MigrationDone as u8, Ordering::SeqCst);
        });
        // SAFETY: `worker_body` is a valid thread entry point and `test_state` outlives `worker`.
        let worker = unwrap_ok!(unsafe {
            create_with_priority(
                c"worker".as_ptr(),
                worker_body,
                (&raw const test_state).cast_mut().cast(),
                DEFAULT_PRIORITY,
            )
        });
        // SAFETY: `worker` has not yet been resumed.
        unsafe {
            let _ = worker.set_soft_cpu_affinity(cpu_num_to_mask(STARTING_CPU));
            worker.set_migrate_fn(Some(fn_));
            worker.resume();
        }

        while test_state.load(Ordering::SeqCst) != TestState::WaitingForMigration as u8 {
            let _ = sleep_relative(DurationMono::from_micros(100));
        }

        // Setup the thread that will perform the migration.  Note that this is a
        // trampoline function implementation.  It must call
        // Scheduler::TrampolineLockHandoff to deal with dropping locks held across
        // context switches while maintaining ChainLockTransaction invariants.
        //
        /// # Safety
        ///
        /// Must only be invoked as a thread initial entry trampoline immediately following a
        /// scheduler context switch with interrupts disabled and the scheduler lock handoff
        /// pending.
        unsafe extern "C" fn migrate_body() -> ! {
            // SAFETY: This is an alternate thread trampoline invoked right after context switch,
            // so `trampoline_lock_handoff`, `migrate_unpinned_threads_curr_cpu`,
            // `set_curr_cpu_active`, and `enable_ints` satisfy the scheduler trampoline contract.
            unsafe {
                trampoline_lock_handoff();
                Scheduler::migrate_unpinned_threads_curr_cpu();
                Scheduler::set_curr_cpu_active(true);
                enable_ints();
            }
            // SAFETY: Running non-idle thread with interrupts enabled, blocking permitted, and no
            // locks or `ChainLockTransaction` held. No `DeferredDeleteScope` is active on this
            // freshly started kernel thread, so none can be aliased.
            unsafe { current_exit(0) };
        }
        let profile = SchedulerStateBaseProfile::fair(DEFAULT_PRIORITY, true);
        // SAFETY: `migrate_body` is a valid alternate trampoline that performs lock handoff and
        // calls `current_exit(0)`.
        let migrate = unwrap_ok!(unsafe {
            create_etc(
                core::ptr::null_mut(),
                b"migrate",
                None,
                core::ptr::null_mut(),
                &profile,
                Some(migrate_body),
            )
        });
        // SAFETY: `migrate` was just created and has not been resumed or joined yet.
        unsafe {
            let _ = migrate.set_cpu_affinity(cpu_num_to_mask(STARTING_CPU));
            migrate.resume();
        }

        // SAFETY: `migrate` and `worker` are valid and joined exactly once here.
        let retcode = unwrap_ok!(
            unsafe { migrate.join(InstantMono::INFINITE) },
            "Failed to join migrate thread."
        );
        expect_eq!(retcode, ZX_OK, "Migrate thread failed.");
        // SAFETY: `worker` is valid and joined exactly once here.
        let retcode = unwrap_ok!(
            unsafe { worker.join(InstantMono::INFINITE) },
            "Failed to join worker thread."
        );
        expect_eq!(retcode, ZX_OK, "Worker thread failed.");
    }

    /// Stress-tests migrating spinning worker threads across active CPUs.
    #[test]
    #[allow(unreachable_code)]
    fn migrate_stress_test() {
        if true {
            // TODO(https://fxbug.dev/78695): Disabled until root cause of hangs on some hardware
            // can be determined.
            kprintln!("Test disabled due to https://fxbug.dev/42158849");
            return true;
        }

        // Get number of CPUs in the system.
        let active_cpus: usize = peek_active_mask().count_ones() as usize;
        kprintln!("Found {} active CPU(s)", active_cpus);
        if active_cpus <= 1 {
            kprintln!("Test can only proceed with multiple active CPUs.");
            return true;
        }

        // The worker thread body.
        //
        // Each thread spins ensuring that it is only running on a single, particular
        // CPU. The migration function below updates which CPU the thread is allowed
        // to run on.
        #[ksync::guarded]
        struct ThreadState {
            should_stop: AtomicBool,
            started: AtomicBool,

            // Prevent reporting lock violations inside the migration function to avoid reentering
            // the scheduler and interfering with the migration function state.
            // TODO(https://fxbug.dev/42157332): Figure out how to support violation reporting in
            // sensitive code paths.
            #[mutex(flags = lockdep::LOCK_FLAGS_REPORTING_DISABLED)]
            lock: ksync::KMutex<crate::ksync_kernel::TrackedSpinlock>,

            #[guarded_by(lock)]
            allowed_cpu: cpu_num_t,
            #[guarded_by(lock)]
            is_migrating: bool,
        }

        extern "C" fn worker_body(arg: *mut c_void) -> i32 {
            // SAFETY: `arg` points to this worker's `ThreadState` element in `threads`, which
            // remains pinned in heap storage until all worker threads are joined.
            let state = unsafe { &*(arg as *const ThreadState) };
            state.started.store(true, Ordering::SeqCst);

            // Justification: Relaxed ordering is sufficient because this is a best-effort stop
            // flag polled in a loop.
            while !state.should_stop.load(Ordering::Relaxed) {
                {
                    ksync::lock!(let guard = state.lock_lock());
                    let locked = guard.fields();
                    assert!(
                        !*locked.is_migrating,
                        "Worker thread scheduled between MigrationStage::Before and \
                         MigrationStage::After being called."
                    );
                    assert!(
                        curr_cpu_num() == *locked.allowed_cpu,
                        "Worker thread running on unexpected CPU: expected = {}, running on = {}",
                        *locked.allowed_cpu,
                        curr_cpu_num()
                    );
                }
                r#yield();
            }
            0
        }

        // CPU that all threads start running on. Can be any valid CPU.
        let starting_cpu: cpu_num_t = curr_cpu_num();

        // Create threads.
        let num_threads: usize = active_cpus;
        let threads = kalloc::Box::<[ThreadState]>::try_pin_init_slice(num_threads, || {
            pin_init::pin_init!(ThreadState {
                should_stop: AtomicBool::new(false),
                started: AtomicBool::new(false),
                lock <- ksync::KMutex::init(),
                allowed_cpu: starting_cpu.into(),
                is_migrating: false.into(),
            })
        })
        .expect("ThreadState slice allocation failed");
        let mut worker_threads =
            kalloc::Box::<[Option<ThreadPtr>]>::try_new_default_slice(num_threads)
                .expect("worker_threads allocation failed");

        for (state_ref, thread_slot) in threads.iter().zip(worker_threads.iter_mut()) {
            let state_ptr: *mut c_void = (&raw const *state_ref).cast_mut().cast();
            // Create the thread.
            // SAFETY: `worker_body` is a valid entry point and `state_ptr` remains valid and
            // pinned in `threads` until the thread is joined below.
            let thread = unwrap_ok!(
                unsafe {
                    create_with_priority(
                        c"migrate_stress_test worker".as_ptr(),
                        worker_body,
                        state_ptr,
                        DEFAULT_PRIORITY,
                    )
                },
                "Thread::Create failed."
            );
            *thread_slot = Some(thread);
            {
                ksync::lock!(let mut guard = state_ref.lock_lock());
                *guard.as_mut().fields_mut().allowed_cpu = starting_cpu;
            }

            let state_for_migrate = SendPtr((&raw const *state_ref).cast_mut());
            let migrate_fn = MigrateFn::new(move |_thread: &Thread, stage: MigrateStage| {
                // SAFETY: `state_for_migrate` remains valid and pinned in `threads` until all
                // workers are joined below.
                let state = unsafe { &*state_for_migrate.as_ptr() };
                ksync::lock!(let mut guard = state.lock_lock());
                let locked = guard.as_mut().fields_mut();
                match stage {
                    MigrateStage::Save => {
                        assert!(!*locked.is_migrating, "Thread is already migrating");
                        assert!(
                            *locked.allowed_cpu == curr_cpu_num(),
                            "Migrate function called on incorrect CPU."
                        );
                        *locked.allowed_cpu = INVALID_CPU;
                        *locked.is_migrating = true;
                    }
                    MigrateStage::Restore => {
                        assert!(*locked.is_migrating);
                        *locked.is_migrating = false;
                        *locked.allowed_cpu = curr_cpu_num();
                    }
                    MigrateStage::Exiting => {}
                }
            });

            // Set the migration function to ensure that `allowed_cpu` keeps up to date.
            // SAFETY: `thread` has not been resumed yet.
            unsafe {
                thread.set_migrate_fn(Some(migrate_fn));

                // Start running on `starting_cpu`.
                let _ = thread.set_soft_cpu_affinity(1 << starting_cpu);
                thread.resume();
            }
        }

        // Wait for the worker threads to execute at least once to ensure the migrate function gets
        // called. Threads that have never executed are moved without calling the migrate function,
        // which could cause this test to incorrectly assert in the worker loop.
        for thread_state in threads.iter() {
            while !thread_state.started.load(Ordering::SeqCst) {
                let _ = sleep_relative(DurationMono::from_micros(100));
            }
        }

        // Mutate threads as they run.
        for i in 0..10_000usize {
            for (j, thread_opt) in worker_threads.iter().enumerate() {
                let affinity: cpu_mask_t = ((i + j) as cpu_mask_t) & peek_active_mask();
                if affinity != 0 {
                    let thread = thread_opt.expect("initialized above");
                    // SAFETY: `thread` is valid and alive until joined below.
                    let _ = unsafe { thread.set_soft_cpu_affinity(affinity) };
                }
            }
            let _ = sleep_relative(DurationMono::from_micros(100));
        }

        // Join threads.
        for (thread_state, thread_opt) in threads.iter().zip(worker_threads.iter()) {
            // Inform the thread to stop.
            thread_state.should_stop.store(true, Ordering::SeqCst);

            // Wait for it to finish.
            let thread = thread_opt.expect("initialized above");
            let deadline = Deadline::after_mono(DurationMono::from_seconds(5), TimerSlack::none());
            // SAFETY: `thread` is valid and joined here.
            let result = unsafe { thread.join(InstantMono(deadline.when().0)) };
            if let Err(status) = result {
                // If the thread has not completed in 5 seconds, it is likely that the
                // thread has hung for an unknown reason.
                //
                // TODO(https://fxbug.dev/42158849): We are currently seeing some flakes in CI/CQ
                // that cannot be reproduced locally. Once resolved, this additional
                // logging can be removed.
                // SAFETY: `thread` is valid and has not exited yet.
                unsafe { thread.dump(true) };
                let mut bt = Backtrace::new();
                // SAFETY: `thread` is valid and `bt` is a valid `Backtrace`.
                unsafe { thread.get_backtrace(&mut bt) };
                bt.print();

                panic!("Failed to join worker thread: {}", status.into_raw());
            }
        }
    }

    /// Stress-tests concurrently setting and clearing `set_migrate_fn` on a running thread.
    #[test]
    fn set_migrate_fn_stress_test() {
        // Get number of CPUs in the system.
        let active_cpus: usize = peek_active_mask().count_ones() as usize;
        kprintln!("Found {} active CPU(s)", active_cpus);
        if active_cpus <= 1 {
            kprintln!("Test can only proceed with multiple active CPUs.");
            return true;
        }

        struct Worker {
            thread: Cell<Option<ThreadPtr>>,
            should_stop: AtomicBool,
            rng: RefCell<SmallRng>,
        }

        impl Worker {
            fn migrate(_thread: &Thread, _stage: MigrateStage) {}

            extern "C" fn body(arg: *mut c_void) -> i32 {
                // SAFETY: `arg` points to a valid `Worker` element in `threads`, which outlives
                // all worker threads (joined below).
                let state = unsafe { &*(arg as *const Worker) };
                // Only this worker thread borrows its `rng`.
                let mut rng = state.rng.borrow_mut();

                // Justification: Relaxed ordering is sufficient because this is a best-effort stop
                // flag polled in a loop.
                while !state.should_stop.load(Ordering::Relaxed) {
                    // Spin or sleep for 100us.
                    let delay = DurationMono::from_micros(100);
                    if rng.random::<bool>() {
                        let spin_end = InstantMono(current_mono_time().0.saturating_add(delay.0));
                        while current_mono_time() < spin_end {
                            libarch::r#yield();
                        }
                    } else {
                        let _ = sleep_relative(delay);
                    }
                }

                0
            }
        }

        // Create threads.
        let num_threads: usize = active_cpus * 2;
        let mut uninit_threads = kalloc::Box::<[Worker]>::try_new_uninit_slice(num_threads)
            .expect("Worker slice allocation failed");
        for (i, slot) in uninit_threads.iter_mut().enumerate() {
            slot.write(Worker {
                thread: Cell::new(None),
                should_stop: AtomicBool::new(false),
                rng: RefCell::new(SmallRng::seed_from_u64(i as u64)),
            });
        }
        // SAFETY: Every element of `uninit_threads` was initialized above.
        let threads = unsafe { uninit_threads.assume_init() };

        for worker_ref in threads.iter() {
            let worker_ptr: *mut c_void = (&raw const *worker_ref).cast_mut().cast();
            // SAFETY: `Worker::body` is a valid entry point and `worker_ptr` outlives the thread.
            let thread = unwrap_ok!(
                unsafe {
                    create_with_priority(
                        c"set_migrate_fn_stress_test worker".as_ptr(),
                        Worker::body,
                        worker_ptr,
                        DEFAULT_PRIORITY,
                    )
                },
                "Thread::Create failed."
            );
            worker_ref.thread.set(Some(thread));
            // SAFETY: `thread` was just created and has not been resumed yet.
            unsafe { thread.resume() };
        }

        // Periodically set/unset the migrate fn of the first thread.
        let first_thread = threads[0].thread.get().expect("initialized above");
        for i in 0..10000 {
            let _ = sleep_relative(DurationMono::from_micros(100));
            let callback = if (i & 1) != 0 {
                None
            } else {
                Some(MigrateFn::new(|thread: &Thread, stage: MigrateStage| {
                    Worker::migrate(thread, stage);
                }))
            };
            // SAFETY: `first_thread` is valid and alive until joined below.
            unsafe { first_thread.set_migrate_fn(callback) };
        }

        // Join threads.
        for worker in threads.iter() {
            // Inform the thread to stop.
            worker.should_stop.store(true, Ordering::SeqCst);

            let thread = worker.thread.get().expect("initialized above");
            // Wait for it to finish.
            loop {
                let deadline =
                    Deadline::after_mono(DurationMono::from_seconds(5), TimerSlack::none());
                // SAFETY: `thread` is valid and joined until it succeeds.
                if unsafe { thread.join(InstantMono(deadline.when().0)) }.is_ok() {
                    break;
                }

                // If the thread has not completed in 5 seconds, either the thread has
                // hung for an unknown reason or there may have been lost time due to
                // virtualization. Keep trying until the overall test times out to
                // differentiate between an indefinite hang and virtualization time
                // loss.
                //
                // TODO(https://fxbug.dev/42158849): We are currently seeing some flakes
                // in CI/CQ that cannot be reproduced locally. Once resolved, this
                // additional logging can be removed.
                // SAFETY: `thread` is still alive because `join` timed out.
                unsafe { thread.dump(true) };
                let mut bt = Backtrace::new();
                // SAFETY: `thread` is still alive and `bt` is a valid `Backtrace`.
                unsafe { thread.get_backtrace(&mut bt) };
                bt.print();
            }
        }
    }

    /// Tests that `set_context_switch_fn` invokes the context switch callback as expected.
    #[test]
    fn set_context_switch_fn_test() {
        // The worker thread will attempt to context switch.
        extern "C" fn worker_body(_arg: *mut c_void) -> i32 {
            Status::result_into_raw(sleep_relative(DurationMono::from_millis(1)))
        }
        // SAFETY: `worker_body` is a valid thread entry point that ignores its argument.
        let worker = unwrap_ok!(
            unsafe {
                create_with_priority(
                    c"set_context_switch_fn_test_worker".as_ptr(),
                    worker_body,
                    core::ptr::null_mut(),
                    DEFAULT_PRIORITY,
                )
            },
            "thread_create failed."
        );

        // Set the context switch function, and begin execution.
        let mut context_switches: i32 = 0;
        let switches_ptr = SendPtr(&raw mut context_switches);
        let context_switch_fn = ContextSwitchFn::new(move || {
            // SAFETY: Invoked exclusively under `worker`'s lock, and `context_switches` outlives
            // `worker` (joined below before being read).
            unsafe { *switches_ptr.as_ptr() += 1 };
        });
        // SAFETY: `worker` has not been resumed yet.
        unsafe {
            worker.set_context_switch_fn(Some(context_switch_fn));
            worker.resume();
        }

        // Wait for the worker thread to test itself.
        // SAFETY: `worker` is valid and joined exactly once here.
        let worker_retcode =
            unwrap_ok!(unsafe { worker.join(InstantMono::INFINITE) }, "Failed to join thread.");
        expect_eq!(worker_retcode, ZX_OK, "Worker thread failed.");
        // There are at least 4 context switches that occur as part of this test:
        // 1. When the thread is initially scheduled.
        // 2. When the thread is blocked for sleep.
        // 3. When the thread is rescheduled.
        // 4. When the thread exits.
        //
        // Additionally context switches may occur to additional scheduling events
        // during regular system operation.
        expect_ge!(context_switches, 4, "Context switch function was not called at least 4 times.");
    }

    /// Verifies that owned callbacks are dropped outside locks on replacement and thread teardown.
    #[test]
    fn callback_drop_test() {
        struct DropTracker {
            drops: SendPtr<AtomicU32>,
            dropped_with_ints_enabled: SendPtr<AtomicBool>,
        }
        impl Drop for DropTracker {
            fn drop(&mut self) {
                if crate::arch_rs::ints_disabled() {
                    // SAFETY: Points to stack-allocated atomic outliving `worker`.
                    unsafe { &*self.dropped_with_ints_enabled.0 }.store(false, Ordering::SeqCst);
                }
                // SAFETY: Points to stack-allocated atomic outliving `worker`.
                unsafe { &*self.drops.0 }.fetch_add(1, Ordering::SeqCst);
            }
        }

        extern "C" fn noop_worker(_arg: *mut c_void) -> i32 {
            0
        }
        // SAFETY: `noop_worker` is a valid thread entry point.
        let worker = unwrap_ok!(
            unsafe {
                create_with_priority(
                    c"callback_drop_test_worker".as_ptr(),
                    noop_worker,
                    core::ptr::null_mut(),
                    DEFAULT_PRIORITY,
                )
            },
            "thread_create failed."
        );

        let migrate_drops = AtomicU32::new(0);
        let migrate_ints_ok = AtomicBool::new(true);
        let cs_drops = AtomicU32::new(0);
        let cs_ints_ok = AtomicBool::new(true);

        let make_migrate = || {
            let tracker = DropTracker {
                drops: SendPtr((&raw const migrate_drops).cast_mut()),
                dropped_with_ints_enabled: SendPtr((&raw const migrate_ints_ok).cast_mut()),
            };
            MigrateFn::new(move |_: &Thread, _: MigrateStage| {
                let _ = &tracker;
            })
        };
        let make_cs = || {
            let tracker = DropTracker {
                drops: SendPtr((&raw const cs_drops).cast_mut()),
                dropped_with_ints_enabled: SendPtr((&raw const cs_ints_ok).cast_mut()),
            };
            ContextSwitchFn::new(move || {
                let _ = &tracker;
            })
        };

        // Install, clear, reinstall, replace (must drop old callbacks outside locks), and leave
        // the final callbacks installed for `Thread::drop` teardown on `join`. Also verify that
        // `THREAD_FLAG_HAS_MIGRATE_FN` and `has_migrate_fn_ptr` track `migrate_fn` presence.
        let check_has_migrate_fn = || {
            // SAFETY: `worker` is valid and has not yet been resumed.
            let worker_ref = unsafe { worker.as_ref() };
            single_chain_lock_guard_owned!(
                guard,
                worker_ref,
                IRQ_SAVE_OPTION,
                clt_tag!("callback_drop_test has_migrate_fn")
            );
            // SAFETY: `worker` is valid and `guard` holds its lock.
            (guard.proof().has_migrate_fn(), unsafe { Thread::has_migrate_fn_ptr(worker.as_ptr()) })
        };
        let has_migrate_flag = || {
            // SAFETY: `worker` is valid and has not yet been resumed.
            (unsafe { worker.as_ref() }.flags() & super::super::THREAD_FLAG_HAS_MIGRATE_FN) != 0
        };

        let (via_proof, via_ptr) = check_has_migrate_fn();
        expect_false!(via_proof);
        expect_false!(via_ptr);
        expect_false!(has_migrate_flag());

        // SAFETY: `worker` is valid and not yet resumed.
        unsafe { worker.set_migrate_fn(Some(make_migrate())) };
        let (via_proof, via_ptr) = check_has_migrate_fn();
        expect_true!(via_proof);
        expect_true!(via_ptr);
        expect_true!(has_migrate_flag());
        expect_eq!(migrate_drops.load(Ordering::SeqCst), 0);

        // SAFETY: `worker` is valid and not yet resumed.
        unsafe { worker.set_migrate_fn(None) };
        let (via_proof, via_ptr) = check_has_migrate_fn();
        expect_false!(via_proof);
        expect_false!(via_ptr);
        expect_false!(has_migrate_flag());
        expect_eq!(migrate_drops.load(Ordering::SeqCst), 1);

        // SAFETY: `worker` is valid and not yet resumed.
        unsafe {
            worker.set_migrate_fn(Some(make_migrate()));
            expect_eq!(migrate_drops.load(Ordering::SeqCst), 1);
            worker.set_migrate_fn(Some(make_migrate()));
            expect_eq!(migrate_drops.load(Ordering::SeqCst), 2);
        }
        let (via_proof, via_ptr) = check_has_migrate_fn();
        expect_true!(via_proof);
        expect_true!(via_ptr);
        expect_true!(has_migrate_flag());

        // SAFETY: `worker` is valid and not yet resumed.
        unsafe {
            worker.set_context_switch_fn(Some(make_cs()));
            expect_eq!(cs_drops.load(Ordering::SeqCst), 0);
            worker.set_context_switch_fn(Some(make_cs()));
            expect_eq!(cs_drops.load(Ordering::SeqCst), 1);

            worker.resume();
        }

        // SAFETY: `worker` is valid and joined once here, invoking `Thread`'s `PinnedDrop::drop`.
        let retcode =
            unwrap_ok!(unsafe { worker.join(InstantMono::INFINITE) }, "Failed to join thread.");
        expect_eq!(retcode, ZX_OK);
        expect_eq!(migrate_drops.load(Ordering::SeqCst), 3);
        expect_eq!(cs_drops.load(Ordering::SeqCst), 2);
        expect_true!(migrate_ints_ok.load(Ordering::SeqCst));
        expect_true!(cs_ints_ok.load(Ordering::SeqCst));
    }

    /// Tests enabling and disabling thread memory allocation state and nested guards.
    #[test]
    fn scoped_allocation_disabled_test() {
        // SAFETY: Called in a running kernel test thread context.
        let state = unsafe { &*current_memory_allocation_state() };
        expect_true!(state.is_enabled());

        // SAFETY: Balanced with `state.enable()` on the same thread immediately below.
        unsafe { state.disable() };
        expect_false!(state.is_enabled());
        // SAFETY: Balances `state.disable()` above on the same thread.
        unsafe { state.enable() };
        expect_true!(state.is_enabled());

        {
            expect_true!(state.is_enabled());
            {
                let _smad = ScopedMemoryAllocationDisabled::new();
                expect_false!(state.is_enabled());
                {
                    let _nested_smad = ScopedMemoryAllocationDisabled::new();
                    expect_false!(state.is_enabled());
                }
                expect_false!(state.is_enabled());
            }
            expect_true!(state.is_enabled());
        }
    }

    /// Tests capturing backtraces on the current thread via `current_get_backtrace`.
    #[test]
    fn backtrace_static_method_test() {
        let mut bt = Backtrace::new();
        current_get_backtrace(&mut bt);

        // Make sure we have at least one frames worth.
        assert_gt!(bt.size(), 1usize);

        bt.reset();
        // SAFETY: `crate::get_frame!()` returns the current stack frame pointer.
        unsafe { current_get_backtrace_with_fp(crate::get_frame!() as usize, &mut bt) };
        assert_gt!(bt.size(), 1usize);

        // See that we don't crash.
        bt.reset();
        // SAFETY: `0` is outside the current thread's stack bounds.
        unsafe { current_get_backtrace_with_fp(0, &mut bt) };
        assert_eq!(bt.size(), 0usize);
    }

    /// Tests capturing a backtrace on a running vs. blocked thread instance.
    #[test]
    fn backtrace_instance_method_test() {
        #[pin_data]
        struct Args {
            running: AtomicBool,
            #[pin]
            event: Event,
        }
        pin_init::stack_pin_init!(let args = pin_init::pin_init!(Args {
            running: AtomicBool::new(false),
            event <- Event::init_unsignaled(),
        }));

        extern "C" fn helper(raw_args: *mut c_void) -> i32 {
            // SAFETY: `raw_args` points to `args` pinned on the caller's stack, which outlives
            // this helper thread (joined before `args` is dropped).
            let args = unsafe { &*(raw_args as *const Args) };
            args.running.store(true, Ordering::SeqCst);

            // Busy wait.
            while args.running.load(Ordering::SeqCst) {
                libarch::r#yield();
            }

            // Block.
            let _ = args.event.wait_infinite();

            0
        }

        let args_ptr: *mut c_void = (&raw const *args).cast_mut().cast();
        // SAFETY: `helper` is a valid thread entry point and `args` outlives `t` (joined by
        // `cleanup` or explicitly below).
        let t = unwrap_ok!(unsafe {
            create_with_priority(c"backtrace helper".as_ptr(), helper, args_ptr, DEFAULT_PRIORITY)
        });
        let mut cleanup = zr::defer(|| {
            // SAFETY: `t` is valid and has not been joined if `cleanup` runs.
            let _ = unsafe { t.join(InstantMono::INFINITE) };
        });

        // SAFETY: `t` was just created and has not been resumed yet.
        unsafe { t.resume() };

        // Wait for the thread to run.
        while !args.running.load(Ordering::SeqCst) {
            libarch::r#yield();
        }

        // Can't take the backtrace of a running thread.
        let mut bt = Backtrace::new();
        // SAFETY: `t` points to a valid `Thread` and `bt` is a valid `Backtrace`; `get_backtrace`
        // checks `t`'s state under its lock and returns an empty backtrace for a running thread.
        unsafe { t.get_backtrace(&mut bt) };
        assert_eq!(0usize, bt.size());

        // Tell the thread to go block.
        args.running.store(false, Ordering::SeqCst);

        // Wait for it to block.
        let mut state = ThreadStateKind::Running;
        while state != ThreadStateKind::Blocked {
            let _ = sleep_relative(DurationMono::from_micros(200));
            // SAFETY: `t` is valid and alive until joined below.
            let t_ref = unsafe { &*t.as_ptr() };
            single_chain_lock_guard_owned!(
                guard,
                t_ref,
                IRQ_SAVE_OPTION,
                clt_tag!("backtrace_instance_method_test")
            );
            state = guard.proof().state();
        }

        // See that we can backtrace a blocked thread.
        bt.reset();
        // SAFETY: `t` is blocked in `args.event.wait_infinite()` and `bt` is a valid `Backtrace`.
        unsafe { t.get_backtrace(&mut bt) };
        assert_gt!(bt.size(), 0usize);

        args.event.signal();

        cleanup.cancel();
        // SAFETY: `cleanup` was cancelled, so `t` is joined exactly once here.
        let result = unwrap_ok!(unsafe { t.join(InstantMono::INFINITE) });
        assert_eq!(ZX_OK, result);
    }

    /// ScopedMemoryStall is currently meant to be a no-op when executed in a kernel-only thread.
    #[test]
    fn scoped_memory_stall_test() {
        // This test verifies that it, indeed, does not modify the thread's state.
        let current_thread: *const Thread = current_get();

        // Verify previous state.
        {
            let _preempt_disable = AnnotatedAutoPreemptDisabler::new();
            // SAFETY: `_preempt_disable` holds preemption disabled on the current thread and no
            // concurrent writes to `memory_stall_state` occur.
            let state = unsafe { super::super::memory_stall_state(current_thread) };
            assert_eq!(ThreadStallState::IgnoredKernelOnly, state);
        }

        // Enter a memory stall and verify that the state has not changed.
        {
            let _scoped_memory_stall = ScopedMemoryStall::new();
            let _preempt_disable = AnnotatedAutoPreemptDisabler::new();
            // SAFETY: `_preempt_disable` holds preemption disabled on the current thread and no
            // concurrent writes to `memory_stall_state` occur.
            let state = unsafe { super::super::memory_stall_state(current_thread) };
            assert_eq!(ThreadStallState::IgnoredKernelOnly, state);
        }

        // After exiting the memory stall, verify that the state has not changed.
        {
            let _preempt_disable = AnnotatedAutoPreemptDisabler::new();
            // SAFETY: `_preempt_disable` holds preemption disabled on the current thread and no
            // concurrent writes to `memory_stall_state` occur.
            let state = unsafe { super::super::memory_stall_state(current_thread) };
            assert_eq!(ThreadStallState::IgnoredKernelOnly, state);
        }
    }

    /// Verify CPU affinity, runtime, last CPU, aspace ref, lock flow ID, and kernel fault checks.
    #[test]
    fn test_phase1_queries_and_accessors() {
        // SAFETY: Threading is initialized when unit tests run.
        let current = unsafe { ThreadPtr::current() };

        // CPU affinity and soft affinity round-trip.
        // SAFETY: Current thread is alive and no locks are held.
        let orig_hard = unsafe { current.get_cpu_affinity() };
        // SAFETY: Same as above.
        let orig_soft = unsafe { current.get_soft_cpu_affinity() };
        let boot_mask = cpu_num_to_mask(BOOT_CPU_ID);
        // SAFETY: Restoring soft affinity on the current thread.
        let prev_soft = unsafe { current.set_soft_cpu_affinity(boot_mask) };
        expect_eq!(prev_soft, orig_soft);
        // SAFETY: Reading soft affinity on the current thread.
        expect_eq!(unsafe { current.get_soft_cpu_affinity() }, boot_mask);
        // SAFETY: Restoring original soft affinity on the current thread.
        expect_eq!(unsafe { current.set_soft_cpu_affinity(orig_soft) }, boot_mask);
        // SAFETY: Reading hard affinity on the current thread.
        expect_eq!(unsafe { current.get_cpu_affinity() }, orig_hard);

        // Runtime and LastCpu queries.
        // SAFETY: Current thread is alive and no locks are held.
        let rt1 = unsafe { current.runtime() };
        // SAFETY: Same as above.
        let rt2 = unsafe { current_runtime() };
        expect_ge!(rt1.0, 0);
        expect_ge!(rt2.0, rt1.0);
        // SAFETY: Current thread is alive and no locks are held.
        let last = unsafe { current.last_cpu() };
        expect_ne!(last, INVALID_CPU);

        // The unittest runner thread has a user address space attached, while a freshly created
        // kernel thread has none.
        // SAFETY: Current thread is alive and no locks are held.
        expect_true!(unsafe { current.as_ref().get_aspace_ref() }.is_some());
        let empty = unwrap_some!(Thread::create_empty());
        // SAFETY: `empty` is a valid, unscheduled `Thread` owned exclusively here.
        expect_true!(unsafe { empty.as_ref().get_aspace_ref() }.is_none());
        // SAFETY: `empty` was allocated by `create_empty` and never scheduled or added to lists.
        unsafe { Thread::delete(empty.as_ptr()) };

        // Lock flow ID allocation.
        // SAFETY: Current thread is alive.
        let prev_flow = unsafe { current.lock_flow_id() };
        // SAFETY: Same as above.
        let next1 = unsafe { current.take_next_lock_flow_id() };
        expect_ne!(next1, 0);
        // SAFETY: Same as above.
        expect_eq!(unsafe { current.lock_flow_id() }, next1);
        // SAFETY: Same as above.
        let next2 = unsafe { current.take_next_lock_flow_id() };
        expect_ne!(next2, next1);
        // SAFETY: Same as above.
        expect_eq!(unsafe { current.lock_flow_id() }, next2);
        // Restore previous flow ID.
        // SAFETY: Current thread is alive.
        unsafe { current.as_ref() }.lock_flow_id.store(prev_flow);

        // Faults on kernel addresses always return ZX_ERR_NOT_FOUND.
        let kernel_va = core::ptr::from_ref(&prev_flow) as usize;
        // SAFETY: Unit tests run on an initialized `THREAD_RUNNING` thread in blockable context
        // (`!blocking_disallowed()`) with interrupts enabled, no locks or `ChainLockTransaction`
        // held, and no aliasing Rust references to any `DeferredDeleteScope`; `kernel_va` is a
        // kernel address.
        unsafe {
            expect_err!(page_fault(kernel_va, 0), Status::NOT_FOUND);
            expect_err!(soft_fault(kernel_va, 0), Status::NOT_FOUND);
            expect_err!(soft_fault_in_range(kernel_va, 0, 1), Status::NOT_FOUND);
            expect_err!(accessed_fault(kernel_va), Status::NOT_FOUND);
        }
    }

    /// Verify `sleep_slack` clamping and 10% slack calculation.
    #[test]
    fn test_sleep_slack() {
        let now = InstantMono(1_000_000_000);
        // Past deadline clamps to MIN_SLEEP_SLACK.
        expect_eq!(sleep_slack(InstantMono(500_000_000), now).0, MIN_SLEEP_SLACK.0);
        // Equal deadline clamps to MIN_SLEEP_SLACK.
        expect_eq!(sleep_slack(now, now).0, MIN_SLEEP_SLACK.0);
        // Very small positive delta (5 us -> 0.5 us) clamps to MIN_SLEEP_SLACK (1 us).
        expect_eq!(sleep_slack(now + DurationMono::from_micros(5), now).0, MIN_SLEEP_SLACK.0);
        // 100 us delta -> 10 us slack.
        expect_eq!(
            sleep_slack(now + DurationMono::from_micros(100), now).0,
            DurationMono::from_micros(10).0
        );
        // 20 s delta -> 2 s slack, clamped to MAX_SLEEP_SLACK (1 s).
        expect_eq!(sleep_slack(now + DurationMono::from_seconds(20), now).0, MAX_SLEEP_SLACK.0);
    }

    /// Verify `yield`, `reschedule`, and `sleep*` entry points.
    #[test]
    fn test_sleep_and_scheduler_entrypoints() {
        r#yield();
        reschedule();

        let now = current_mono_time();
        // Past deadline returns immediately without blocking.
        expect_true!(sleep_etc(&Deadline::no_slack(now.into()), Interruptible::No, now).is_ok());
        expect_true!(sleep(InstantMono(0)).is_ok());
        expect_true!(sleep_relative(DurationMono(0)).is_ok());
        expect_true!(sleep_interruptible(InstantMono(0)).is_ok());

        // Short real sleep to exercise timer setup, block, handle_sleep, and unsleep.
        expect_true!(sleep_relative(DurationMono::from_micros(50)).is_ok());
    }

    /// Verifies `Thread::owner_name`, `thread_state_to_str`, and `thread_id_to_thread_slow`.
    #[test]
    fn owner_name_state_str_and_id_lookup() {
        expect_true!(thread_state_to_str(ThreadStateKind::Initial as u8) == "init");
        expect_true!(thread_state_to_str(ThreadStateKind::Suspended as u8) == "susp");
        expect_true!(thread_state_to_str(ThreadStateKind::Ready as u8) == "rdy");
        expect_true!(thread_state_to_str(ThreadStateKind::Running as u8) == "run");
        expect_true!(thread_state_to_str(ThreadStateKind::Blocked as u8) == "blok");
        expect_true!(thread_state_to_str(ThreadStateKind::BlockedReadLock as u8) == "blok");
        expect_true!(thread_state_to_str(ThreadStateKind::Sleeping as u8) == "slep");
        expect_true!(thread_state_to_str(ThreadStateKind::Death as u8) == "deth");
        expect_true!(thread_state_to_str(u8::MAX) == "unkn");

        // SAFETY: Called in a running kernel test thread context.
        let current = unsafe { ThreadPtr::current() };
        let mut owner = [0xffu8; ZX_MAX_NAME_LEN];
        // SAFETY: `current` points to the valid current thread.
        unsafe { current.as_ref() }.owner_name(&mut owner);
        expect_true!(&owner[..7] == b"kernel\0");

        // SAFETY: `current` points to the valid current thread.
        let current_tid = unsafe { current.tid() };
        let (found_ptr, invalid_none) = {
            ksync::lock!(
                let list_guard =
                    Thread::get_list_lock().lock_policy::<super::super::IrqSavePolicy>()
            );
            // SAFETY: `init_early()` completed during early boot before kernel tests run.
            let found_ptr = unsafe { thread_id_to_thread_slow(current_tid, list_guard.token()) }
                .map_or(core::ptr::null(), core::ptr::from_ref);
            // SAFETY: `init_early()` completed during early boot before kernel tests run.
            let invalid_none =
                unsafe { thread_id_to_thread_slow(ZX_KOID_INVALID, list_guard.token()) }.is_none();
            (found_ptr, invalid_none)
        };
        expect_eq!(found_ptr, current.as_ptr());
        expect_true!(invalid_none);
    }

    /// Verifies `set_rseq_accessor` and `signal_check_restartable_sequence_if_needed`.
    #[test]
    fn rseq_accessor_and_signal_if_needed() {
        use crate::page_map::{Accessor, PageMap};
        use crate::vm::pmm;
        use crate::vm::vm_object_paged::VmObjectPaged;
        use fbl::HasRefCount;
        use zx_types::zx_rseq_t;

        const VMO_OPTIONS: u32 = 0;
        const PMM_ALLOC_FLAGS: u32 = pmm::ALLOC_FLAG_ANY | pmm::ALLOC_FLAG_CAN_WAIT;
        let vmo =
            unwrap_ok!(VmObjectPaged::create(PMM_ALLOC_FLAGS, VMO_OPTIONS, page::SIZE as u64));
        expect_eq!(1, vmo.ref_count().ref_count_debug());

        let raw = Thread::create_for_test();
        assert_true!(!raw.is_null());
        let cleanup = zr::defer(|| {
            // SAFETY: `raw` was allocated by `Thread::create_for_test` and is unscheduled.
            unsafe { Thread::destroy_for_test(raw) };
        });

        // SAFETY: `raw` is a valid, unscheduled test `Thread` owned exclusively by this test.
        unsafe {
            let ptr = unwrap_some!(ThreadPtr::from_raw(raw));

            // Fresh thread has no valid rseq accessor and does not raise THREAD_SIGNAL_CHECK_RSEQ.
            expect_eq!(Thread::signals_ptr(raw) & super::super::THREAD_SIGNAL_CHECK_RSEQ, 0);
            ptr.signal_check_restartable_sequence_if_needed();
            expect_eq!(Thread::signals_ptr(raw) & super::super::THREAD_SIGNAL_CHECK_RSEQ, 0);

            // Installing a valid accessor raises `THREAD_SIGNAL_CHECK_RSEQ`, and clearing it then
            // calling `signal_check_restartable_sequence_if_needed` raises it again.
            let accessor = unwrap_ok!(PageMap::get().make_accessor::<zx_rseq_t>(vmo.clone(), 0));
            assert_true!(accessor.is_valid());
            expect_ge!(vmo.ref_count().ref_count_debug(), 2);
            ptr.set_rseq_accessor(accessor);
            expect_ne!(Thread::signals_ptr(raw) & super::super::THREAD_SIGNAL_CHECK_RSEQ, 0);
            Thread::clear_signals_ptr(raw, super::super::THREAD_SIGNAL_CHECK_RSEQ);
            ptr.signal_check_restartable_sequence_if_needed();
            expect_ne!(Thread::signals_ptr(raw) & super::super::THREAD_SIGNAL_CHECK_RSEQ, 0);

            // Clearing the accessor releases the PageMap Entry reference (returning VMO ref-count
            // to 1), does not raise `THREAD_SIGNAL_CHECK_RSEQ`, and stops
            // `signal_check_restartable_sequence_if_needed` from raising it.
            Thread::clear_signals_ptr(raw, super::super::THREAD_SIGNAL_CHECK_RSEQ);
            ptr.set_rseq_accessor(Accessor::default());
            expect_eq!(Thread::signals_ptr(raw) & super::super::THREAD_SIGNAL_CHECK_RSEQ, 0);
            expect_eq!(1, vmo.ref_count().ref_count_debug());
            ptr.signal_check_restartable_sequence_if_needed();
            expect_eq!(Thread::signals_ptr(raw) & super::super::THREAD_SIGNAL_CHECK_RSEQ, 0);

            // Re-install a valid accessor and verify `Thread::drop` releases it on destruction.
            let accessor = unwrap_ok!(PageMap::get().make_accessor::<zx_rseq_t>(vmo.clone(), 0));
            assert_true!(accessor.is_valid());
            expect_ge!(vmo.ref_count().ref_count_debug(), 2);
            ptr.set_rseq_accessor(accessor);
        }

        drop(cleanup);
        expect_eq!(1, vmo.ref_count().ref_count_debug());
    }

    /// Tests formatting idle and cpu_init thread names into a 16-byte stack buffer.
    #[test]
    fn format_cpu_name_test() {
        let mut buf = [0xffu8; 16];
        let s = format_cpu_name(&mut buf, b"idle ", 0);
        expect_true!(s == b"idle 0");
        expect_eq!(buf[6], 0);

        let mut buf = [0xffu8; 16];
        let s = format_cpu_name(&mut buf, b"idle ", 7);
        expect_true!(s == b"idle 7");
        expect_eq!(buf[6], 0);

        let mut buf = [0xffu8; 16];
        let s = format_cpu_name(&mut buf, b"idle ", 10);
        expect_true!(s == b"idle 10");
        expect_eq!(buf[7], 0);

        let mut buf = [0xffu8; 16];
        let s = format_cpu_name(&mut buf, b"", 42);
        expect_true!(s == b"42");
        expect_eq!(buf[2], 0);

        let mut buf = [0xffu8; 16];
        let s = format_cpu_name(&mut buf, b"cpu_init ", 123);
        expect_true!(s == b"cpu_init 123");
        expect_eq!(buf[12], 0);

        // `u32::MAX` (10 digits) + `"idle "` (5 bytes) == 15 bytes + NUL fits exactly.
        let mut buf = [0xffu8; 16];
        let s = format_cpu_name(&mut buf, b"idle ", u32::MAX);
        expect_true!(s == b"idle 4294967295");
        expect_eq!(buf[15], 0);

        // `"cpu_init "` (9 bytes) + `u32::MAX` (10 digits) truncates to 15 bytes + NUL.
        let mut buf = [0xffu8; 16];
        let s = format_cpu_name(&mut buf, b"cpu_init ", u32::MAX);
        expect_true!(s == b"cpu_init 429496");
        expect_eq!(buf[15], 0);

        // Prefix of 15+ bytes truncates cleanly to 15 bytes + NUL with no room for digits.
        let mut buf = [0xffu8; 16];
        let s = format_cpu_name(&mut buf, b"0123456789abcde", 9);
        expect_true!(s == b"0123456789abcde");
        expect_eq!(buf[15], 0);

        let mut buf = [0xffu8; 16];
        let s = format_cpu_name(&mut buf, b"0123456789abcdefXYZ", 99);
        expect_true!(s == b"0123456789abcde");
        expect_eq!(buf[15], 0);
    }

    /// Verifies native Rust `Thread` heap allocation and in-place initialization/destruction.
    #[test]
    fn native_thread_create_empty_and_init_in_place_test() {
        let t = unwrap_some!(Thread::create_empty()).as_ptr();

        {
            // SAFETY: `t` is a freshly constructed, exclusively owned `Thread` and stays live
            // until `Thread::delete(t)` below.
            let t_ref = unsafe { &*t };
            expect_ne!(t_ref.tid(), 0);
            expect_eq!(t_ref.pid(), ZX_KOID_INVALID);
            let mut name_buf = [0xffu8; ZX_MAX_NAME_LEN];
            t_ref.name_bytes(&mut name_buf);
            expect_eq!(name_buf[0], 0);
            expect_eq!(t_ref.sampling_session.load(), Thread::INVALID_SAMPLING_SESSION);
            expect_eq!(t_ref.get_soft_cpu_affinity(), CPU_MASK_ALL);

            thread_lock_guard!(
                guard,
                // SAFETY: `t` stays live past this scope, no CLT is active on this CPU, and we do
                // not block.
                unsafe { ThreadLockGuard::target(t, clt_tag!("native_thread_create_empty_test")) }
            );
            {
                let proof = guard.proof();
                expect_eq!(proof.state(), ThreadStateKind::Initial);
                expect_true!(proof.can_own_wait_queues());
            }
            expect_false!(guard.is_user_state_saved_locked());
            let ss = guard.scheduler_state();
            expect_eq!(ss.curr_cpu(), INVALID_CPU);
            expect_eq!(ss.last_cpu(), INVALID_CPU);
            expect_eq!(ss.hard_affinity(), CPU_MASK_ALL);
        }

        // SAFETY: `t` was allocated by `Thread::create_empty()` and has no remaining references.
        unsafe { Thread::delete(t) };

        // Exercise caller-owned in-place construction and destruction on heap-allocated storage
        // (avoiding placing a ~2.6 KiB `Thread` on the kernel stack).
        let mut storage = unwrap_ok!(kalloc::Box::<Thread>::try_new_uninit());
        let storage_ptr: *mut core::mem::MaybeUninit<Thread> = &raw mut *storage;

        // Short name initialization + in-place drop.
        {
            // SAFETY: `storage_ptr` is heap-allocated, aligned, exclusively owned, and stays
            // pinned until `drop_in_place` completes.
            unsafe { Thread::init_in_place(storage_ptr, b"in_place_test") };
            let _drop_thread = zr::defer(|| {
                // SAFETY: `storage_ptr` holds a live `Thread` initialized by
                // `Thread::init_in_place`, and this guard runs before `storage` is freed even on
                // early test failure.
                unsafe { core::ptr::drop_in_place(storage_ptr.cast::<Thread>()) };
            });

            // SAFETY: `storage_ptr` was just initialized by `Thread::init_in_place`.
            let t_ref = unsafe { &*storage_ptr.cast::<Thread>() };
            let mut name_buf = [0xffu8; ZX_MAX_NAME_LEN];
            t_ref.name_bytes(&mut name_buf);
            let got = unwrap_some!(CStr::from_bytes_until_nul(&name_buf).ok()).to_bytes();
            expect_true!(got == b"in_place_test");
        }

        // Overlong name truncation + NUL termination + in-place drop.
        {
            let overlong = b"0123456789abcdef0123456789abcdef_EXTRA_BYTES";
            // SAFETY: `storage_ptr` is writable, aligned, exclusively owned, and stays pinned
            // until `drop_in_place` completes.
            unsafe { Thread::init_in_place(storage_ptr, overlong) };
            let _drop_thread = zr::defer(|| {
                // SAFETY: `storage_ptr` holds a live `Thread` initialized by
                // `Thread::init_in_place`, and this guard runs before `storage` is freed even on
                // early test failure.
                unsafe { core::ptr::drop_in_place(storage_ptr.cast::<Thread>()) };
            });

            // SAFETY: `storage_ptr` was just initialized by `Thread::init_in_place`.
            let t_ref = unsafe { &*storage_ptr.cast::<Thread>() };
            let mut name_buf = [0xffu8; ZX_MAX_NAME_LEN];
            t_ref.name_bytes(&mut name_buf);
            let got = unwrap_some!(CStr::from_bytes_until_nul(&name_buf).ok()).to_bytes();
            expect_eq!(got.len(), ZX_MAX_NAME_LEN - 1);
            expect_true!(got == &overlong[..ZX_MAX_NAME_LEN - 1]);
            expect_eq!(name_buf[ZX_MAX_NAME_LEN - 1], 0);
        }
    }

    /// Verifies native Rust `ThreadLockGuard` acquisition, inspection, release, and re-acquisition.
    #[test]
    fn native_thread_lock_guard_test() {
        let t = unwrap_some!(Thread::create_empty()).as_ptr();

        {
            // SAFETY: `t` is a freshly constructed, exclusively owned `Thread` and stays live
            // until `Thread::delete(t)` below.
            let t_ref = unsafe { &*t };
            expect_true!(t_ref.lock().is_unlocked());

            for _ in 0..2 {
                {
                    thread_lock_guard!(
                        guard,
                        // SAFETY: `t` stays live past this scope, no CLT is active on this CPU, and
                        // we do not block.
                        unsafe {
                            ThreadLockGuard::target(t, clt_tag!("native_thread_lock_guard_test"))
                        }
                    );
                    expect_false!(t_ref.lock().is_unlocked());
                    expect_eq!(guard.thread(), t);
                    expect_true!(core::ptr::eq(guard.proof().owner(), t));
                    expect_false!(guard.is_user_state_saved_locked());
                    expect_eq!(guard.scheduler_state().curr_cpu(), INVALID_CPU);
                }
                expect_true!(t_ref.lock().is_unlocked());
            }
        }

        // SAFETY: `t` was allocated by `Thread::create_empty()` and has no remaining references.
        unsafe { Thread::delete(t) };
    }

    /// Verifies native `current_switch_aspace` and `current_clear_aspace` round-trip.
    #[test]
    fn current_switch_and_clear_aspace_test() {
        let kernel_aspace = crate::vm::vm_aspace::VmAspace::kernel_aspace_ref();
        let kernel_aspace_ptr = fbl::RefPtr::as_ptr(&kernel_aspace).cast_mut();

        // Keep interrupts disabled across the temporary aspace swap so no IRQ or reschedule can
        // observe the test's transient `aspace` state. Restore `orig` before re-enabling
        // interrupts and running `expect_*!` assertions (which may log/allocate).
        let (orig, after_set, cleared, after_clear, after_restore) = {
            let _irqd = crate::arch_rs::InterruptDisableGuard::new();
            // SAFETY: The current thread is live, the kernel aspace is never released (valid even
            // if observed cross-CPU), interrupts are disabled so no reschedule or MMU switch
            // occurs, and we restore `orig` before re-enabling interrupts.
            let orig = unsafe { super::super::current_switch_aspace(&kernel_aspace) };
            // SAFETY: The current thread is live and interrupts are disabled.
            let after_set = unsafe { super::super::active_aspace(current_get()) };
            // SAFETY: The current thread is live and interrupts are disabled.
            let cleared = unsafe { super::super::current_clear_aspace() };
            // SAFETY: The current thread is live and interrupts are disabled.
            let after_clear = unsafe { super::super::active_aspace(current_get()) };
            // SAFETY: Restoring the original `aspace` pointer before re-enabling interrupts.
            let _ = unsafe { super::super::current::switch_aspace_raw(current_get(), orig) };
            // SAFETY: The current thread is live and interrupts are disabled.
            let after_restore = unsafe { super::super::active_aspace(current_get()) };
            (orig, after_set, cleared, after_clear, after_restore)
        };

        expect_eq!(after_set, kernel_aspace_ptr);
        expect_eq!(cleared, kernel_aspace_ptr);
        expect_true!(after_clear.is_null());
        expect_eq!(after_restore, orig);
    }

    const HANDLE_TEST_TIMEOUT: DurationMono = DurationMono::from_seconds(10);

    fn handle_test_deadline() -> InstantMono {
        InstantMono(current_mono_time().0.saturating_add(HANDLE_TEST_TIMEOUT.0))
    }

    /// Polls `cond` with bounded exponential backoff until it returns `true` or `timeout` elapses.
    fn wait_for_cond_bounded(mut cond: impl FnMut() -> bool, timeout: DurationMono) -> bool {
        let deadline = InstantMono(current_mono_time().0.saturating_add(timeout.0));
        let mut wait_duration = DurationMono::from_micros(1);
        while !cond() {
            if current_mono_time().0 >= deadline.0 {
                return cond();
            }
            let _ = sleep_relative(wait_duration);
            wait_duration = DurationMono(
                (wait_duration.0 + (wait_duration.0 / 10 + 1)).min(DurationMono::from_millis(10).0),
            );
        }
        true
    }

    /// Returns `true` if `raw` has transitioned to `ThreadStateKind::Death`.
    ///
    /// # Safety
    ///
    /// `raw` must point to a valid, live, non-freed `Thread` for the duration of this call (until
    /// the thread lock is released on return, for example while owned by a `ThreadHandle`).
    ///
    /// # Panics
    ///
    /// Panics if a `ChainLockTransaction` is active on the current CPU.
    unsafe fn is_thread_dead(raw: ThreadPtr) -> bool {
        crate::kconcurrent::assert_no_transaction_active();
        thread_lock_guard!(
            guard,
            // SAFETY: Caller guarantees `raw` is non-null and stays live until `guard` finishes
            // dropping on return; `assert_no_transaction_active()` verified no
            // `ChainLockTransaction` is active on this CPU; and `guard.proof().state()` neither
            // starts a nested transaction nor blocks.
            unsafe { ThreadLockGuard::target(raw.as_raw(), clt_tag!("thread_test_is_dead")) }
        );
        guard.proof().state() == ThreadStateKind::Death
    }

    /// Verifies `NewThreadHandle` drop, `forget`, `into_raw`, `detach_and_resume`, and `resume`.
    #[test]
    fn test_new_thread_handle_lifecycle() {
        static RUNS: AtomicI32 = AtomicI32::new(0);
        static NEVER_RUNS_EXECUTED: AtomicBool = AtomicBool::new(false);
        static DETACH_RESUME_RAN: AtomicBool = AtomicBool::new(false);

        extern "C" fn never_runs(_arg: *mut c_void) -> i32 {
            NEVER_RUNS_EXECUTED.store(true, Ordering::SeqCst);
            0
        }

        extern "C" fn count_and_return(_arg: *mut c_void) -> i32 {
            RUNS.fetch_add(1, Ordering::SeqCst);
            1337
        }

        extern "C" fn detach_resume_entry(_arg: *mut c_void) -> i32 {
            DETACH_RESUME_RAN.store(true, Ordering::Release);
            0
        }

        RUNS.store(0, Ordering::SeqCst);
        NEVER_RUNS_EXECUTED.store(false, Ordering::SeqCst);
        DETACH_RESUME_RAN.store(false, Ordering::SeqCst);

        let tid = {
            // SAFETY: `never_runs` ignores its argument and is never resumed.
            let thread: NewThreadHandle = unwrap_ok!(unsafe {
                ThreadBuilder::new("unstarted_drop").create_raw(never_runs, core::ptr::null_mut())
            });
            // SAFETY: `thread` owns a live `Thread`.
            expect_true!(unsafe { thread.as_raw().name() }.as_bytes() == b"unstarted_drop");
            // SAFETY: `thread` owns a live `Thread`.
            let tid = unsafe { thread.as_raw().tid() };
            expect_true!(on_thread_list(tid));
            tid
        };
        expect_false!(on_thread_list(tid));

        // SAFETY: `never_runs` ignores its argument and is never resumed.
        let explicit = unwrap_ok!(unsafe {
            ThreadBuilder::new_bytes(b"unstarted_forget")
                .create_raw(never_runs, core::ptr::null_mut())
        });
        // SAFETY: `explicit` owns a live `Thread`.
        expect_true!(unsafe { explicit.as_raw().name() }.as_bytes() == b"unstarted_forget");
        // SAFETY: `explicit` owns a live `Thread`.
        let explicit_tid = unsafe { explicit.as_raw().tid() };
        expect_true!(on_thread_list(explicit_tid));
        explicit.forget();
        expect_false!(on_thread_list(explicit_tid));

        // SAFETY: `never_runs` ignores its argument and is never resumed.
        let raw_unstarted = unwrap_ok!(unsafe {
            ThreadBuilder::new("unstarted_into_raw").create_raw(never_runs, core::ptr::null_mut())
        });
        // SAFETY: `raw_unstarted` owns a live `Thread`.
        let raw_tid = unsafe { raw_unstarted.as_raw().tid() };
        let raw = raw_unstarted.into_raw();
        expect_true!(on_thread_list(raw_tid));
        // SAFETY: `raw` is an unstarted thread uniquely owned via `into_raw()` and not used again.
        unsafe { raw.forget() };
        expect_false!(on_thread_list(raw_tid));
        expect_false!(NEVER_RUNS_EXECUTED.load(Ordering::SeqCst));

        // SAFETY: `count_and_return` touches only static atomics and returns in normal context.
        let started = unwrap_ok!(unsafe {
            ThreadBuilder::new("core_run").create_raw(count_and_return, core::ptr::null_mut())
        });
        // SAFETY: `started` owns a live `Thread`.
        let started_tid = unsafe { started.as_raw().tid() };
        let handle = started.resume();
        expect_eq!(handle.join(), 1337);
        expect_eq!(RUNS.load(Ordering::SeqCst), 1);
        expect_false!(on_thread_list(started_tid));

        // SAFETY: `detach_resume_entry` touches only static atomics and returns in normal context.
        let detached = unwrap_ok!(unsafe {
            ThreadBuilder::new("detach_resume")
                .create_raw(detach_resume_entry, core::ptr::null_mut())
        });
        // SAFETY: `detached` owns a live `Thread`.
        let detached_tid = unsafe { detached.as_raw().tid() };
        detached.detach_and_resume();
        expect_true!(wait_for_cond_bounded(
            || DETACH_RESUME_RAN.load(Ordering::Acquire) && !on_thread_list(detached_tid),
            HANDLE_TEST_TIMEOUT,
        ));
    }

    /// Verifies `ThreadBuilder::create_raw`, `join_deadline` (timeout and success), and `TimedOut`.
    #[test]
    fn test_thread_builder_create_raw_and_join_deadline() {
        /// # Safety
        ///
        /// `arg` must point to a live `Event` that outlives this thread.
        unsafe extern "C" fn wait_and_return(arg: *mut c_void) -> i32 {
            // SAFETY: Caller guarantees `arg` points to a live `Event`.
            let event = unsafe { &*arg.cast::<Event>() };
            match event.wait_deadline(handle_test_deadline(), Interruptible::No) {
                Ok(()) => 42,
                Err(_) => -1,
            }
        }

        pin_init::stack_pin_init!(let release = Event::init_unsignaled());
        let release_ptr = core::ptr::from_ref(&*release).cast_mut().cast::<c_void>();

        // SAFETY: `wait_and_return` only accesses `release`, which outlives the joined thread, and
        // returns in normal blockable thread context with interrupts enabled and no locks held.
        let unstarted = unwrap_ok!(unsafe {
            ThreadBuilder::new("builder_raw").create_raw(wait_and_return, release_ptr)
        });
        // SAFETY: `unstarted` owns a live `Thread`.
        expect_true!(unsafe { unstarted.as_raw().name() }.as_bytes() == b"builder_raw");
        // SAFETY: `unstarted` owns a live `Thread`.
        let tid = unsafe { unstarted.as_raw().tid() };
        expect_true!(on_thread_list(tid));

        // A past deadline must time out and return ownership of the handle in `TimedOut`.
        let timeout: TimedOut = match unstarted.resume().join_deadline(InstantMono(0)) {
            Ok(_) => {
                release.signal();
                assert_true!(false, "blocked thread unexpectedly exited before release");
                return false;
            }
            Err(timeout) => timeout,
        };
        expect_eq!(timeout.status().into_raw(), ZX_ERR_TIMED_OUT);
        // SAFETY: `timeout.handle()` owns a live `Thread`.
        expect_eq!(unsafe { timeout.handle().as_raw().tid() }, tid);

        release.signal();
        let retcode = match timeout.into_handle().join_deadline(handle_test_deadline()) {
            Ok(retcode) => retcode,
            Err(timed_out) => {
                // `wait_and_return` borrows stack-pinned `release` with a bounded wait, so join it
                // before returning to avoid a stack UAF.
                let _ = timed_out.into_handle().join();
                assert_true!(false, "released thread timed out in join_deadline");
                return false;
            }
        };
        expect_eq!(retcode, 42);
        expect_false!(on_thread_list(tid));
    }

    /// Verifies `ThreadHandle::detach` (running and exited) and `ThreadHandle::leak`.
    #[test]
    fn test_thread_handle_detach_and_leak() {
        static DETACH_STARTED: AtomicBool = AtomicBool::new(false);
        static DETACH_RELEASE: AtomicBool = AtomicBool::new(false);
        static DETACH_WAIT_OK: AtomicBool = AtomicBool::new(false);
        static DETACH_DONE: AtomicBool = AtomicBool::new(false);

        extern "C" fn detach_running_worker(_arg: *mut c_void) -> i32 {
            DETACH_STARTED.store(true, Ordering::Release);
            let ok = wait_for_cond_bounded(
                || DETACH_RELEASE.load(Ordering::Acquire),
                HANDLE_TEST_TIMEOUT,
            );
            DETACH_WAIT_OK.store(ok, Ordering::Release);
            DETACH_DONE.store(true, Ordering::Release);
            0
        }

        extern "C" fn quick_exit_worker(_arg: *mut c_void) -> i32 {
            19
        }

        DETACH_STARTED.store(false, Ordering::SeqCst);
        DETACH_RELEASE.store(false, Ordering::SeqCst);
        DETACH_WAIT_OK.store(false, Ordering::SeqCst);
        DETACH_DONE.store(false, Ordering::SeqCst);

        // 1. Detaching a running thread defers resource reclamation until exit (`FreeDpc`).
        // SAFETY: `detach_running_worker` touches only static atomics and returns cleanly.
        let running = unwrap_ok!(unsafe {
            ThreadBuilder::new("detach_running")
                .create_raw(detach_running_worker, core::ptr::null_mut())
        });
        // SAFETY: `running` owns a live `Thread`.
        let running_tid = unsafe { running.as_raw().tid() };
        let running_guard = DropGuard::new(running.resume(), |h| {
            DETACH_RELEASE.store(true, Ordering::Release);
            if let Err(timed_out) = h.join_deadline(handle_test_deadline()) {
                timed_out.into_handle().detach();
            }
        });
        assert_true!(
            wait_for_cond_bounded(|| DETACH_STARTED.load(Ordering::Acquire), HANDLE_TEST_TIMEOUT),
            "detached running worker did not start"
        );
        DropGuard::dismiss(running_guard).detach();
        DETACH_RELEASE.store(true, Ordering::Release);
        expect_true!(wait_for_cond_bounded(
            || DETACH_DONE.load(Ordering::Acquire) && !on_thread_list(running_tid),
            HANDLE_TEST_TIMEOUT,
        ));
        expect_true!(DETACH_WAIT_OK.load(Ordering::Acquire));

        // 2. Detaching an already-exited thread synchronously frees it before returning.
        // SAFETY: `quick_exit_worker` ignores its argument and returns cleanly.
        let exited = unwrap_ok!(unsafe {
            ThreadBuilder::new("detach_exited").create_raw(quick_exit_worker, core::ptr::null_mut())
        });
        // SAFETY: `exited` owns a live `Thread`.
        let exited_tid = unsafe { exited.as_raw().tid() };
        let exited_guard = DropGuard::new(exited.resume(), |h| {
            if let Err(timed_out) = h.join_deadline(handle_test_deadline()) {
                timed_out.into_handle().detach();
            }
        });
        assert_true!(
            wait_for_cond_bounded(
                || {
                    // SAFETY: `exited_guard` uniquely owns the non-detached `ThreadHandle` for the
                    // entire `is_thread_dead` call.
                    unsafe { is_thread_dead(exited_guard.as_raw()) }
                },
                HANDLE_TEST_TIMEOUT,
            ),
            "quick_exit_worker did not reach Death"
        );
        expect_true!(on_thread_list(exited_tid));
        DropGuard::dismiss(exited_guard).detach();
        expect_false!(on_thread_list(exited_tid));

        // 3. `ThreadHandle::leak` hands back ownership as a raw `ThreadPtr` without panicking.
        // SAFETY: `quick_exit_worker` ignores its argument and returns cleanly.
        let leaked = unwrap_ok!(unsafe {
            ThreadBuilder::new("handle_leak").create_raw(quick_exit_worker, core::ptr::null_mut())
        });
        // SAFETY: `leaked` owns a live `Thread`.
        let leaked_tid = unsafe { leaked.as_raw().tid() };
        let leaked_raw = leaked.resume().leak();
        // SAFETY: `leaked_raw` is uniquely owned by this test until joined below.
        expect_eq!(unsafe { leaked_raw.tid() }, leaked_tid);
        expect_true!(on_thread_list(leaked_tid));
        // SAFETY: `leaked_raw` is a started, non-detached thread joined exactly once here.
        let retcode = match unsafe { leaked_raw.join(handle_test_deadline()) } {
            Ok(retcode) => retcode,
            Err(status) => {
                if status == Status::TIMED_OUT {
                    // SAFETY: `join` timed out without freeing or detaching `leaked_raw`, so this
                    // test still uniquely owns it in blockable context with no locks held.
                    let _ = unsafe { leaked_raw.detach() };
                }
                assert_eq!(status.into_raw(), ZX_OK, "leaked thread join failed");
                return false;
            }
        };
        expect_eq!(retcode, 19);
        expect_false!(on_thread_list(leaked_tid));
    }

    /// Verifies `NewThreadHandle::resume` under a local `SpinLock` with preemption disabled.
    #[test]
    fn test_new_thread_handle_resume_under_spinlock() {
        extern "C" fn return_code(_arg: *mut c_void) -> i32 {
            73
        }

        // SAFETY: `return_code` ignores its argument and returns cleanly in normal context.
        let unstarted = unwrap_ok!(unsafe {
            ThreadBuilder::new("resume_spinlock").create_raw(return_code, core::ptr::null_mut())
        });
        // SAFETY: `unstarted` owns a live `Thread`.
        let tid = unsafe { unstarted.as_raw().tid() };

        let spinlock = SpinLock::new();
        let (handle, spinlocks_held) = {
            let _preempt = AutoPreemptDisabler::new();
            // SAFETY: `spinlock` is newly created, not held by this CPU, and released with `state`
            // below before blocking or returning.
            let state = unsafe { spinlock.acquire_irq_save() };
            let spinlocks_held = crate::arch_rs::ops::num_spinlocks_held();
            let handle = unstarted.resume();
            // SAFETY: `spinlock` is held by this CPU with saved interrupt state `state`.
            unsafe { spinlock.release_irq_restore(state) };
            (handle, spinlocks_held)
        };
        expect_ne!(spinlocks_held, 0);
        expect_eq!(handle.join(), 73);
        expect_false!(on_thread_list(tid));
    }

    /// Verifies `ThreadBuilder` setters, `create_stateless`, callbacks, and `attach_aspace`.
    #[test]
    fn test_thread_builder_options_and_stateless() {
        static STATELESS_RUNS: AtomicI32 = AtomicI32::new(0);
        static MIGRATE_EXIT_SEEN: AtomicBool = AtomicBool::new(false);
        static CTX_SWITCH_COUNT: AtomicI32 = AtomicI32::new(0);

        fn stateless_entry() -> i32 {
            STATELESS_RUNS.fetch_add(1, Ordering::SeqCst);
            7
        }

        STATELESS_RUNS.store(0, Ordering::SeqCst);
        MIGRATE_EXIT_SEEN.store(false, Ordering::SeqCst);
        CTX_SWITCH_COUNT.store(0, Ordering::SeqCst);

        let online = get_online_mask();
        let one_cpu = cpu_num_to_mask(lowest_cpu_set(online));
        let custom_profile = SchedulerStateBaseProfile::fair(LOW_PRIORITY, true);
        let user_aspace = unwrap_some!(crate::vm::vm_aspace::VmAspace::create(
            crate::vm::vm_aspace::Type::User,
            &const { fbl::NameArray::from_bytes(b"thread_ut") },
        ));
        let user_aspace = DropGuard::new(user_aspace, |aspace| {
            let _ = aspace.destroy();
        });
        let user_aspace_nn = crate::vm::vm_aspace::VmAspace::as_non_null(&user_aspace);

        let builder = ThreadBuilder::new_bytes(b"builder_cfg")
            .priority(DEFAULT_PRIORITY)
            .profile(&custom_profile)
            .cpu_affinity(one_cpu)
            .soft_cpu_affinity(online)
            .migrate_fn(MigrateFn::new(|_t: &Thread, stage: MigrateStage| {
                if stage == MigrateStage::Exiting {
                    MIGRATE_EXIT_SEEN.store(true, Ordering::Release);
                }
            }))
            .context_switch_fn(ContextSwitchFn::new(|| {
                CTX_SWITCH_COUNT.fetch_add(1, Ordering::Relaxed);
            }));
        // SAFETY: `user_aspace` is an initialized, undestroyed `Type::User` `VmAspace` kept alive
        // by the `DropGuard` above until after the thread using it has been joined below.
        let builder = unsafe { builder.attach_aspace(user_aspace_nn) };
        let unstarted = unwrap_ok!(builder.create_stateless(stateless_entry));
        // SAFETY: `unstarted` is live and owns the `Thread`.
        let thread_ref = unsafe { unstarted.as_raw().as_ref() };
        expect_eq!(thread_ref.get_cpu_affinity(), one_cpu);
        expect_eq!(thread_ref.get_soft_cpu_affinity(), online);
        expect_eq!(
            thread_ref.snapshot_base_profile().fair_weight().raw_value(),
            custom_profile.fair_weight().raw_value()
        );
        let attached = thread_ref.get_aspace_ref();
        expect_true!(attached.is_some());
        if let Some(aspace_ref) = attached {
            expect_eq!(fbl::RefPtr::as_ptr(&aspace_ref), fbl::RefPtr::as_ptr(&user_aspace));
        }
        expect_eq!(unstarted.resume().join(), 7);
        expect_eq!(STATELESS_RUNS.load(Ordering::SeqCst), 1);
        expect_true!(MIGRATE_EXIT_SEEN.load(Ordering::Acquire));
        expect_ge!(CTX_SWITCH_COUNT.load(Ordering::Relaxed), 2);
        expect_ok!(DropGuard::dismiss(user_aspace).destroy());
    }

    /// Verifies `ThreadBuilder::run` borrows stack state and returns a typed result.
    #[test]
    fn test_thread_builder_run() {
        let shared = AtomicI32::new(10);
        let online = get_online_mask();
        let out = unwrap_ok!(
            ThreadBuilder::new("builder_run")
                .priority(DEFAULT_PRIORITY)
                .soft_cpu_affinity(online)
                .run(|| {
                    let prev = shared.fetch_add(5, Ordering::SeqCst);
                    (prev, true)
                })
        );
        expect_eq!(out.0, 10);
        expect_true!(out.1);
        expect_eq!(shared.load(Ordering::SeqCst), 15);
    }

    /// Verifies `ThreadBuilder::spawn_detached` for both stateless (ZST) and capturing closures.
    #[test]
    fn test_thread_builder_spawn_detached() {
        static ZST_RAN: AtomicBool = AtomicBool::new(false);
        static ZST_TID: AtomicU64 = AtomicU64::new(0);
        static CAP_VALUE: AtomicI32 = AtomicI32::new(0);
        static CAP_DROPPED: AtomicI32 = AtomicI32::new(0);
        static CAP_TID: AtomicU64 = AtomicU64::new(0);

        ZST_RAN.store(false, Ordering::SeqCst);
        ZST_TID.store(0, Ordering::SeqCst);
        CAP_VALUE.store(0, Ordering::SeqCst);
        CAP_DROPPED.store(0, Ordering::SeqCst);
        CAP_TID.store(0, Ordering::SeqCst);

        struct DropSignal(i32);
        impl Drop for DropSignal {
            fn drop(&mut self) {
                CAP_DROPPED.fetch_add(1, Ordering::SeqCst);
            }
        }

        unwrap_ok!(ThreadBuilder::new("detached_zst").spawn_detached(|| {
            // SAFETY: Running on a live kernel thread.
            let tid = unsafe { ThreadPtr::current().tid() };
            ZST_TID.store(tid, Ordering::Release);
            ZST_RAN.store(true, Ordering::Release);
        }));
        assert_true!(wait_for_cond_bounded(
            || ZST_RAN.load(Ordering::Acquire),
            HANDLE_TEST_TIMEOUT,
        ));
        let zst_tid = ZST_TID.load(Ordering::Acquire);
        expect_ne!(zst_tid, 0u64);
        expect_true!(wait_for_cond_bounded(|| !on_thread_list(zst_tid), HANDLE_TEST_TIMEOUT));

        let payload = DropSignal(77);
        unwrap_ok!(ThreadBuilder::new("detached_cap").spawn_detached(move || {
            let payload = payload;
            // SAFETY: Running on a live kernel thread.
            let tid = unsafe { ThreadPtr::current().tid() };
            CAP_TID.store(tid, Ordering::Release);
            CAP_VALUE.store(payload.0, Ordering::Release);
        }));
        assert_true!(wait_for_cond_bounded(
            || CAP_TID.load(Ordering::Acquire) != 0 && CAP_DROPPED.load(Ordering::Acquire) > 0,
            HANDLE_TEST_TIMEOUT,
        ));
        let cap_tid = CAP_TID.load(Ordering::Acquire);
        expect_ne!(cap_tid, 0u64);
        assert_true!(wait_for_cond_bounded(|| !on_thread_list(cap_tid), HANDLE_TEST_TIMEOUT));
        expect_eq!(CAP_VALUE.load(Ordering::Acquire), 77);
        expect_eq!(CAP_DROPPED.load(Ordering::Acquire), 1);
    }

    /// Verifies `ThreadBuilder::priority` forwarding and last-wins order with `profile`.
    #[test]
    fn test_thread_builder_priority_profile_last_wins() {
        fn entry() -> i32 {
            0
        }

        let low_profile = SchedulerStateBaseProfile::fair(LOW_PRIORITY, true);
        let low_weight = low_profile.fair_weight().raw_value();
        let high_weight =
            SchedulerStateBaseProfile::fair(HIGH_PRIORITY, true).fair_weight().raw_value();
        let default_weight =
            SchedulerStateBaseProfile::fair(DEFAULT_PRIORITY, true).fair_weight().raw_value();
        expect_ne!(low_weight, high_weight);
        expect_ne!(high_weight, default_weight);

        let profile_last = unwrap_ok!(
            ThreadBuilder::new("builder_prof")
                .priority(HIGH_PRIORITY)
                .profile(&low_profile)
                .create_stateless(entry)
        );
        // SAFETY: `profile_last` is live and owns the `Thread`.
        let base_profile = unsafe { profile_last.as_raw().as_ref() }.snapshot_base_profile();
        expect_eq!(base_profile.fair_weight().raw_value(), low_weight);
        drop(profile_last);

        let priority_last = unwrap_ok!(
            ThreadBuilder::new("builder_prio")
                .profile(&low_profile)
                .priority(HIGH_PRIORITY)
                .create_stateless(entry)
        );
        // SAFETY: `priority_last` is live and owns the `Thread`.
        let base_profile = unsafe { priority_last.as_raw().as_ref() }.snapshot_base_profile();
        expect_eq!(base_profile.fair_weight().raw_value(), high_weight);
    }

    /// Verifies inspection and diagnostic accessors on `NewThreadHandle` and `ThreadHandle`.
    #[test]
    fn test_handle_inspection_and_diagnostics() {
        /// # Safety
        ///
        /// `arg` must point to a live `Event` that outlives this thread.
        unsafe extern "C" fn wait_on_gate(arg: *mut c_void) -> i32 {
            // SAFETY: Caller guarantees `arg` points to a live `Event`.
            let gate = unsafe { &*arg.cast::<Event>() };
            if gate.wait_deadline(handle_test_deadline(), Interruptible::No).is_ok() {
                0
            } else {
                -1
            }
        }

        pin_init::stack_pin_init!(let gate = Event::init_unsignaled());
        let gate_ptr = core::ptr::from_ref(&*gate).cast_mut().cast::<c_void>();

        // SAFETY: `gate` outlives the joined thread below.
        let unstarted = unwrap_ok!(unsafe {
            ThreadBuilder::new("inspect_init")
                .priority(LOW_PRIORITY)
                .create_raw(wait_on_gate, gate_ptr)
        });
        let tid = unstarted.tid();
        expect_true!(on_thread_list(tid));
        expect_eq!(unstarted.pid(), ZX_KOID_INVALID);
        expect_true!(unstarted.name().as_bytes() == b"inspect_init");
        unstarted.set_name(b"inspect_unstarted");
        expect_true!(unstarted.name().as_bytes() == b"inspect_unstarted");
        expect_eq!(unstarted.last_cpu(), INVALID_CPU);
        expect_eq!(unstarted.cpu_affinity(), CPU_MASK_ALL);
        expect_eq!(unstarted.soft_cpu_affinity(), CPU_MASK_ALL);
        let expected_weight =
            SchedulerStateBaseProfile::fair(LOW_PRIORITY, true).fair_weight().raw_value();
        expect_eq!(unstarted.snapshot_base_profile().fair_weight().raw_value(), expected_weight);
        expect_true!(unstarted.snapshot_effective_profile().is_fair());
        unstarted.dump(false);

        let guard = DropGuard::new(unstarted.resume(), |h: ThreadHandle| {
            gate.signal();
            let _ = h.join();
        });
        assert_true!(
            wait_for_cond_bounded(|| guard.is_blocked(), HANDLE_TEST_TIMEOUT),
            "inspect worker did not block on gate"
        );

        expect_eq!(guard.tid(), tid);
        expect_eq!(guard.pid(), ZX_KOID_INVALID);
        expect_true!(guard.name().as_bytes() == b"inspect_unstarted");
        guard.set_name(b"inspect_running");
        expect_true!(guard.name().as_bytes() == b"inspect_running");
        let (rt, last_cpu) = guard.runtime_and_last_cpu();
        expect_ge!(rt.0, 0);
        expect_ge!(guard.runtime().0, rt.0);
        expect_ne!(last_cpu, INVALID_CPU);
        expect_eq!(guard.last_cpu(), last_cpu);
        expect_eq!(guard.cpu_affinity(), CPU_MASK_ALL);
        expect_eq!(guard.soft_cpu_affinity(), CPU_MASK_ALL);
        let base_profile = guard.snapshot_base_profile();
        expect_true!(base_profile.is_fair());
        expect_eq!(base_profile.fair_weight().raw_value(), expected_weight);
        expect_true!(guard.snapshot_effective_profile().is_fair());
        guard.dump(false);
        let mut bt = Backtrace::new();
        guard.get_backtrace(&mut bt);
        expect_true!(bt.size() > 0usize);

        gate.signal();
        expect_eq!(DropGuard::dismiss(guard).join(), 0);
        expect_false!(on_thread_list(tid));
    }

    /// Verifies mutators and `attach_aspace` on `NewThreadHandle` and `ThreadHandle`.
    #[test]
    fn test_handle_mutators_and_attach_aspace() {
        static INITIAL_MIGRATE_DROPPED: AtomicBool = AtomicBool::new(false);
        static MIGRATE_EXIT_SEEN: AtomicBool = AtomicBool::new(false);
        static CTX_SWITCH_COUNT: AtomicI32 = AtomicI32::new(0);
        static REPLACED_CTX_SWITCH_COUNT: AtomicI32 = AtomicI32::new(0);

        struct InitialMigrateDropGuard;
        impl Drop for InitialMigrateDropGuard {
            fn drop(&mut self) {
                INITIAL_MIGRATE_DROPPED.store(true, Ordering::Release);
            }
        }

        let has_migrate_fn = |thread: &Thread| {
            single_chain_lock_guard_owned!(
                lock_guard,
                thread,
                IRQ_SAVE_OPTION,
                clt_tag!("test_handle_mutators has_migrate_fn")
            );
            lock_guard.proof().has_migrate_fn()
        };

        /// # Safety
        ///
        /// `arg` must point to a live `Event` that outlives this thread.
        unsafe extern "C" fn wait_and_return_seven(arg: *mut c_void) -> i32 {
            // SAFETY: Caller guarantees `arg` points to a live `Event`.
            let gate = unsafe { &*arg.cast::<Event>() };
            if gate.wait_deadline(handle_test_deadline(), Interruptible::No).is_ok() {
                7
            } else {
                -1
            }
        }

        INITIAL_MIGRATE_DROPPED.store(false, Ordering::SeqCst);
        MIGRATE_EXIT_SEEN.store(false, Ordering::SeqCst);
        CTX_SWITCH_COUNT.store(0, Ordering::SeqCst);
        REPLACED_CTX_SWITCH_COUNT.store(0, Ordering::SeqCst);

        let online = get_online_mask();
        let one_cpu = cpu_num_to_mask(lowest_cpu_set(online));
        let custom_profile = SchedulerStateBaseProfile::fair(LOW_PRIORITY, true);
        let default_profile = SchedulerStateBaseProfile::fair(DEFAULT_PRIORITY, true);
        let user_aspace = unwrap_some!(crate::vm::vm_aspace::VmAspace::create(
            crate::vm::vm_aspace::Type::User,
            &const { fbl::NameArray::from_bytes(b"thread_ut") },
        ));
        let user_aspace = DropGuard::new(user_aspace, |aspace| {
            let _ = aspace.destroy();
        });
        let user_aspace_nn = crate::vm::vm_aspace::VmAspace::as_non_null(&user_aspace);

        pin_init::stack_pin_init!(let gate = Event::init_unsignaled());
        let gate_ptr = core::ptr::from_ref(&*gate).cast_mut().cast::<c_void>();

        // SAFETY: `gate` outlives the joined thread below.
        let mut unstarted = unwrap_ok!(unsafe {
            ThreadBuilder::new("handle_mut")
                .profile(&custom_profile)
                .cpu_affinity(one_cpu)
                .soft_cpu_affinity(online)
                .create_raw(wait_and_return_seven, gate_ptr)
        });
        expect_eq!(unstarted.set_cpu_affinity(online), one_cpu);
        expect_eq!(unstarted.set_soft_cpu_affinity(one_cpu), online);
        unstarted.set_base_profile(&default_profile);
        expect_eq!(
            unstarted.snapshot_base_profile().fair_weight().raw_value(),
            default_profile.fair_weight().raw_value()
        );
        let drop_guard = InitialMigrateDropGuard;
        unstarted.set_migrate_fn(Some(MigrateFn::new(move |_t: &Thread, _stage: MigrateStage| {
            let _ = &drop_guard;
        })));
        expect_false!(INITIAL_MIGRATE_DROPPED.load(Ordering::Acquire));
        // SAFETY: `unstarted` owns a live `Thread` that remains alive for this call.
        expect_true!(has_migrate_fn(unsafe { unstarted.as_raw().as_ref() }));
        unstarted.set_context_switch_fn(Some(ContextSwitchFn::new(|| {
            CTX_SWITCH_COUNT.fetch_add(1, Ordering::Relaxed);
        })));
        // SAFETY: `user_aspace` is kept alive by its `DropGuard` until after join below.
        unsafe { unstarted.attach_aspace(user_aspace_nn) };
        // SAFETY: `unstarted` owns a live `Thread`.
        let attached = unsafe { unstarted.as_raw().as_ref() }.get_aspace_ref();
        expect_true!(attached.is_some());
        if let Some(aspace_ref) = attached {
            expect_eq!(fbl::RefPtr::as_ptr(&aspace_ref), fbl::RefPtr::as_ptr(&user_aspace));
        }

        let mut guard = DropGuard::new(unstarted.resume(), |h: ThreadHandle| {
            gate.signal();
            let _ = h.join();
        });
        assert_true!(
            wait_for_cond_bounded(|| guard.is_blocked(), HANDLE_TEST_TIMEOUT),
            "handle_mut worker did not block on gate"
        );

        expect_eq!(guard.set_cpu_affinity(one_cpu), online);
        expect_eq!(guard.cpu_affinity(), one_cpu);
        expect_eq!(guard.set_soft_cpu_affinity(online), one_cpu);
        expect_eq!(guard.soft_cpu_affinity(), online);
        guard.set_context_switch_fn(Some(ContextSwitchFn::new(|| {
            REPLACED_CTX_SWITCH_COUNT.fetch_add(1, Ordering::Relaxed);
        })));
        expect_false!(INITIAL_MIGRATE_DROPPED.load(Ordering::Acquire));
        guard.set_migrate_fn(None);
        expect_true!(INITIAL_MIGRATE_DROPPED.load(Ordering::Acquire));
        // SAFETY: `guard` owns a live, non-detached `Thread` that remains alive for this call.
        expect_false!(has_migrate_fn(unsafe { guard.as_raw().as_ref() }));
        guard.set_migrate_fn(Some(MigrateFn::new(|_t: &Thread, stage: MigrateStage| {
            if stage == MigrateStage::Exiting {
                MIGRATE_EXIT_SEEN.store(true, Ordering::Release);
            }
        })));
        let saved_profile = guard.snapshot_base_profile();
        guard.set_base_profile(&custom_profile);
        expect_eq!(
            guard.snapshot_base_profile().fair_weight().raw_value(),
            custom_profile.fair_weight().raw_value()
        );
        guard.set_base_profile(&saved_profile);
        expect_eq!(
            guard.snapshot_base_profile().fair_weight().raw_value(),
            saved_profile.fair_weight().raw_value()
        );

        gate.signal();
        expect_eq!(DropGuard::dismiss(guard).join(), 7);
        expect_true!(MIGRATE_EXIT_SEEN.load(Ordering::Acquire));
        expect_ge!(CTX_SWITCH_COUNT.load(Ordering::Relaxed), 2);
        expect_ge!(REPLACED_CTX_SWITCH_COUNT.load(Ordering::Relaxed), 2);
        expect_ok!(DropGuard::dismiss(user_aspace).destroy());
    }

    /// Verifies `ThreadHandle::suspend`, `ThreadHandle::resume`, and `ThreadHandle::kill`.
    #[test]
    fn test_thread_handle_suspend_resume_and_kill() {
        #[pin_data]
        struct SignalTestState {
            #[pin]
            gate1: Event,
            #[pin]
            resume_gate: Event,
            #[pin]
            gate2: Event,
            got_suspend: AtomicBool,
            got_kill: AtomicBool,
        }

        /// # Safety
        ///
        /// `arg` must point to a live `SignalTestState` that outlives this thread.
        unsafe extern "C" fn signal_worker(arg: *mut c_void) -> i32 {
            // SAFETY: Caller guarantees `arg` points to a live `SignalTestState`.
            let state = unsafe { &*arg.cast::<SignalTestState>() };
            if state.gate1.wait_deadline(handle_test_deadline(), Interruptible::Yes)
                != Err(ZX_ERR_INTERNAL_INTR_RETRY)
            {
                return -1;
            }
            state.got_suspend.store(true, Ordering::Release);
            if state.resume_gate.wait_deadline(handle_test_deadline(), Interruptible::No).is_err() {
                return -2;
            }
            if state.gate2.wait_deadline(handle_test_deadline(), Interruptible::Yes)
                != Err(ZX_ERR_INTERNAL_INTR_KILLED)
            {
                return -3;
            }
            state.got_kill.store(true, Ordering::Release);
            0
        }

        pin_init::stack_pin_init!(let state = pin_init::pin_init!(SignalTestState {
            gate1 <- Event::init_unsignaled(),
            resume_gate <- Event::init_unsignaled(),
            gate2 <- Event::init_unsignaled(),
            got_suspend: AtomicBool::new(false),
            got_kill: AtomicBool::new(false),
        }));
        let state_ptr = core::ptr::from_ref(&*state).cast_mut().cast::<c_void>();

        // SAFETY: `state` outlives the joined thread below.
        let unstarted = unwrap_ok!(unsafe {
            ThreadBuilder::new("handle_signals").create_raw(signal_worker, state_ptr)
        });
        let tid = unstarted.tid();
        let guard = DropGuard::new(unstarted.resume(), |h| {
            h.kill();
            state.resume_gate.signal();
            state.gate1.signal();
            state.gate2.signal();
            let _ = h.join();
        });

        assert_true!(
            wait_for_cond_bounded(|| guard.is_blocked(), HANDLE_TEST_TIMEOUT),
            "signal_worker did not block in gate1"
        );
        expect_ok!(guard.suspend());
        assert_true!(
            wait_for_cond_bounded(
                || state.got_suspend.load(Ordering::Acquire),
                HANDLE_TEST_TIMEOUT,
            ),
            "signal_worker did not observe suspend signal"
        );

        // `resume()` must clear `THREAD_SIGNAL_SUSPEND` so `gate2` blocks cleanly.
        guard.resume();
        state.resume_gate.signal();
        assert_true!(
            wait_for_cond_bounded(|| guard.is_blocked(), HANDLE_TEST_TIMEOUT),
            "signal_worker did not block in gate2 after resume"
        );
        guard.kill();
        assert_true!(
            wait_for_cond_bounded(|| state.got_kill.load(Ordering::Acquire), HANDLE_TEST_TIMEOUT),
            "signal_worker did not observe kill signal"
        );
        assert_true!(
            wait_for_cond_bounded(
                || {
                    // SAFETY: `guard` uniquely owns the non-detached `ThreadHandle`.
                    unsafe { is_thread_dead(guard.as_raw()) }
                },
                HANDLE_TEST_TIMEOUT,
            ),
            "signal_worker did not reach Death"
        );
        expect_err!(guard.suspend(), Status::BAD_STATE);

        let retcode = DropGuard::dismiss(guard).join();
        expect_eq!(retcode, 0);
        expect_false!(on_thread_list(tid));
    }
}
