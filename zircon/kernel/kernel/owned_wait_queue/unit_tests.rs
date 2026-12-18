// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

/// Unit tests for the Rust `OwnedWaitQueue` implementation.
#[unittest::suite(name = "owned_wait_queue_rust")]
mod tests {
    use super::super::wake::{WakeOption, WakeThreadsResult};
    use super::super::{
        DefaultWakeHooks, IWakeRequeueHook, OWNED_MAGIC, OwnedWaitQueue, ThreadUnblockList,
    };
    use crate::kconcurrent::{
        Action, ChainLockProof, ChainLockResult, ChainLockTransaction, ChainLocked, DONE,
        IRQ_SAVE_OPTION, OwnerGuard, PREEMPT_DISABLE_AND_IRQ_SAVE_OPTION, TransactionResult,
        clt_tag, single_chain_lock_guard_owned,
    };
    use crate::kernel::deadline::{Deadline, TimerSlack};
    use crate::kernel::scheduler;
    use crate::kernel::thread::{
        self, AnnotatedAutoEagerReschedDisabler, PreemptDisabledToken, Thread, ThreadPtr,
    };
    use crate::kernel::wait_queue::{ForceInheritance, Interruptible, ResourceOwnership};
    use crate::platform_rs::timer::{DurationMono, InstantMono, current_mono_time};
    use core::ffi::c_void;
    use core::sync::atomic::{AtomicBool, Ordering};
    use pin_init::stack_pin_init;
    use unittest::{
        assert_eq, assert_err, assert_ok, assert_true, expect_eq, expect_true, unwrap_ok,
    };
    use zx_status::Status;

    #[derive(Default)]
    struct CountHook {
        deny: bool,
        allow_count: u32,
        wake_count: u32,
        last_thread: Option<ThreadPtr>,
    }

    impl IWakeRequeueHook for CountHook {
        /// # Safety
        ///
        /// See [`IWakeRequeueHook::allow`].
        unsafe fn allow(&mut self, _thread: &Thread) -> bool {
            self.allow_count += 1;
            !self.deny
        }

        fn on_wake_or_requeue(&mut self, thread: &mut ChainLockProof<'_, Thread>) {
            self.wake_count += 1;
            self.last_thread = Some(ThreadPtr::from(thread.owner()));
        }
    }

    const EMPTY_RESULT: WakeThreadsResult =
        WakeThreadsResult { woken: 0, still_waiting: 0, owner: None };

    /// A hook which rejects the first thread it is asked about (and only that thread), counting
    /// how often it is asked about any other thread.
    #[derive(Default)]
    struct RejectFirstHook {
        rejected: Option<ThreadPtr>,
        rejected_allow_count: u32,
        other_allow_count: u32,
        wake_count: u32,
    }

    impl IWakeRequeueHook for RejectFirstHook {
        /// # Safety
        ///
        /// See [`IWakeRequeueHook::allow`].
        unsafe fn allow(&mut self, thread: &Thread) -> bool {
            let thread = Some(ThreadPtr::from(thread));
            if self.rejected.is_none() {
                self.rejected = thread;
            }
            if self.rejected == thread {
                self.rejected_allow_count += 1;
                false
            } else {
                self.other_allow_count += 1;
                true
            }
        }

        fn on_wake_or_requeue(&mut self, _thread: &mut ChainLockProof<'_, Thread>) {
            self.wake_count += 1;
        }
    }

    /// Returns whether `thread` owns any `OwnedWaitQueue`, as observed while holding its lock.
    fn owns_any_queue(thread: &Thread) -> bool {
        single_chain_lock_guard_owned!(
            scope,
            thread,
            IRQ_SAVE_OPTION,
            clt_tag!("owq_rust_test_owns_any_queue")
        );
        !scope.proof().owned_wait_queues().is_empty()
    }

    /// Observations made by [`wake_one_split`] within its transaction.
    struct SplitWakeObservations {
        /// The result of `dequeue_one_and_release_locked`.
        res: WakeThreadsResult,
        /// The waiter which was dequeued (and then unblocked), if any.
        waiter: Option<ThreadPtr>,
        /// Whether the queue's lock was released by `dequeue_one_and_release_locked`.
        queue_released: bool,
        /// Whether the dequeued waiter's lock (if any) was still held after
        /// `dequeue_one_and_release_locked` returned, until `scheduler::unblock`.
        waiter_held_until_unblock: bool,
    }

    /// Wakes at most one thread from `owq` with the split flow used by `MessageWaiter::signal`:
    /// `lock_for_wake_one_or_backoff`, then `dequeue_one_and_release_locked` (which releases the
    /// queue's lock), and only then `scheduler::unblock` on the dequeued waiter.
    fn wake_one_split<H: IWakeRequeueHook>(
        owq: &OwnedWaitQueue,
        hooks: &mut H,
        option: WakeOption,
    ) -> SplitWakeObservations {
        let mut obs = SplitWakeObservations {
            res: WakeThreadsResult { woken: u32::MAX, still_waiting: u32::MAX, owner: None },
            waiter: None,
            queue_released: false,
            waiter_held_until_unblock: false,
        };
        ChainLockTransaction::until_done(
            PREEMPT_DISABLE_AND_IRQ_SAVE_OPTION,
            clt_tag!("owq_rust_test_wake_one_split"),
            |token| -> TransactionResult<()> {
                // SAFETY: Preemption is disabled by `PREEMPT_DISABLE_AND_IRQ_SAVE_OPTION`.
                let preempt_token = unsafe { PreemptDisabledToken::new() };
                // SAFETY: The transaction holds no locks, and no proof or guard for any node in
                // `owq`'s downstream PI chain or any waiter in `owq` is live. On success,
                // `(guard, waiter)` are consumed below.
                let Some((guard, waiter)) =
                    (unsafe { owq.lock_for_wake_one_or_backoff(hooks, token) })
                else {
                    return Action::Backoff.into();
                };
                ChainLockTransaction::finalize(token);
                // SAFETY: `(guard, waiter)` was produced by `lock_for_wake_one_or_backoff` in this
                // transaction, which is finalized, no `&mut Thread`, proof, or guard for `owq`,
                // its downstream PI chain, or `waiter` is live, and `waiter` (if any) is unblocked
                // below.
                obs.res = unsafe {
                    OwnedWaitQueue::dequeue_one_and_release_locked(
                        guard,
                        waiter,
                        hooks,
                        option,
                        ForceInheritance::No,
                        token,
                        &preempt_token,
                    )
                };
                obs.queue_released = !owq.lock().is_held(token);
                obs.waiter = waiter;
                if let Some(t_ptr) = waiter {
                    // SAFETY: `t_ptr`'s lock is still held by the active transaction, so it is
                    // live, and no other proof or guard for it is live. The temporary `&Thread`
                    // ends before `scheduler::unblock` below.
                    obs.waiter_held_until_unblock = unsafe { t_ptr.as_ref() }.lock().is_held(token);
                    // SAFETY: `t_ptr` is non-idle (it was blocked in `owq`) and was dequeued from
                    // `owq` above with its lock held as the sole lock in the active, finalized
                    // transaction `token` and no conflicting reference, guard, or proof live;
                    // interrupts and local preemption are disabled by
                    // `PREEMPT_DISABLE_AND_IRQ_SAVE_OPTION`; and `t_ptr` is not dereferenced after
                    // this call (and the test threads remain alive until joined).
                    unsafe { scheduler::unblock(t_ptr, token) };
                }
                DONE.into()
            },
        );
        obs
    }

    /// Returns the owner of `owq` as observed while holding its lock.
    fn observe_owner(owq: &OwnedWaitQueue) -> Option<ThreadPtr> {
        single_chain_lock_guard_owned!(
            scope,
            owq,
            IRQ_SAVE_OPTION,
            clt_tag!("owq_rust_test_observe_owner")
        );
        scope.proof().queue_owner()
    }

    /// Blocks the current thread in `owq` using `lock_for_baao_operation_or_backoff` and
    /// `block_and_assign_owner_locked`, proposing `new_owner` as the queue's owner.
    fn block_current_thread(
        owq: &OwnedWaitQueue,
        new_owner: Option<&Thread>,
        deadline: Deadline,
    ) -> Result<(), Status> {
        // SAFETY: Called from a running kernel thread.
        let current = unsafe { ThreadPtr::current().as_ref() };
        let _eager_resched_disabler = AnnotatedAutoEagerReschedDisabler::new();
        // SAFETY: Preemption is disabled by `_eager_resched_disabler`.
        let preempt_token = unsafe { PreemptDisabledToken::new() };
        ChainLockTransaction::until_done(
            IRQ_SAVE_OPTION,
            clt_tag!("owq_rust_test_block"),
            |token| -> TransactionResult<Result<(), Status>> {
                // SAFETY: The transaction holds no locks, `current` is the current thread, and
                // `new_owner` (if any) is kept alive by the test.
                let Some((details, owq_guard, mut current_guard)) =
                    (unsafe { owq.lock_for_baao_operation_or_backoff(current, new_owner, token) })
                else {
                    return Action::Backoff.into();
                };
                ChainLockTransaction::finalize(token);
                let mut current_proof = current_guard.proof();
                // SAFETY: The transaction is finalized, preemption is disabled by
                // `_eager_resched_disabler`, `details` holds the BAAO locks for `owq` and
                // `current`, and `owq` outlives this call.
                let result = unsafe {
                    OwnedWaitQueue::block_and_assign_owner_locked(
                        owq_guard,
                        &mut current_proof,
                        &deadline,
                        &details,
                        ResourceOwnership::Normal,
                        Interruptible::No,
                        ForceInheritance::No,
                        token,
                        &preempt_token,
                    )
                };
                // `block_and_assign_owner_locked` returns holding only `current`'s lock.
                current_guard.release();
                TransactionResult::Value(result)
            },
        )
    }

    /// Blocks the current thread in `owq` using `block_and_assign_owner`, proposing `new_owner` as
    /// the queue's owner.
    fn block_current_thread_unlocked(
        owq: &OwnedWaitQueue,
        new_owner: Option<&Thread>,
        deadline: Deadline,
    ) -> Result<(), Status> {
        let _eager_resched_disabler = AnnotatedAutoEagerReschedDisabler::new();
        // SAFETY: Preemption is disabled by `_eager_resched_disabler`.
        let preempt_token = unsafe { PreemptDisabledToken::new() };
        // SAFETY: No transaction is active, the current thread may block, and `owq` (and
        // `new_owner`, if any) are kept alive by the test until this call returns.
        unsafe {
            owq.block_and_assign_owner(
                &deadline,
                new_owner,
                ResourceOwnership::Normal,
                Interruptible::No,
                &preempt_token,
            )
        }
    }

    /// The API a waiter thread uses to block in its queue.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum BlockMode {
        /// `lock_for_baao_operation_or_backoff` and `block_and_assign_owner_locked`.
        Locked,
        /// `block_and_assign_owner`.
        Unlocked,
    }

    struct WaiterContext<'a> {
        owq: &'a OwnedWaitQueue,
        new_owner: Option<ThreadPtr>,
        mode: BlockMode,
        started: AtomicBool,
    }

    impl<'a> WaiterContext<'a> {
        fn new(owq: &'a OwnedWaitQueue, new_owner: Option<ThreadPtr>) -> Self {
            Self::with_mode(owq, new_owner, BlockMode::Locked)
        }

        fn with_mode(
            owq: &'a OwnedWaitQueue,
            new_owner: Option<ThreadPtr>,
            mode: BlockMode,
        ) -> Self {
            Self { owq, new_owner, mode, started: AtomicBool::new(false) }
        }
    }

    extern "C" fn waiter_entry(arg: *mut c_void) -> i32 {
        // SAFETY: `arg` points to a `WaiterContext` which outlives this thread, since the test
        // joins the thread before the context is destroyed.
        let ctx = unsafe { &*arg.cast::<WaiterContext<'_>>() };
        ctx.started.store(true, Ordering::SeqCst);
        // SAFETY: `new_owner` (if `Some`) is kept alive by the test while the waiter runs.
        let new_owner = unsafe { ctx.new_owner.map(|t| t.as_ref()) };
        let result = match ctx.mode {
            BlockMode::Locked => block_current_thread(ctx.owq, new_owner, Deadline::infinite()),
            BlockMode::Unlocked => {
                block_current_thread_unlocked(ctx.owq, new_owner, Deadline::infinite())
            }
        };
        match result {
            Ok(()) => 0,
            Err(status) => status.into_raw(),
        }
    }

    /// The longest time to wait for a waiter thread to start and block.
    const WAITER_BLOCK_TIMEOUT: DurationMono = DurationMono::from_seconds(10);

    /// A waiter thread, which blocks (or is about to block) in a queue.
    ///
    /// Unless it is explicitly joined, dropping a `Waiter` (for example, when an assertion returns
    /// early from a test) wakes every thread blocked in `cleanup_queues` and joins the waiter, so
    /// that it never outlives its `WaiterContext`, and the test thread does not keep a profile it
    /// inherited from the waiter.
    struct Waiter<'a> {
        thread: ThreadPtr,
        cleanup_queues: &'a [&'a OwnedWaitQueue],
        joined: bool,
    }

    impl Waiter<'_> {
        /// Returns the waiter's thread.
        fn thread(&self) -> ThreadPtr {
            self.thread
        }

        /// Joins the waiter, which must already have been woken, returning its exit code.
        fn join(mut self) -> Result<i32, Status> {
            self.joined = true;
            // SAFETY: `self.thread` has not been joined yet (`self.joined` was `false`).
            unsafe { self.thread.join(InstantMono::INFINITE) }
        }
    }

    impl Drop for Waiter<'_> {
        fn drop(&mut self) {
            if self.joined {
                return;
            }
            // The waiter may not have blocked yet, so retry until it has been woken and exits.
            loop {
                for owq in self.cleanup_queues {
                    let _ = owq.wake_threads(u32::MAX, &mut DefaultWakeHooks);
                }
                let deadline = current_mono_time() + DurationMono::from_millis(10);
                // SAFETY: `self.thread` has not been joined yet, and a join which times out may be
                // retried.
                if unsafe { self.thread.join(deadline) } != Err(Status::TIMED_OUT) {
                    break;
                }
            }
        }
    }

    /// Spawns a thread which blocks in `ctx.owq`, and waits (for up to `WAITER_BLOCK_TIMEOUT`)
    /// until it has blocked. If it does not block in time, the waiter is cleaned up (see
    /// [`Waiter`]) and `Status::TIMED_OUT` is returned.
    ///
    /// # Safety
    ///
    /// The returned `Waiter` must be dropped or joined before `ctx` is destroyed, `cleanup_queues`
    /// must contain every queue which the waiter may block in, and `ctx.new_owner` (if `Some`)
    /// must remain a live, unjoined `Thread` until the returned `Waiter` has been joined.
    unsafe fn spawn_waiter<'a>(
        ctx: &WaiterContext<'_>,
        cleanup_queues: &'a [&'a OwnedWaitQueue],
    ) -> Result<Waiter<'a>, Status> {
        let arg = core::ptr::from_ref(ctx).cast_mut().cast::<c_void>();
        // SAFETY: The thread is joined (through the returned `Waiter`, which is also dropped on
        // failure below) before `ctx` is destroyed.
        let thread = unsafe { thread::spawn(c"owq_rust_waiter".as_ptr(), waiter_entry, arg)? };
        let waiter = Waiter { thread, cleanup_queues, joined: false };
        let deadline = current_mono_time() + WAITER_BLOCK_TIMEOUT;
        // Nothing else blocks the waiter between setting `started` and blocking in `ctx.owq`.
        // SAFETY: `thread` has not been joined yet.
        while !ctx.started.load(Ordering::SeqCst) || !unsafe { thread.is_blocked() } {
            if current_mono_time() >= deadline {
                return Err(Status::TIMED_OUT);
            }
            thread::r#yield();
        }
        Ok(waiter)
    }

    /// Verifies OwnedWaitQueue initialization and empty wake/requeue operations.
    #[test]
    fn init_and_empty_operations() {
        stack_pin_init!(let owq1 = OwnedWaitQueue::init());
        stack_pin_init!(let owq2 = OwnedWaitQueue::init());

        // SAFETY: `owq1` and `owq2` are newly initialized local queues with no concurrent access.
        unsafe {
            owq1.assert_not_owned();
            owq2.assert_not_owned();
        }
        assert_true!(observe_owner(&owq1).is_none());

        owq1.reset_owner_if_no_waiters();

        let mut hook = CountHook::default();
        let res = owq1.wake_threads(1, &mut hook);
        assert_true!(res == EMPTY_RESULT);
        assert_eq!(hook.allow_count, 0);
        assert_eq!(hook.wake_count, 0);

        let res = owq1.wake_thread_and_assign_owner(&mut DefaultWakeHooks);
        assert_true!(res == EMPTY_RESULT);

        let mut requeue_hook = CountHook::default();
        let res = owq1.wake_and_requeue(
            &owq2,
            None,
            1,
            1,
            &mut hook,
            &mut requeue_hook,
            WakeOption::None,
        );
        assert_true!(res == EMPTY_RESULT);
        assert_eq!(hook.wake_count, 0);
        assert_eq!(requeue_hook.allow_count, 0);
        assert_eq!(requeue_hook.wake_count, 0);
    }

    /// Verifies both BAAO locking paths with an expired deadline, which returns `TIMED_OUT`.
    #[test]
    fn baao_with_expired_deadline() {
        stack_pin_init!(let owq = OwnedWaitQueue::init());
        let owq_ref: &OwnedWaitQueue = &owq;

        assert_err!(
            block_current_thread(owq_ref, None, Deadline::infinite_past()),
            Status::TIMED_OUT
        );

        // SAFETY: Called from a running kernel thread.
        let current = unsafe { ThreadPtr::current().as_ref() };
        let deadline = Deadline::infinite_past();
        let _eager_resched_disabler = AnnotatedAutoEagerReschedDisabler::new();
        // SAFETY: Preemption is disabled by `_eager_resched_disabler`.
        let preempt_token = unsafe { PreemptDisabledToken::new() };
        let result = ChainLockTransaction::until_done(
            IRQ_SAVE_OPTION,
            clt_tag!("owq_rust_test_try_lock"),
            |token| -> TransactionResult<Result<(), Status>> {
                let mut owq_guard = OwnerGuard::new(owq_ref, token);
                // SAFETY: `current`'s lock is not held and `current` is the current thread.
                let Some((details, mut current_guard)) = (unsafe {
                    owq_guard.proof().try_lock_for_baao_operation_locked(current, None, token)
                }) else {
                    owq_guard.release();
                    return Action::Backoff.into();
                };
                ChainLockTransaction::finalize(token);
                let mut current_proof = current_guard.proof();
                // SAFETY: The transaction is finalized, preemption is disabled by
                // `_eager_resched_disabler`, `details` holds the BAAO locks for `owq` and
                // `current`, and `owq` outlives this call.
                let result = unsafe {
                    OwnedWaitQueue::block_and_assign_owner_locked(
                        owq_guard,
                        &mut current_proof,
                        &deadline,
                        &details,
                        ResourceOwnership::Normal,
                        Interruptible::No,
                        ForceInheritance::No,
                        token,
                        &preempt_token,
                    )
                };
                // `block_and_assign_owner_locked` returns holding only `current`'s lock.
                current_guard.release();
                TransactionResult::Value(result)
            },
        );
        assert_err!(result, Status::TIMED_OUT);

        assert_true!(observe_owner(owq_ref).is_none());
        let mut hook = CountHook::default();
        let res = owq_ref.wake_threads(1, &mut hook);
        assert_true!(res == EMPTY_RESULT);
    }

    /// Verifies BAAO blocking with an owner, then denied, assign-owner, and plain wakes.
    #[test]
    fn baao_block_and_wake() {
        stack_pin_init!(let owq = OwnedWaitQueue::init());
        let owq_ref: &OwnedWaitQueue = &owq;
        let queues = [owq_ref];
        // SAFETY: Called from a running kernel thread.
        let current = unsafe { ThreadPtr::current() };

        // Block a waiter which declares the test thread to be the owner of the queue.
        let ctx_a = WaiterContext::new(&owq, Some(current));
        // SAFETY: `waiter_a` is dropped (or joined) before `ctx_a`, and only blocks in `owq`.
        let waiter_a = unwrap_ok!(unsafe { spawn_waiter(&ctx_a, &queues) });
        assert_true!(observe_owner(&owq) == Some(current));

        // A hook which denies every thread leaves the waiter blocked, but still removes the owner.
        let mut deny_hook = CountHook { deny: true, ..Default::default() };
        let res = owq.wake_threads(1, &mut deny_hook);
        assert_true!(res == WakeThreadsResult { woken: 0, still_waiting: 1, owner: None });
        assert_true!(deny_hook.allow_count >= 1);
        assert_eq!(deny_hook.wake_count, 0);
        assert_true!(observe_owner(&owq).is_none());

        // Block a second waiter without an owner.
        let ctx_b = WaiterContext::new(&owq, None);
        // SAFETY: `waiter_b` is dropped (or joined) before `ctx_b`, and only blocks in `owq`.
        let waiter_b = unwrap_ok!(unsafe { spawn_waiter(&ctx_b, &queues) });

        // Wake one thread and make it the owner, since another thread is still waiting.
        let mut assign_hook = CountHook::default();
        let res = owq.wake_thread_and_assign_owner(&mut assign_hook);
        assert_eq!(res.woken, 1);
        assert_eq!(res.still_waiting, 1);
        assert_true!(assign_hook.allow_count >= 1);
        assert_eq!(assign_hook.wake_count, 1);
        assert_true!(res.owner.is_some());
        assert_true!(res.owner == assign_hook.last_thread);
        assert_true!(res.owner == Some(waiter_a.thread()) || res.owner == Some(waiter_b.thread()));

        // Wake the remaining thread, which removes any remaining owner.
        let mut wake_hook = CountHook::default();
        let res = owq.wake_threads(1, &mut wake_hook);
        assert_true!(res == WakeThreadsResult { woken: 1, still_waiting: 0, owner: None });
        assert_eq!(wake_hook.wake_count, 1);
        assert_true!(wake_hook.last_thread.is_some());
        assert_true!(wake_hook.last_thread != assign_hook.last_thread);

        assert_eq!(unwrap_ok!(waiter_a.join()), 0);
        assert_eq!(unwrap_ok!(waiter_b.join()), 0);
        assert_true!(observe_owner(&owq).is_none());
    }

    /// Verifies requeueing a BAAO-blocked thread to an owned queue, then waking it from there.
    #[test]
    fn baao_block_requeue_and_wake() {
        stack_pin_init!(let owq1 = OwnedWaitQueue::init());
        stack_pin_init!(let owq2 = OwnedWaitQueue::init());
        let queues = [&*owq1, &*owq2];
        // SAFETY: Called from a running kernel thread.
        let current = unsafe { ThreadPtr::current() };

        let ctx = WaiterContext::new(&owq1, None);
        // SAFETY: `waiter` is dropped (or joined) before `ctx`, and only blocks in `owq1` or
        // `owq2`.
        let waiter = unwrap_ok!(unsafe { spawn_waiter(&ctx, &queues) });

        let mut wake_hook = CountHook::default();
        let mut requeue_hook = CountHook::default();
        // SAFETY: `current` is the currently executing thread.
        let current_ref = unsafe { current.as_ref() };
        let res = owq1.wake_and_requeue(
            &owq2,
            Some(current_ref),
            0,
            1,
            &mut wake_hook,
            &mut requeue_hook,
            WakeOption::None,
        );
        assert_true!(res == EMPTY_RESULT);
        assert_eq!(wake_hook.wake_count, 0);
        assert_true!(requeue_hook.allow_count >= 1);
        assert_eq!(requeue_hook.wake_count, 1);
        assert_true!(requeue_hook.last_thread == Some(waiter.thread()));
        assert_true!(observe_owner(&owq2) == Some(current));

        let mut hook = CountHook::default();
        let res = owq2.wake_threads(1, &mut hook);
        assert_true!(res == WakeThreadsResult { woken: 1, still_waiting: 0, owner: None });
        assert_eq!(hook.wake_count, 1);
        assert_true!(hook.last_thread == Some(waiter.thread()));

        assert_eq!(unwrap_ok!(waiter.join()), 0);
        assert_true!(observe_owner(&owq1).is_none());
        assert_true!(observe_owner(&owq2).is_none());
    }

    /// Verifies the non-locked `block_and_assign_owner`, with expired and infinite deadlines.
    #[test]
    fn unlocked_baao_block_and_wake() {
        stack_pin_init!(let owq = OwnedWaitQueue::init());
        let owq_ref: &OwnedWaitQueue = &owq;
        let queues = [owq_ref];
        // SAFETY: Called from a running kernel thread.
        let current = unsafe { ThreadPtr::current() };

        assert_err!(
            block_current_thread_unlocked(owq_ref, None, Deadline::infinite_past()),
            Status::TIMED_OUT
        );
        assert_true!(observe_owner(owq_ref).is_none());

        // Block a waiter which declares the test thread to be the owner of the queue.
        let ctx = WaiterContext::with_mode(owq_ref, Some(current), BlockMode::Unlocked);
        // SAFETY: `waiter` is dropped (or joined) before `ctx`, and only blocks in `owq`.
        let waiter = unwrap_ok!(unsafe { spawn_waiter(&ctx, &queues) });
        assert_true!(observe_owner(owq_ref) == Some(current));

        let mut hook = CountHook::default();
        let res = owq_ref.wake_threads(1, &mut hook);
        assert_true!(res == WakeThreadsResult { woken: 1, still_waiting: 0, owner: None });
        assert_eq!(hook.wake_count, 1);
        assert_true!(hook.last_thread == Some(waiter.thread()));

        assert_eq!(unwrap_ok!(waiter.join()), 0);
        assert_true!(observe_owner(owq_ref).is_none());
    }

    /// Verifies `wake_and_requeue` waking and requeueing into a queue keeping its existing owner.
    #[test]
    fn wake_and_requeue_with_requeue_target_owner() {
        stack_pin_init!(let owq1 = OwnedWaitQueue::init());
        stack_pin_init!(let owq2 = OwnedWaitQueue::init());
        let owq1_ref: &OwnedWaitQueue = &owq1;
        let owq2_ref: &OwnedWaitQueue = &owq2;
        let queues = [owq1_ref, owq2_ref];
        // SAFETY: Called from a running kernel thread.
        let current = unsafe { ThreadPtr::current() };
        // SAFETY: `current` is the currently executing thread.
        let current_ref = unsafe { current.as_ref() };

        // Block two waiters in `owq1` without an owner, and one in `owq2` which declares the test
        // thread to be the owner of `owq2`.
        let ctx_a = WaiterContext::new(owq1_ref, None);
        // SAFETY: `waiter_a` is dropped (or joined) before `ctx_a`, and only blocks in `owq1` or
        // `owq2`.
        let waiter_a = unwrap_ok!(unsafe { spawn_waiter(&ctx_a, &queues) });
        let ctx_b = WaiterContext::new(owq1_ref, None);
        // SAFETY: As above.
        let waiter_b = unwrap_ok!(unsafe { spawn_waiter(&ctx_b, &queues) });
        let ctx_c = WaiterContext::new(owq2_ref, Some(current));
        // SAFETY: As above.
        let waiter_c = unwrap_ok!(unsafe { spawn_waiter(&ctx_c, &queues) });
        assert_true!(observe_owner(owq1_ref).is_none());
        assert_true!(observe_owner(owq2_ref) == Some(current));

        // Wake one waiter from `owq1`, and requeue the other one to `owq2`, proposing the existing
        // owner of `owq2` as its owner.
        let mut wake_hook = CountHook::default();
        let mut requeue_hook = CountHook::default();
        let res = owq1_ref.wake_and_requeue(
            owq2_ref,
            Some(current_ref),
            1,
            1,
            &mut wake_hook,
            &mut requeue_hook,
            WakeOption::AssignOwner,
        );
        // No waiters remain in `owq1`, so the woken thread does not become its owner.
        assert_true!(res == WakeThreadsResult { woken: 1, still_waiting: 0, owner: None });
        assert_eq!(wake_hook.wake_count, 1);
        assert_eq!(requeue_hook.wake_count, 1);
        let (a, b) = (Some(waiter_a.thread()), Some(waiter_b.thread()));
        assert_true!(
            (wake_hook.last_thread == a && requeue_hook.last_thread == b)
                || (wake_hook.last_thread == b && requeue_hook.last_thread == a)
        );
        assert_true!(observe_owner(owq1_ref).is_none());
        // The owner of `owq2` did not change.
        assert_true!(observe_owner(owq2_ref) == Some(current));

        // Wake the requeued waiter and the original waiter from `owq2`, which removes its owner.
        let mut hook = CountHook::default();
        let res = owq2_ref.wake_threads(u32::MAX, &mut hook);
        assert_true!(res == WakeThreadsResult { woken: 2, still_waiting: 0, owner: None });
        assert_eq!(hook.wake_count, 2);
        assert_true!(observe_owner(owq2_ref).is_none());

        assert_eq!(unwrap_ok!(waiter_a.join()), 0);
        assert_eq!(unwrap_ok!(waiter_b.join()), 0);
        assert_eq!(unwrap_ok!(waiter_c.join()), 0);
    }

    /// Verifies `wake_and_requeue` when waking the unchanged existing owner of `requeue_target`.
    #[test]
    fn wake_and_requeue_waking_existing_requeue_target_owner() {
        stack_pin_init!(let owq1 = OwnedWaitQueue::init());
        stack_pin_init!(let owq2 = OwnedWaitQueue::init());
        let owq1_ref: &OwnedWaitQueue = &owq1;
        let owq2_ref: &OwnedWaitQueue = &owq2;
        let queues = [owq1_ref, owq2_ref];

        // Block `waiter_a` in `owq1` (unowned), then block `waiter_c` in `owq2` with `waiter_a` as
        // `owq2`'s owner (acyclic chain: `waiter_c -> owq2 -> waiter_a -> owq1`).
        let ctx_a = WaiterContext::new(owq1_ref, None);
        // SAFETY: `waiter_a` is dropped (or joined) before `ctx_a`, and only blocks in `owq1` or
        // `owq2`.
        let waiter_a = unwrap_ok!(unsafe { spawn_waiter(&ctx_a, &queues) });
        let ctx_c = WaiterContext::new(owq2_ref, Some(waiter_a.thread()));
        // SAFETY: `waiter_c` is dropped (or joined) before `ctx_c` and `waiter_a`, and only blocks
        // in `owq1` or `owq2`.
        let waiter_c = unwrap_ok!(unsafe { spawn_waiter(&ctx_c, &queues) });
        assert_true!(observe_owner(owq1_ref).is_none());
        assert_true!(observe_owner(owq2_ref) == Some(waiter_a.thread()));

        // Wake `waiter_a` from `owq1` while proposing `waiter_a` (unchanged) as `owq2`'s owner.
        // Because `waiter_a` is locked in `wake_threads`, `new_requeue_target_owner_stop_point`
        // equals `waiter_a`, and `wake_and_requeue_internal` must not unlock its PI chain early.
        let mut wake_hook = CountHook::default();
        let mut requeue_hook = CountHook::default();
        let res = owq1_ref.wake_and_requeue(
            owq2_ref,
            // SAFETY: `waiter_a` is a joinable test thread that stays alive until joined below.
            Some(unsafe { waiter_a.thread().as_ref() }),
            1,
            0,
            &mut wake_hook,
            &mut requeue_hook,
            WakeOption::None,
        );
        assert_true!(res == WakeThreadsResult { woken: 1, still_waiting: 0, owner: None });
        assert_eq!(wake_hook.wake_count, 1);
        assert_true!(wake_hook.last_thread == Some(waiter_a.thread()));
        assert_eq!(requeue_hook.wake_count, 0);

        let mut hook = CountHook::default();
        let res = owq2_ref.wake_threads(u32::MAX, &mut hook);
        assert_true!(res == WakeThreadsResult { woken: 1, still_waiting: 0, owner: None });
        assert_eq!(hook.wake_count, 1);
        assert_true!(hook.last_thread == Some(waiter_c.thread()));

        assert_eq!(unwrap_ok!(waiter_c.join()), 0);
        assert_eq!(unwrap_ok!(waiter_a.join()), 0);
        assert_true!(observe_owner(owq1_ref).is_none());
        assert_true!(observe_owner(owq2_ref).is_none());
        expect_true!(owq1_ref.lock().is_unlocked());
        expect_true!(owq2_ref.lock().is_unlocked());
    }

    /// Verifies `assign_owner` when the old owner lies on the new owner's downstream PI chain.
    #[test]
    fn assign_owner_overlapping_old_owner_chain() {
        stack_pin_init!(let owq1 = OwnedWaitQueue::init());
        stack_pin_init!(let owq2 = OwnedWaitQueue::init());
        let owq1_ref: &OwnedWaitQueue = &owq1;
        let owq2_ref: &OwnedWaitQueue = &owq2;
        let queues = [owq1_ref, owq2_ref];
        // SAFETY: Called from a running kernel thread.
        let current = unsafe { ThreadPtr::current() };

        // Block `waiter_a` in `owq1` and `waiter_b` in `owq2`, both owned by `current`.
        let ctx_a = WaiterContext::new(owq1_ref, Some(current));
        // SAFETY: `waiter_a` is dropped (or joined) before `ctx_a`, `current` outlives it, and it
        // only blocks in `owq1`.
        let waiter_a = unwrap_ok!(unsafe { spawn_waiter(&ctx_a, &queues) });
        let ctx_b = WaiterContext::new(owq2_ref, Some(current));
        // SAFETY: `waiter_b` is dropped (or joined) before `ctx_b`, `current` outlives it, and it
        // only blocks in `owq2`.
        let waiter_b = unwrap_ok!(unsafe { spawn_waiter(&ctx_b, &queues) });
        assert_true!(observe_owner(owq1_ref) == Some(current));
        assert_true!(observe_owner(owq2_ref) == Some(current));

        // Reassign `owq1`'s owner from `current` to `waiter_b`, forming the acyclic chain
        // `waiter_a -> owq1 -> waiter_b -> owq2 -> current`. Because `current` is already locked
        // as part of `waiter_b`'s PI chain, `details.stop_point` equals `current`.
        // SAFETY: `waiter_b` is a joinable test thread that stays alive until joined below.
        assert_ok!(owq1_ref.assign_owner(Some(unsafe { waiter_b.thread().as_ref() })));
        assert_true!(observe_owner(owq1_ref) == Some(waiter_b.thread()));
        assert_true!(observe_owner(owq2_ref) == Some(current));

        let res = owq1_ref.wake_threads(u32::MAX, &mut DefaultWakeHooks);
        assert_true!(res == WakeThreadsResult { woken: 1, still_waiting: 0, owner: None });
        let res = owq2_ref.wake_threads(u32::MAX, &mut DefaultWakeHooks);
        assert_true!(res == WakeThreadsResult { woken: 1, still_waiting: 0, owner: None });

        assert_eq!(unwrap_ok!(waiter_a.join()), 0);
        assert_eq!(unwrap_ok!(waiter_b.join()), 0);
        assert_true!(observe_owner(owq1_ref).is_none());
        assert_true!(observe_owner(owq2_ref).is_none());
        expect_true!(owq1_ref.lock().is_unlocked());
        expect_true!(owq2_ref.lock().is_unlocked());
    }

    /// Verifies `cancel_baao_operation_locked` when the old owner is on the new owner's PI chain.
    #[test]
    fn cancel_baao_overlapping_old_owner_chain() {
        stack_pin_init!(let owq1 = OwnedWaitQueue::init());
        stack_pin_init!(let owq2 = OwnedWaitQueue::init());
        stack_pin_init!(let owq3 = OwnedWaitQueue::init());
        let owq1_ref: &OwnedWaitQueue = &owq1;
        let owq2_ref: &OwnedWaitQueue = &owq2;
        let owq3_ref: &OwnedWaitQueue = &owq3;
        let queues = [owq1_ref, owq2_ref, owq3_ref];
        // SAFETY: Called from a running kernel thread.
        let current_ptr = unsafe { ThreadPtr::current() };

        // Keep `waiter_old` blocked in `owq3` so it stays alive as an owner distinct from
        // `current`, then make `waiter_old` the owner of both `owq1` and `owq2`.
        let ctx_old = WaiterContext::new(owq3_ref, None);
        // SAFETY: `waiter_old` is dropped (or joined) before `ctx_old`, and only blocks in `owq3`.
        let waiter_old = unwrap_ok!(unsafe { spawn_waiter(&ctx_old, &queues) });
        let ctx_a = WaiterContext::new(owq1_ref, Some(waiter_old.thread()));
        // SAFETY: `waiter_a` is dropped (or joined) before `ctx_a` and `waiter_old`, and only
        // blocks in `owq1`.
        let waiter_a = unwrap_ok!(unsafe { spawn_waiter(&ctx_a, &queues) });
        let ctx_new = WaiterContext::new(owq2_ref, Some(waiter_old.thread()));
        // SAFETY: `waiter_new` is dropped (or joined) before `ctx_new` and `waiter_old`, and only
        // blocks in `owq2`.
        let waiter_new = unwrap_ok!(unsafe { spawn_waiter(&ctx_new, &queues) });
        assert_true!(observe_owner(owq1_ref) == Some(waiter_old.thread()));
        assert_true!(observe_owner(owq2_ref) == Some(waiter_old.thread()));
        assert_true!(observe_owner(owq3_ref).is_none());

        let waiter_new_ptr = waiter_new.thread();
        let mut details_owner = None;
        ChainLockTransaction::until_done(
            IRQ_SAVE_OPTION,
            clt_tag!("owq_rust_test_cancel_baao_overlap"),
            |token| -> TransactionResult<()> {
                // SAFETY: `current_ptr` is the currently executing thread.
                let current = unsafe { current_ptr.as_ref() };
                // SAFETY: `waiter_new_ptr` stays alive until joined below.
                let waiter_new_ref = unsafe { waiter_new_ptr.as_ref() };
                // SAFETY: The transaction holds no locks, `current` is the current thread, and
                // `waiter_new_ref` is live. `waiter_new_ref`'s PI chain (`waiter_new -> owq2 ->
                // waiter_old -> owq3`) includes `owq1`'s existing owner `waiter_old`, so
                // `details.stop_point` equals `waiter_old`.
                let Some((details, owq1_guard, current_guard)) = (unsafe {
                    owq1_ref.lock_for_baao_operation_or_backoff(
                        current,
                        Some(waiter_new_ref),
                        token,
                    )
                }) else {
                    return Action::Backoff.into();
                };
                details_owner = details.new_owner();
                ChainLockTransaction::finalize(token);
                // SAFETY: `details`, `owq1_guard`, and `current_guard` were produced by
                // `lock_for_baao_operation_or_backoff` above and the transaction is finalized.
                unsafe {
                    OwnedWaitQueue::cancel_baao_operation_locked(
                        owq1_guard,
                        current_guard,
                        &details,
                        token,
                    );
                }
                DONE.into()
            },
        );
        assert_true!(details_owner == Some(waiter_new_ptr));
        assert_true!(observe_owner(owq1_ref) == Some(waiter_old.thread()));
        expect_true!(owq1_ref.lock().is_unlocked());
        expect_true!(owq2_ref.lock().is_unlocked());
        expect_true!(owq3_ref.lock().is_unlocked());

        for owq in queues {
            let res = owq.wake_threads(u32::MAX, &mut DefaultWakeHooks);
            assert_eq!(res.woken, 1);
        }
        assert_eq!(unwrap_ok!(waiter_a.join()), 0);
        assert_eq!(unwrap_ok!(waiter_new.join()), 0);
        assert_eq!(unwrap_ok!(waiter_old.join()), 0);
        for owq in queues {
            assert_true!(observe_owner(owq).is_none());
        }
    }

    /// Verifies `cancel_baao_operation_locked` and waking waiters via locked wake operations.
    #[test]
    fn locked_wake_and_cancel_baao() {
        stack_pin_init!(let owq = OwnedWaitQueue::init());
        let owq_ref: &OwnedWaitQueue = &owq;
        let queues = [owq_ref];
        // SAFETY: Called from a running kernel thread.
        let current_ptr = unsafe { ThreadPtr::current() };
        // SAFETY: `current_ptr` is the currently executing thread.
        let current = unsafe { current_ptr.as_ref() };

        // Test `lock_for_baao_operation_or_backoff` + `cancel_baao_operation_locked`.
        let mut details_owner_1 = Some(current_ptr);
        ChainLockTransaction::until_done(
            IRQ_SAVE_OPTION,
            clt_tag!("owq_rust_test_cancel_baao_1"),
            |token| -> TransactionResult<()> {
                // SAFETY: The transaction holds no locks and `current` is the current thread.
                let Some((details, owq_guard, current_guard)) =
                    (unsafe { owq_ref.lock_for_baao_operation_or_backoff(current, None, token) })
                else {
                    return Action::Backoff.into();
                };
                details_owner_1 = details.new_owner();
                ChainLockTransaction::finalize(token);
                // SAFETY: `details`, `owq_guard`, and `current_guard` were produced by
                // `lock_for_baao_operation_or_backoff` above and the transaction is finalized.
                unsafe {
                    OwnedWaitQueue::cancel_baao_operation_locked(
                        owq_guard,
                        current_guard,
                        &details,
                        token,
                    );
                }
                DONE.into()
            },
        );
        expect_true!(details_owner_1.is_none());
        expect_true!(owq_ref.lock().is_unlocked());

        // Test `try_lock_for_baao_operation_locked` + `cancel_baao_operation_locked`.
        let mut details_owner_2 = Some(current_ptr);
        ChainLockTransaction::until_done(
            IRQ_SAVE_OPTION,
            clt_tag!("owq_rust_test_cancel_baao_2"),
            |token| -> TransactionResult<()> {
                let mut owq_guard = OwnerGuard::new(owq_ref, token);
                // SAFETY: `current`'s lock is not held and `current` is the current thread.
                let Some((details, current_guard)) = (unsafe {
                    owq_guard.proof().try_lock_for_baao_operation_locked(current, None, token)
                }) else {
                    owq_guard.release();
                    return Action::Backoff.into();
                };
                details_owner_2 = details.new_owner();
                ChainLockTransaction::finalize(token);
                // SAFETY: `details`, `owq_guard`, and `current_guard` were produced by
                // `try_lock_for_baao_operation_locked` above and the transaction is finalized.
                unsafe {
                    OwnedWaitQueue::cancel_baao_operation_locked(
                        owq_guard,
                        current_guard,
                        &details,
                        token,
                    );
                }
                DONE.into()
            },
        );
        expect_true!(details_owner_2.is_none());
        expect_true!(owq_ref.lock().is_unlocked());

        // Spawn two waiters and wake them one by one using the locked wake APIs.
        let ctx_a = WaiterContext::new(owq_ref, Some(current_ptr));
        // SAFETY: `waiter_a` is dropped (or joined) before `ctx_a`, and only blocks in `owq`.
        let waiter_a = unwrap_ok!(unsafe { spawn_waiter(&ctx_a, &queues) });
        let ctx_b = WaiterContext::new(owq_ref, None);
        // SAFETY: `waiter_b` is dropped (or joined) before `ctx_b`, and only blocks in `owq`.
        let waiter_b = unwrap_ok!(unsafe { spawn_waiter(&ctx_b, &queues) });

        // Wake the first waiter using `lock_for_wake_operation_or_backoff` + `wake_threads_locked`
        // with `WakeOption::AssignOwner`.
        let mut hook_1 = CountHook::default();
        let mut res_1 = EMPTY_RESULT;
        ChainLockTransaction::until_done(
            PREEMPT_DISABLE_AND_IRQ_SAVE_OPTION,
            clt_tag!("owq_rust_test_locked_wake_1"),
            |token| -> TransactionResult<()> {
                // SAFETY: Preemption is disabled by `PREEMPT_DISABLE_AND_IRQ_SAVE_OPTION`.
                let preempt_token = unsafe { PreemptDisabledToken::new() };
                stack_pin_init!(let unblock_list = ThreadUnblockList::init());
                // SAFETY: No locks are held, no proof or guard for any node in `owq_ref`'s
                // downstream PI chain or any waiter in `owq_ref` is live, `unblock_list` is empty,
                // and the acquired locks are processed by `wake_threads_locked` below.
                let Some(mut guard) = (unsafe {
                    owq_ref.lock_for_wake_operation_or_backoff(
                        1,
                        &mut hook_1,
                        unblock_list.as_mut(),
                        token,
                    )
                }) else {
                    return Action::Backoff.into();
                };
                ChainLockTransaction::finalize(token);
                let mut proof = guard.proof();
                // SAFETY: `unblock_list` was populated by `lock_for_wake_operation_or_backoff`
                // with `max_wake == 1`, and the transaction is finalized.
                res_1 = unsafe {
                    proof.wake_threads_locked(
                        unblock_list.as_mut(),
                        &mut hook_1,
                        WakeOption::AssignOwner,
                        ForceInheritance::No,
                        token,
                        &preempt_token,
                    )
                };
                DONE.into()
            },
        );
        assert_eq!(res_1.woken, 1);
        assert_eq!(res_1.still_waiting, 1);
        assert_true!(res_1.owner.is_some());

        // Wake the second waiter using `lock_for_wake_operation_locked` + `wake_threads_locked`.
        let mut hook_2 = CountHook::default();
        let mut res_2 = EMPTY_RESULT;
        ChainLockTransaction::until_done(
            PREEMPT_DISABLE_AND_IRQ_SAVE_OPTION,
            clt_tag!("owq_rust_test_locked_wake_2"),
            |token| -> TransactionResult<()> {
                // SAFETY: Preemption is disabled by `PREEMPT_DISABLE_AND_IRQ_SAVE_OPTION`.
                let preempt_token = unsafe { PreemptDisabledToken::new() };
                let mut guard = OwnerGuard::new(owq_ref, token);
                let mut proof = guard.proof();
                stack_pin_init!(let unblock_list = ThreadUnblockList::init());
                // SAFETY: No downstream or waiter locks are held, no proof or guard for any node in
                // `owq_ref`'s downstream PI chain or any waiter in `owq_ref` is live,
                // `unblock_list` is empty, and the acquired locks are processed by
                // `wake_threads_locked` below.
                if !unsafe {
                    proof.lock_for_wake_operation_locked(
                        1,
                        &mut hook_2,
                        unblock_list.as_mut(),
                        token,
                    )
                } {
                    guard.release();
                    return Action::Backoff.into();
                }
                ChainLockTransaction::finalize(token);
                // SAFETY: `unblock_list` was populated by `lock_for_wake_operation_locked` on
                // `owq_ref` in this transaction, and the transaction is finalized.
                res_2 = unsafe {
                    proof.wake_threads_locked(
                        unblock_list.as_mut(),
                        &mut hook_2,
                        WakeOption::None,
                        ForceInheritance::No,
                        token,
                        &preempt_token,
                    )
                };
                DONE.into()
            },
        );
        assert_true!(res_2 == WakeThreadsResult { woken: 1, still_waiting: 0, owner: None });

        assert_eq!(unwrap_ok!(waiter_a.join()), 0);
        assert_eq!(unwrap_ok!(waiter_b.join()), 0);
        assert_true!(observe_owner(owq_ref).is_none());
    }

    /// Verifies the split single-waiter wake flow on empty and populated queues.
    #[test]
    fn split_wake_one_empty_and_populated() {
        // Exercises `lock_for_wake_one_or_backoff` + `dequeue_one_and_release_locked` followed by
        // a separate `scheduler::unblock` (the split flow used by `MessageWaiter::signal`).
        stack_pin_init!(let owq = OwnedWaitQueue::init());
        let owq_ref: &OwnedWaitQueue = &owq;
        let queues = [owq_ref];
        // SAFETY: Called from a running kernel thread.
        let current_ptr = unsafe { ThreadPtr::current() };
        // SAFETY: `current_ptr` is the currently executing thread.
        let current = unsafe { current_ptr.as_ref() };

        // An empty queue: nothing is dequeued, the hook is never consulted, and the queue's lock
        // is released.
        for option in [WakeOption::None, WakeOption::AssignOwner] {
            let mut hook = CountHook::default();
            let obs = wake_one_split(owq_ref, &mut hook, option);
            assert_true!(obs.res == EMPTY_RESULT);
            assert_true!(obs.waiter.is_none());
            assert_true!(obs.queue_released);
            assert_eq!(hook.allow_count, 0);
            assert_eq!(hook.wake_count, 0);
            expect_true!(owq_ref.lock().is_unlocked());
        }

        // Block a waiter which declares the test thread to be the owner of the queue.
        let ctx_a = WaiterContext::new(owq_ref, Some(current_ptr));
        // SAFETY: `waiter_a` is dropped (or joined) before `ctx_a`, and only blocks in `owq`.
        let waiter_a = unwrap_ok!(unsafe { spawn_waiter(&ctx_a, &queues) });
        assert_true!(observe_owner(owq_ref) == Some(current_ptr));
        assert_true!(owns_any_queue(current));

        // A hook which denies the waiter leaves it blocked, but still removes the owner.
        let mut deny_hook = CountHook { deny: true, ..Default::default() };
        let obs = wake_one_split(owq_ref, &mut deny_hook, WakeOption::None);
        assert_true!(obs.res == WakeThreadsResult { woken: 0, still_waiting: 1, owner: None });
        assert_true!(obs.waiter.is_none());
        assert_true!(obs.queue_released);
        assert_true!(deny_hook.allow_count >= 1);
        assert_eq!(deny_hook.wake_count, 0);
        assert_true!(observe_owner(owq_ref).is_none());
        assert_true!(!owns_any_queue(current));

        // Block a second waiter, then wake one thread and make it the owner, since another thread
        // is still waiting. The queue's lock is released before the waiter is unblocked, while the
        // waiter's lock is held until then.
        let ctx_b = WaiterContext::new(owq_ref, None);
        // SAFETY: `waiter_b` is dropped (or joined) before `ctx_b`, and only blocks in `owq`.
        let waiter_b = unwrap_ok!(unsafe { spawn_waiter(&ctx_b, &queues) });
        let mut assign_hook = CountHook::default();
        let obs = wake_one_split(owq_ref, &mut assign_hook, WakeOption::AssignOwner);
        assert_eq!(obs.res.woken, 1);
        assert_eq!(obs.res.still_waiting, 1);
        assert_true!(obs.waiter.is_some());
        assert_true!(obs.res.owner == obs.waiter);
        assert_true!(obs.queue_released);
        assert_true!(obs.waiter_held_until_unblock);
        assert_eq!(assign_hook.wake_count, 1);
        assert_true!(assign_hook.last_thread == obs.waiter);
        assert_true!(
            obs.waiter == Some(waiter_a.thread()) || obs.waiter == Some(waiter_b.thread())
        );
        // `observe_owner` is not checked here: the woken owner may already have exited (which
        // disowns the queue). `obs.res.owner` above checks the assignment deterministically.
        let first = obs.waiter;

        // Wake the remaining thread with `WakeOption::None`, which removes the owner.
        let mut wake_hook = CountHook::default();
        let obs = wake_one_split(owq_ref, &mut wake_hook, WakeOption::None);
        assert_true!(obs.res == WakeThreadsResult { woken: 1, still_waiting: 0, owner: None });
        assert_true!(obs.waiter.is_some());
        assert_true!(obs.waiter != first);
        assert_true!(obs.queue_released);
        assert_true!(obs.waiter_held_until_unblock);
        assert_eq!(wake_hook.wake_count, 1);
        assert_true!(wake_hook.last_thread == obs.waiter);
        assert_true!(observe_owner(owq_ref).is_none());

        assert_eq!(unwrap_ok!(waiter_a.join()), 0);
        assert_eq!(unwrap_ok!(waiter_b.join()), 0);
        expect_true!(owq_ref.lock().is_unlocked());
    }

    /// Verifies `wake_threads(1, ..)` with two waiters clears the existing owner's PI edge.
    #[test]
    fn wake_one_of_two_clears_existing_owner() {
        // With `WakeOption::None`, waking one of two waiters removes the old owner's PI edge
        // while leaving the other waiter blocked in the (now unowned) queue.
        stack_pin_init!(let owq = OwnedWaitQueue::init());
        let owq_ref: &OwnedWaitQueue = &owq;
        let queues = [owq_ref];
        // SAFETY: Called from a running kernel thread.
        let current_ptr = unsafe { ThreadPtr::current() };
        // SAFETY: `current_ptr` is the currently executing thread.
        let current = unsafe { current_ptr.as_ref() };
        assert_true!(!owns_any_queue(current));

        // Block two waiters, each declaring the test thread to be the owner of the queue.
        let ctx_a = WaiterContext::new(owq_ref, Some(current_ptr));
        // SAFETY: `waiter_a` is dropped (or joined) before `ctx_a`, and only blocks in `owq`.
        let waiter_a = unwrap_ok!(unsafe { spawn_waiter(&ctx_a, &queues) });
        let ctx_b = WaiterContext::new(owq_ref, Some(current_ptr));
        // SAFETY: `waiter_b` is dropped (or joined) before `ctx_b`, and only blocks in `owq`.
        let waiter_b = unwrap_ok!(unsafe { spawn_waiter(&ctx_b, &queues) });
        assert_true!(observe_owner(owq_ref) == Some(current_ptr));
        assert_true!(owns_any_queue(current));

        let mut hook = CountHook::default();
        let res = owq_ref.wake_threads(1, &mut hook);
        assert_true!(res == WakeThreadsResult { woken: 1, still_waiting: 1, owner: None });
        assert_true!(hook.allow_count >= 1);
        assert_eq!(hook.wake_count, 1);
        let first = hook.last_thread;
        assert_true!(first == Some(waiter_a.thread()) || first == Some(waiter_b.thread()));
        // The old owner's PI edge was removed: the queue has no owner, and the test thread no
        // longer owns it.
        assert_true!(observe_owner(owq_ref).is_none());
        assert_true!(!owns_any_queue(current));

        // Wake the remaining waiter.
        let mut hook = CountHook::default();
        let res = owq_ref.wake_threads(1, &mut hook);
        assert_true!(res == WakeThreadsResult { woken: 1, still_waiting: 0, owner: None });
        assert_eq!(hook.wake_count, 1);
        assert_true!(hook.last_thread.is_some());
        assert_true!(hook.last_thread != first);

        assert_eq!(unwrap_ok!(waiter_a.join()), 0);
        assert_eq!(unwrap_ok!(waiter_b.join()), 0);
        assert_true!(observe_owner(owq_ref).is_none());
        assert_true!(!owns_any_queue(current));
    }

    /// Verifies `wake_threads` stops at the first waiter rejected by `hook.allow`.
    #[test]
    fn wake_threads_stops_at_first_rejected_waiter() {
        // When `hook.allow` rejects only the front waiter, `wake_threads` wakes nothing rather
        // than skipping to the next waiter, on both the single-waiter (`wake_count == 1`) and
        // multi-waiter paths.
        stack_pin_init!(let owq = OwnedWaitQueue::init());
        let owq_ref: &OwnedWaitQueue = &owq;
        let queues = [owq_ref];

        let ctx_a = WaiterContext::new(owq_ref, None);
        // SAFETY: `waiter_a` is dropped (or joined) before `ctx_a`, and only blocks in `owq`.
        let waiter_a = unwrap_ok!(unsafe { spawn_waiter(&ctx_a, &queues) });
        let ctx_b = WaiterContext::new(owq_ref, None);
        // SAFETY: `waiter_b` is dropped (or joined) before `ctx_b`, and only blocks in `owq`.
        let waiter_b = unwrap_ok!(unsafe { spawn_waiter(&ctx_b, &queues) });

        // Single-waiter path: only the front waiter is considered.
        let mut reject_hook = RejectFirstHook::default();
        let res = owq_ref.wake_threads(1, &mut reject_hook);
        assert_true!(res == WakeThreadsResult { woken: 0, still_waiting: 2, owner: None });
        assert_true!(reject_hook.rejected.is_some());
        assert_true!(reject_hook.rejected_allow_count >= 1);
        assert_eq!(reject_hook.other_allow_count, 0);
        assert_eq!(reject_hook.wake_count, 0);
        let front = reject_hook.rejected;
        assert_true!(front == Some(waiter_a.thread()) || front == Some(waiter_b.thread()));

        // Multi-waiter path: rejecting the front waiter also stops the wake.
        let mut reject_hook = RejectFirstHook { rejected: front, ..Default::default() };
        let res = owq_ref.wake_threads(2, &mut reject_hook);
        assert_true!(res == WakeThreadsResult { woken: 0, still_waiting: 2, owner: None });
        assert_true!(reject_hook.rejected_allow_count >= 1);
        assert_eq!(reject_hook.other_allow_count, 0);
        assert_eq!(reject_hook.wake_count, 0);

        // The rejected waiter was indeed the front waiter: it is the one woken next.
        let mut hook = CountHook::default();
        let res = owq_ref.wake_threads(1, &mut hook);
        assert_true!(res == WakeThreadsResult { woken: 1, still_waiting: 1, owner: None });
        assert_true!(hook.last_thread == front);

        let mut hook = CountHook::default();
        let res = owq_ref.wake_threads(1, &mut hook);
        assert_true!(res == WakeThreadsResult { woken: 1, still_waiting: 0, owner: None });
        assert_true!(hook.last_thread.is_some());
        assert_true!(hook.last_thread != front);

        assert_eq!(unwrap_ok!(waiter_a.join()), 0);
        assert_eq!(unwrap_ok!(waiter_b.join()), 0);
    }

    /// Verifies `OwnedWaitQueue` lock proofs and guarded field accessors.
    #[test]
    fn owned_wait_queue_proof_accessors() {
        stack_pin_init!(let owq = OwnedWaitQueue::init());
        let owq_ref: &OwnedWaitQueue = &owq;
        expect_true!(owq_ref.lock().is_unlocked());

        {
            single_chain_lock_guard_owned!(
                scope,
                owq_ref,
                IRQ_SAVE_OPTION,
                clt_tag!("owned_wait_queue_scope")
            );
            expect_true!(owq_ref.lock().is_held(scope.token()));
            let mut proof = scope.proof();
            expect_true!(proof.owner_thread().is_none());
            expect_true!(proof.inherited_scheduler_state_storage().is_none());
            expect_eq!(proof.collection().count(), 0);
            // SAFETY: Calling `.count()` on `collection_mut()` does not mutate the collection, and
            // setting `owner_thread_mut()` and `inherited_scheduler_state_storage_mut()` to `None`
            // on an empty, unowned queue preserves all `OwnedWaitQueue` safety invariants.
            unsafe {
                expect_eq!(proof.collection_mut().count(), 0);
                *proof.owner_thread_mut() = None;
                *proof.inherited_scheduler_state_storage_mut() = None;
            }
            {
                let mut base_proof = proof.as_base();
                expect_true!(core::ptr::eq(base_proof.owner(), &owq_ref.base));
                expect_eq!(base_proof.collection().count(), 0);
                // SAFETY: Calling `.count()` on `collection_mut()` does not mutate the collection.
                expect_eq!(unsafe { base_proof.collection_mut() }.count(), 0);
            }
        }
        expect_true!(owq_ref.lock().is_unlocked());

        owq_ref.reset_owner_if_no_waiters();
        expect_true!(owq_ref.lock().is_unlocked());
    }

    /// Verifies empty `OwnedWaitQueue` FFI operations using `ChainLockProof` and `OwnerGuard`.
    #[test]
    fn empty_owned_wait_queue_operations() {
        stack_pin_init!(let owq = OwnedWaitQueue::init());
        stack_pin_init!(let target_owq = OwnedWaitQueue::init());
        let owq_ref: &OwnedWaitQueue = &owq;
        let target_ref: &OwnedWaitQueue = &target_owq;

        expect_eq!(owq_ref.magic(), OWNED_MAGIC);
        // SAFETY: `owq_ref` is a local queue with no concurrent mutations.
        unsafe {
            owq_ref.assert_not_owned();
            owq_ref.assert_safe_for_pooling();
        }
        expect_true!(owq_ref.assign_owner(None).is_ok());

        // SAFETY: We are executing in a valid kernel thread context.
        let current_thread = unsafe { ThreadPtr::current().as_ref() };
        let mut assign_locked_ok = false;
        ChainLockTransaction::until_done(
            PREEMPT_DISABLE_AND_IRQ_SAVE_OPTION,
            clt_tag!("empty_owq_assign_owner_locked"),
            |token| {
                // SAFETY: Preemption is disabled by `PREEMPT_DISABLE_AND_IRQ_SAVE_OPTION`.
                let preempt_token = unsafe { PreemptDisabledToken::new() };
                let mut thread_guard = OwnerGuard::new(current_thread, token);
                let mut thread_proof = thread_guard.proof();
                // SAFETY: `current_thread` is running and not blocked in any wait queue.
                assign_locked_ok = unsafe {
                    owq_ref.assign_owner_locked(&mut thread_proof, token, &preempt_token)
                }
                .is_ok();
                DONE
            },
        );
        expect_true!(assign_locked_ok);
        owq_ref.reset_owner_if_no_waiters();
        // SAFETY: `owq_ref` is a local queue with no concurrent mutations.
        unsafe {
            owq_ref.assert_not_owned();
        }

        let mut hooks = OwnedWaitQueue::default_wake_hooks();
        let wake_res = owq_ref.wake_threads(1, &mut hooks);
        expect_true!(wake_res == WakeThreadsResult::default());
        let wake_assign_res = owq_ref.wake_thread_and_assign_owner(&mut hooks);
        expect_true!(wake_assign_res == WakeThreadsResult::default());
        let mut requeue_hooks = OwnedWaitQueue::default_wake_hooks();
        let requeue_res = owq_ref.wake_and_requeue(
            target_ref,
            None,
            1,
            1,
            &mut hooks,
            &mut requeue_hooks,
            WakeOption::None,
        );
        expect_true!(requeue_res == WakeThreadsResult::default());

        let mut is_empty = false;
        let mut count = 1;
        let mut front = None;
        let mut owner = None;
        let mut pi_res = ChainLockResult::Backoff;
        let mut locked_res_1 = WakeThreadsResult { woken: 1, still_waiting: 1, owner: None };
        ChainLockTransaction::until_done(
            PREEMPT_DISABLE_AND_IRQ_SAVE_OPTION,
            clt_tag!("empty_owq_ops"),
            |token| {
                // SAFETY: Preemption is disabled by `PREEMPT_DISABLE_AND_IRQ_SAVE_OPTION`.
                let preempt_token = unsafe { PreemptDisabledToken::new() };
                {
                    let mut guard = OwnerGuard::new(owq_ref, token);
                    let mut proof = guard.proof();
                    is_empty = proof.is_empty();
                    count = proof.count();
                    front = proof.peek_front();
                    proof.validate_queue();
                    owner = proof.queue_owner();
                    let _profile = proof.get_effective_profile();
                    // SAFETY: The queue is empty and `proof` proves the lock is held.
                    pi_res = unsafe { OwnedWaitQueue::lock_pi_chain(&mut proof, token) };
                    stack_pin_init!(let unblock_list = ThreadUnblockList::init());
                    // SAFETY: The queue is empty and unowned (so there are no waiters or downstream
                    // PI chain), `unblock_list` is empty, and any locks acquired in `unblock_list`
                    // are processed by `wake_threads_locked` below.
                    let ok = unsafe {
                        proof.lock_for_wake_operation_locked(
                            1,
                            &mut hooks,
                            unblock_list.as_mut(),
                            token,
                        )
                    };
                    assert!(ok, "empty queue lock_for_wake_operation_locked should succeed");
                    ChainLockTransaction::finalize(token);
                    // SAFETY: `unblock_list` was populated by `lock_for_wake_operation_locked` on
                    // `owq_ref` in this transaction, and the transaction is finalized.
                    locked_res_1 = unsafe {
                        proof.wake_threads_locked(
                            unblock_list.as_mut(),
                            &mut hooks,
                            WakeOption::None,
                            ForceInheritance::No,
                            token,
                            &preempt_token,
                        )
                    };
                }
                DONE
            },
        );
        expect_true!(is_empty);
        expect_eq!(count, 0);
        expect_true!(front.is_none());
        expect_true!(owner.is_none());
        expect_true!(pi_res == ChainLockResult::Ok);
        expect_true!(locked_res_1 == WakeThreadsResult::default());

        let mut locked_res_2 = WakeThreadsResult { woken: 1, still_waiting: 1, owner: None };
        ChainLockTransaction::until_done(
            PREEMPT_DISABLE_AND_IRQ_SAVE_OPTION,
            clt_tag!("empty_owq_lock_for_wake_or_backoff"),
            |token| {
                // SAFETY: Preemption is disabled by `PREEMPT_DISABLE_AND_IRQ_SAVE_OPTION`.
                let preempt_token = unsafe { PreemptDisabledToken::new() };
                stack_pin_init!(let unblock_list = ThreadUnblockList::init());
                // SAFETY: `owq_ref.lock()` is not held, the queue is empty and unowned (so there
                // are no waiters or downstream PI chain), `unblock_list` is empty, and the
                // returned `guard` and `unblock_list` are processed and released below.
                let mut guard = unsafe {
                    owq_ref.lock_for_wake_operation_or_backoff(
                        1,
                        &mut hooks,
                        unblock_list.as_mut(),
                        token,
                    )
                }
                .expect("empty queue lock_for_wake_operation_or_backoff should succeed");
                ChainLockTransaction::finalize(token);
                let mut proof = guard.proof();
                // SAFETY: `unblock_list` was populated by `lock_for_wake_operation_or_backoff` on
                // `owq_ref` in this transaction, and the transaction is finalized.
                locked_res_2 = unsafe {
                    proof.wake_threads_locked(
                        unblock_list.as_mut(),
                        &mut hooks,
                        WakeOption::None,
                        ForceInheritance::No,
                        token,
                        &preempt_token,
                    )
                };
                DONE
            },
        );
        expect_true!(locked_res_2 == WakeThreadsResult::default());
        expect_true!(owq_ref.lock().is_unlocked());
    }

    /// Observations from a 3-step `OwnedWaitQueue` swap operation.
    struct SwapObservations {
        validated_new_owner: Option<ThreadPtr>,
        dequeued: u32,
        wake_owq_locked_after_dequeue: bool,
        result: Result<(), Status>,
    }

    /// Executes `lock_for_swap_operation_or_backoff` -> `dequeue_swap_wake_waiter_locked` ->
    /// `block_and_assign_owner_for_swap_locked` on the current thread and returns observations.
    fn swap_current_thread<H: IWakeRequeueHook>(
        wake_owq: &OwnedWaitQueue,
        wait_owq: &OwnedWaitQueue,
        new_owner: Option<&Thread>,
        hooks: &mut H,
        deadline: Deadline,
    ) -> SwapObservations {
        // SAFETY: Called from a running kernel thread.
        let current = unsafe { ThreadPtr::current().as_ref() };
        let _eager_resched_disabler = AnnotatedAutoEagerReschedDisabler::new();
        // SAFETY: Preemption is disabled by `_eager_resched_disabler`.
        let preempt_token = unsafe { PreemptDisabledToken::new() };
        ChainLockTransaction::until_done(
            IRQ_SAVE_OPTION,
            clt_tag!("owq_rust_test_swap"),
            |token| -> TransactionResult<SwapObservations> {
                // SAFETY: No locks are held, `wake_owq` and `wait_owq` are distinct, `current` is
                // the running thread, and `new_owner` (if any) is kept alive by the test.
                let Some((mut details, wake_guard, wait_guard, mut current_guard)) = (unsafe {
                    wait_owq.lock_for_swap_operation_or_backoff(
                        wake_owq, current, new_owner, hooks, token,
                    )
                }) else {
                    return Action::Backoff.into();
                };
                ChainLockTransaction::finalize(token);
                let validated_new_owner = details.new_owner();
                // SAFETY: `wake_guard` and `details` came from
                // `lock_for_swap_operation_or_backoff` in this finalized transaction.
                let dequeued = unsafe {
                    OwnedWaitQueue::dequeue_swap_wake_waiter_locked(
                        wake_guard,
                        &mut details,
                        hooks,
                        token,
                        &preempt_token,
                    )
                };
                let wake_owq_locked_after_dequeue = !wake_owq.lock().is_unlocked();
                let mut current_proof = current_guard.proof();
                // SAFETY: `wait_guard` and `details` were prepared above in the finalized
                // transaction with preemption disabled.
                let result = unsafe {
                    OwnedWaitQueue::block_and_assign_owner_for_swap_locked(
                        wait_guard,
                        &mut current_proof,
                        &deadline,
                        &mut details,
                        ResourceOwnership::Normal,
                        Interruptible::No,
                        ForceInheritance::No,
                        token,
                        &preempt_token,
                    )
                };
                current_guard.release();
                TransactionResult::Value(SwapObservations {
                    validated_new_owner,
                    dequeued,
                    wake_owq_locked_after_dequeue,
                    result,
                })
            },
        )
    }

    /// Returns the front waiter currently queued in `owq`, if any.
    fn peek_front_waiter(owq: &OwnedWaitQueue) -> Option<ThreadPtr> {
        single_chain_lock_guard_owned!(
            scope,
            owq,
            IRQ_SAVE_OPTION,
            clt_tag!("owq_rust_test_peek_front")
        );
        scope.proof().peek_front()
    }

    /// Verifies `new_owner_stop_point == wake_owq` retains `wake_guard` across dequeue.
    #[test]
    fn swap_new_owner_stop_point_at_wake_owq() {
        stack_pin_init!(let wake_owq = OwnedWaitQueue::init());
        stack_pin_init!(let wait_owq = OwnedWaitQueue::init());
        let wake_ref: &OwnedWaitQueue = &wake_owq;
        let wait_ref: &OwnedWaitQueue = &wait_owq;
        let queues = [wake_ref, wait_ref];

        let ctx1 = WaiterContext::new(wake_ref, None);
        let ctx2 = WaiterContext::new(wake_ref, None);
        // SAFETY: `w1` and `w2` are joined before `ctx1`, `ctx2`, and `queues` are dropped.
        let w1 = unwrap_ok!(unsafe { spawn_waiter(&ctx1, &queues) });
        let w2 = unwrap_ok!(unsafe { spawn_waiter(&ctx2, &queues) });

        let front = peek_front_waiter(wake_ref).expect("wake_owq should have a front waiter");
        let (head, non_head) = if front == w1.thread() { (w1, w2) } else { (w2, w1) };

        let mut hooks = DefaultWakeHooks;
        let deadline = Deadline::after_mono(DurationMono::from_millis(10), TimerSlack::none());
        // SAFETY: `non_head` is alive and blocked in `wake_owq`.
        let obs = swap_current_thread(
            wake_ref,
            wait_ref,
            Some(unsafe { non_head.thread().as_ref() }),
            &mut hooks,
            deadline,
        );
        expect_eq!(obs.dequeued, 1);
        expect_true!(obs.validated_new_owner == Some(non_head.thread()));
        expect_true!(obs.wake_owq_locked_after_dequeue);
        assert_err!(obs.result, Status::TIMED_OUT);
        expect_true!(wake_ref.lock().is_unlocked());
        expect_true!(wait_ref.lock().is_unlocked());

        assert_eq!(unwrap_ok!(head.join()), 0);
        let wake_rest = wake_ref.wake_threads(u32::MAX, &mut DefaultWakeHooks);
        expect_eq!(wake_rest.woken, 1);
        assert_eq!(unwrap_ok!(non_head.join()), 0);
    }

    /// Verifies `old_owner_stop_point == wake_owq` retains `wake_guard` and clears old owner.
    #[test]
    fn swap_old_owner_stop_point_at_wake_owq() {
        stack_pin_init!(let wake_owq = OwnedWaitQueue::init());
        stack_pin_init!(let wait_owq = OwnedWaitQueue::init());
        let wake_ref: &OwnedWaitQueue = &wake_owq;
        let wait_ref: &OwnedWaitQueue = &wait_owq;
        let queues = [wake_ref, wait_ref];

        let ctx1 = WaiterContext::new(wake_ref, None);
        let ctx2 = WaiterContext::new(wake_ref, None);
        // SAFETY: Waiters are joined before contexts and queues are dropped.
        let w1 = unwrap_ok!(unsafe { spawn_waiter(&ctx1, &queues) });
        let w2 = unwrap_ok!(unsafe { spawn_waiter(&ctx2, &queues) });

        let front = peek_front_waiter(wake_ref).expect("wake_owq should have a front waiter");
        let (head, non_head) = if front == w1.thread() { (w1, w2) } else { (w2, w1) };

        // Block `u` in `wait_owq` owned by `non_head` (whose PI chain stops at `wake_owq`).
        let u_ctx = WaiterContext::new(wait_ref, Some(non_head.thread()));
        // SAFETY: `u` is joined before `u_ctx`, `non_head`, and `queues` are dropped.
        let u = unwrap_ok!(unsafe { spawn_waiter(&u_ctx, &queues) });
        assert_true!(observe_owner(wait_ref) == Some(non_head.thread()));

        let mut hooks = DefaultWakeHooks;
        let deadline = Deadline::after_mono(DurationMono::from_millis(10), TimerSlack::none());
        let obs = swap_current_thread(wake_ref, wait_ref, None, &mut hooks, deadline);
        expect_eq!(obs.dequeued, 1);
        expect_true!(obs.validated_new_owner.is_none());
        expect_true!(obs.wake_owq_locked_after_dequeue);
        assert_err!(obs.result, Status::TIMED_OUT);
        expect_true!(observe_owner(wait_ref).is_none());

        assert_eq!(unwrap_ok!(head.join()), 0);
        let _ = wake_ref.wake_threads(u32::MAX, &mut DefaultWakeHooks);
        let _ = wait_ref.wake_threads(u32::MAX, &mut DefaultWakeHooks);
        assert_eq!(unwrap_ok!(u.join()), 0);
        assert_eq!(unwrap_ok!(non_head.join()), 0);
    }

    /// Verifies swap locking when `old_wait_owner == W` and when `old_wait_owner == current_thread`.
    #[test]
    fn swap_old_wait_owner_is_woken_or_current() {
        // Case 1: `old_wait_owner == W` (the head waiter being woken from `wake_owq`).
        {
            stack_pin_init!(let wake_owq = OwnedWaitQueue::init());
            stack_pin_init!(let wait_owq = OwnedWaitQueue::init());
            let wake_ref: &OwnedWaitQueue = &wake_owq;
            let wait_ref: &OwnedWaitQueue = &wait_owq;
            let queues = [wake_ref, wait_ref];

            let w_ctx = WaiterContext::new(wake_ref, None);
            // SAFETY: Waiters are joined before contexts and queues are dropped.
            let w = unwrap_ok!(unsafe { spawn_waiter(&w_ctx, &queues) });
            let u_ctx = WaiterContext::new(wait_ref, Some(w.thread()));
            let u = unwrap_ok!(unsafe { spawn_waiter(&u_ctx, &queues) });
            assert_true!(observe_owner(wait_ref) == Some(w.thread()));

            let mut hooks = DefaultWakeHooks;
            let deadline = Deadline::after_mono(DurationMono::from_millis(10), TimerSlack::none());
            let obs = swap_current_thread(wake_ref, wait_ref, None, &mut hooks, deadline);
            expect_eq!(obs.dequeued, 1);
            expect_true!(obs.validated_new_owner.is_none());
            assert_err!(obs.result, Status::TIMED_OUT);
            expect_true!(observe_owner(wait_ref).is_none());

            assert_eq!(unwrap_ok!(w.join()), 0);
            let _ = wait_ref.wake_threads(u32::MAX, &mut DefaultWakeHooks);
            assert_eq!(unwrap_ok!(u.join()), 0);
        }

        // Case 2: `old_wait_owner == current_thread`.
        {
            stack_pin_init!(let wake_owq = OwnedWaitQueue::init());
            stack_pin_init!(let wait_owq = OwnedWaitQueue::init());
            let wake_ref: &OwnedWaitQueue = &wake_owq;
            let wait_ref: &OwnedWaitQueue = &wait_owq;
            let queues = [wake_ref, wait_ref];

            // SAFETY: Called from a running kernel thread.
            let current_ptr = unsafe { ThreadPtr::current() };
            let w_ctx = WaiterContext::new(wake_ref, None);
            // SAFETY: Waiters are joined before contexts and queues are dropped.
            let w = unwrap_ok!(unsafe { spawn_waiter(&w_ctx, &queues) });
            let u_ctx = WaiterContext::new(wait_ref, Some(current_ptr));
            let u = unwrap_ok!(unsafe { spawn_waiter(&u_ctx, &queues) });
            assert_true!(observe_owner(wait_ref) == Some(current_ptr));

            let mut hooks = DefaultWakeHooks;
            let deadline = Deadline::after_mono(DurationMono::from_millis(10), TimerSlack::none());
            // SAFETY: `w` is alive until joined below.
            let obs = swap_current_thread(
                wake_ref,
                wait_ref,
                Some(unsafe { w.thread().as_ref() }),
                &mut hooks,
                deadline,
            );
            expect_eq!(obs.dequeued, 1);
            expect_true!(obs.validated_new_owner == Some(w.thread()));
            assert_err!(obs.result, Status::TIMED_OUT);
            expect_true!(!owns_any_queue(unsafe { current_ptr.as_ref() }));

            assert_eq!(unwrap_ok!(w.join()), 0);
            let _ = wait_ref.wake_threads(u32::MAX, &mut DefaultWakeHooks);
            assert_eq!(unwrap_ok!(u.join()), 0);
        }
    }

    /// Verifies cycle and exiting rejection of `new_owner` clears `wait_owq`'s `old_wait_owner`.
    #[test]
    fn swap_rejects_cycle_and_exiting_new_owner_with_old_wait_owner() {
        // Case 1: Cycle rejection (`cycle_owner` is blocked in `mid_owq` owned by `current`).
        {
            stack_pin_init!(let wake_owq = OwnedWaitQueue::init());
            stack_pin_init!(let wait_owq = OwnedWaitQueue::init());
            stack_pin_init!(let mid_owq = OwnedWaitQueue::init());
            stack_pin_init!(let hold_owq = OwnedWaitQueue::init());
            let wake_ref: &OwnedWaitQueue = &wake_owq;
            let wait_ref: &OwnedWaitQueue = &wait_owq;
            let mid_ref: &OwnedWaitQueue = &mid_owq;
            let hold_ref: &OwnedWaitQueue = &hold_owq;
            let queues = [wake_ref, wait_ref, mid_ref, hold_ref];

            // SAFETY: Called from a running kernel thread.
            let current_ptr = unsafe { ThreadPtr::current() };
            let old_owner_ctx = WaiterContext::new(hold_ref, None);
            let w_ctx = WaiterContext::new(wake_ref, None);
            let cycle_ctx = WaiterContext::new(mid_ref, Some(current_ptr));
            // SAFETY: All waiters are joined before contexts and queues are dropped.
            let old_owner = unwrap_ok!(unsafe { spawn_waiter(&old_owner_ctx, &queues) });
            let w = unwrap_ok!(unsafe { spawn_waiter(&w_ctx, &queues) });
            let cycle_owner = unwrap_ok!(unsafe { spawn_waiter(&cycle_ctx, &queues) });
            let u_ctx = WaiterContext::new(wait_ref, Some(old_owner.thread()));
            let u = unwrap_ok!(unsafe { spawn_waiter(&u_ctx, &queues) });
            assert_true!(observe_owner(wait_ref) == Some(old_owner.thread()));

            let mut hooks = DefaultWakeHooks;
            let deadline = Deadline::after_mono(DurationMono::from_millis(10), TimerSlack::none());
            // SAFETY: `cycle_owner` is alive until joined below.
            let obs = swap_current_thread(
                wake_ref,
                wait_ref,
                Some(unsafe { cycle_owner.thread().as_ref() }),
                &mut hooks,
                deadline,
            );
            expect_eq!(obs.dequeued, 1);
            expect_true!(obs.validated_new_owner.is_none());
            assert_err!(obs.result, Status::TIMED_OUT);
            expect_true!(observe_owner(wait_ref).is_none());

            assert_eq!(unwrap_ok!(w.join()), 0);
            let _ = wait_ref.wake_threads(u32::MAX, &mut DefaultWakeHooks);
            let _ = mid_ref.wake_threads(u32::MAX, &mut DefaultWakeHooks);
            let _ = hold_ref.wake_threads(u32::MAX, &mut DefaultWakeHooks);
            assert_eq!(unwrap_ok!(u.join()), 0);
            assert_eq!(unwrap_ok!(cycle_owner.join()), 0);
            assert_eq!(unwrap_ok!(old_owner.join()), 0);
        }

        // Case 2: Exiting rejection (`exiting` has `!can_own_wait_queues()`).
        {
            extern "C" fn immediate_exit_entry(_arg: *mut c_void) -> i32 {
                0
            }

            stack_pin_init!(let wake_owq = OwnedWaitQueue::init());
            stack_pin_init!(let wait_owq = OwnedWaitQueue::init());
            stack_pin_init!(let hold_owq = OwnedWaitQueue::init());
            let wake_ref: &OwnedWaitQueue = &wake_owq;
            let wait_ref: &OwnedWaitQueue = &wait_owq;
            let hold_ref: &OwnedWaitQueue = &hold_owq;
            let queues = [wake_ref, wait_ref, hold_ref];

            let old_owner_ctx = WaiterContext::new(hold_ref, None);
            let w_ctx = WaiterContext::new(wake_ref, None);
            // SAFETY: Waiters are joined before contexts and queues are dropped.
            let old_owner = unwrap_ok!(unsafe { spawn_waiter(&old_owner_ctx, &queues) });
            let w = unwrap_ok!(unsafe { spawn_waiter(&w_ctx, &queues) });
            let u_ctx = WaiterContext::new(wait_ref, Some(old_owner.thread()));
            let u = unwrap_ok!(unsafe { spawn_waiter(&u_ctx, &queues) });
            assert_true!(observe_owner(wait_ref) == Some(old_owner.thread()));

            // Spawn a thread that immediately exits; since it is neither joined nor detached,
            // its `Thread` stays valid in `THREAD_DEATH` with `can_own_wait_queues() == false`.
            // SAFETY: `exiting` is joined below before returning.
            let exiting_thread = unwrap_ok!(unsafe {
                thread::spawn(
                    c"owq_rust_exiting".as_ptr(),
                    immediate_exit_entry,
                    core::ptr::null_mut(),
                )
            });
            let exiting = Waiter { thread: exiting_thread, cleanup_queues: &queues, joined: false };
            let exit_deadline = current_mono_time() + WAITER_BLOCK_TIMEOUT;
            loop {
                let can_own = {
                    // SAFETY: `exiting.thread()` stays alive until joined.
                    let exiting_ref = unsafe { exiting.thread().as_ref() };
                    single_chain_lock_guard_owned!(
                        scope,
                        exiting_ref,
                        IRQ_SAVE_OPTION,
                        clt_tag!("owq_rust_test_check_can_own")
                    );
                    scope.proof().can_own_wait_queues()
                };
                if !can_own {
                    break;
                }
                assert_true!(current_mono_time() < exit_deadline);
                thread::r#yield();
            }

            let mut hooks = DefaultWakeHooks;
            let deadline = Deadline::after_mono(DurationMono::from_millis(10), TimerSlack::none());
            // SAFETY: `exiting.thread()` stays alive until joined below.
            let obs = swap_current_thread(
                wake_ref,
                wait_ref,
                Some(unsafe { exiting.thread().as_ref() }),
                &mut hooks,
                deadline,
            );
            expect_eq!(obs.dequeued, 1);
            expect_true!(obs.validated_new_owner.is_none());
            assert_err!(obs.result, Status::TIMED_OUT);
            expect_true!(observe_owner(wait_ref).is_none());

            assert_eq!(unwrap_ok!(w.join()), 0);
            assert_eq!(unwrap_ok!(exiting.join()), 0);
            let _ = wait_ref.wake_threads(u32::MAX, &mut DefaultWakeHooks);
            let _ = hold_ref.wake_threads(u32::MAX, &mut DefaultWakeHooks);
            assert_eq!(unwrap_ok!(u.join()), 0);
            assert_eq!(unwrap_ok!(old_owner.join()), 0);
        }
    }

    /// Verifies `wake_hooks.allow(w) == false` keeps `w` blocked while clearing `wake_owq` owner.
    #[test]
    fn swap_wake_hook_denies_waiter() {
        stack_pin_init!(let wake_owq = OwnedWaitQueue::init());
        stack_pin_init!(let wait_owq = OwnedWaitQueue::init());
        stack_pin_init!(let hold_owq = OwnedWaitQueue::init());
        let wake_ref: &OwnedWaitQueue = &wake_owq;
        let wait_ref: &OwnedWaitQueue = &wait_owq;
        let hold_ref: &OwnedWaitQueue = &hold_owq;
        let queues = [wake_ref, wait_ref, hold_ref];

        let owner_ctx = WaiterContext::new(hold_ref, None);
        // SAFETY: Waiters are joined before contexts and queues are dropped.
        let wake_owner = unwrap_ok!(unsafe { spawn_waiter(&owner_ctx, &queues) });
        let w_ctx = WaiterContext::new(wake_ref, Some(wake_owner.thread()));
        let w = unwrap_ok!(unsafe { spawn_waiter(&w_ctx, &queues) });
        assert_true!(observe_owner(wake_ref) == Some(wake_owner.thread()));

        let mut hooks = CountHook { deny: true, ..CountHook::default() };
        let deadline = Deadline::after_mono(DurationMono::from_millis(10), TimerSlack::none());
        let obs = swap_current_thread(wake_ref, wait_ref, None, &mut hooks, deadline);
        expect_eq!(hooks.allow_count, 1);
        expect_eq!(hooks.wake_count, 0);
        expect_eq!(obs.dequeued, 0);
        assert_err!(obs.result, Status::TIMED_OUT);
        expect_true!(observe_owner(wake_ref).is_none());
        expect_true!(peek_front_waiter(wake_ref) == Some(w.thread()));

        let wake_res = wake_ref.wake_threads(1, &mut DefaultWakeHooks);
        expect_eq!(wake_res.woken, 1);
        let _ = hold_ref.wake_threads(u32::MAX, &mut DefaultWakeHooks);
        assert_eq!(unwrap_ok!(w.join()), 0);
        assert_eq!(unwrap_ok!(wake_owner.join()), 0);
    }
}
