// Copyright 2018 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

/// Lockdep regression tests.
#[cfg(all(ktest, lock_dep_enabled_feature_level = "2"))]
#[unittest::suite(name = "lock_dep_regression_tests")]
mod lock_dep_regression_tests {
    use core::ffi::c_void;
    use core::mem::DropGuard;
    use core::sync::atomic::{AtomicU32, Ordering};

    use kprint::kprintln;
    use pin_init::{pin_init, stack_pin_init};
    use unittest::unwrap_ok;

    use crate::arch_rs::{InterruptDisableGuard, curr_cpu_num};
    use crate::kernel::mp::{self, MpIpiTarget};
    use crate::kernel::scheduler;
    use crate::kernel::thread::{self, DEFAULT_PRIORITY, ThreadPtr};
    use crate::kernel::types::{cpu_mask_t, cpu_num_to_mask, remove_cpu_from_mask};
    use crate::ksync_kernel::TrackedSpinlock;
    use crate::platform_rs::timer::{DurationMono, InstantMono, current_mono_time};

    #[repr(u32)]
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum TestState {
        WaitingForThreadStart = 0,
        WaitingForSecondaryReady = 1,
        SecondaryIsReady = 2,
        ThreadWaitingInLock = 3,
        IpiHasBeenQueued = 4,
    }

    impl TestState {
        fn from_u32(value: u32) -> Self {
            match value {
                0 => Self::WaitingForThreadStart,
                1 => Self::WaitingForSecondaryReady,
                2 => Self::SecondaryIsReady,
                3 => Self::ThreadWaitingInLock,
                4 => Self::IpiHasBeenQueued,
                _ => unreachable!("invalid TestState value: {value}"),
            }
        }
    }

    struct AtomicTestState(AtomicU32);

    impl AtomicTestState {
        const fn new(state: TestState) -> Self {
            Self(AtomicU32::new(state as u32))
        }

        fn load(&self) -> TestState {
            TestState::from_u32(self.0.load(Ordering::SeqCst))
        }

        fn store(&self, state: TestState) {
            self.0.store(state as u32, Ordering::SeqCst);
        }

        fn compare_exchange(
            &self,
            current: TestState,
            new: TestState,
        ) -> Result<TestState, TestState> {
            self.0
                .compare_exchange(current as u32, new as u32, Ordering::SeqCst, Ordering::SeqCst)
                .map(TestState::from_u32)
                .map_err(TestState::from_u32)
        }
    }

    #[ksync::guarded]
    struct TestArgs {
        #[mutex]
        lock: ksync::KMutex<TrackedSpinlock>,
        first_cpu_mask: cpu_mask_t,
        second_cpu_mask: cpu_mask_t,
        state: AtomicTestState,
    }

    const DROP_LOCK_TIMEOUT: DurationMono = DurationMono::from_micros(100);
    const IPI_SETTLE_DELAY: DurationMono = DurationMono::from_micros(10);

    // The test outline, and test states.
    //
    // The overall goal of this test is to engineer the following situation.
    //
    // 1) A thread T is inside of a spinlock X, with interrupts disabled.
    // 2) Before dropping X, an IRQ becomes pending for the CPU which T is running on.
    // 3) T drops the lock and re-enables interrupts, then immediately ends up in an IRQ which also
    //    wants to obtain X.
    //
    // When bug 84827 was still around, what would happen is that T would drop the lock and
    // re-enable interrupts _before_ updating its lockdep bookkeeping to indicate that X was no
    // longer owned by T. When IRQs are re-enabled, and the IRQ handler attempts to obtain X, it
    // thinks that we are still holding X, and it complains.
    //
    // Setting up this situation actually involves a bit of work, and needs to be done very
    // carefully in order to prevent deadlock. Basically, before the test can start, we need to set
    // up a situation where there are two threads running on two different CPUs, each with
    // interrupts disabled. The "primary" CPU should be holding X, and the secondary CPU should post
    // an IPI to the primary which causes the primary CPU to attempt to obtain X as soon as
    // interrupts are re-enabled.
    //
    // The main test is pretty easy. The primary enters the lock and sets a variable indicating it
    // is ready for the test to start, then starts to wait for the secondary to tell it to go. The
    // secondary waits until the primary is ready, then sends it a task via `mp::sync_exec` (which
    // sends an IPI). The task will be run at IRQ time as soon as interrupts are re-enabled, and
    // will cause the primary to bounce through the lock. Finally, the secondary sets the state
    // variable telling the primary to go, and then unwinds.
    //
    // See the notes in the test (below) for details of how we set up the initial situation without
    // accidentally deadlocking (also, see https://fxbug.dev/42070437).
    /// Bug #84827 regression test
    #[test]
    fn bug_84827_regression_test() {
        let online_cpus: cpu_mask_t = mp::get_online_mask();
        if online_cpus.count_ones() < 2 {
            kprintln!("Skipping test, must have at least 2 CPUs online");
            return true;
        }

        // See above for an outline of the overall test. The comments here are meant to describe the
        // deadlock hazard, and how we avoid it.
        //
        // === The Hazard ===
        //
        // On x64, any time we need to update the PTEs to invalidate a TLB entry, we need to make
        // sure that all CPUs in the system take note of the invalidation, and invalidate any
        // entries in their CPU specific caches before the invalidation operation can finish.
        //
        // When this "TLB-shootdown" needs to take place at IRQ time (usually during a page-fault
        // handler), we end up with a CPU with IRQs off which needs to send a task to all other CPUs
        // (via an IPI signal), and then spin (with IRQs off) before it can finish the fault
        // handler.
        //
        // Given the setup of the main test (above), if we have the primary CPU sitting with
        // interrupts off waiting for the secondary to signal it, but the CPU the secondary is
        // running on takes a page fault and ends up waiting for all other CPUs to acknowledge the
        // TLB-shootdown, we end up deadlocking. The secondary CPU can't tell the primary to go
        // because the shootdown is happening. The shootdown cannot finish, because the primary is
        // waiting with interrupts off for the secondary to tell it to go.
        //
        // === Avoiding the Hazard ===
        //
        // What we want is to have both threads ready to start the main test, but with interrupts
        // off ensuring that the test will run to completion even if a page fault happens and a
        // synchronous TLB shootdown needs to take place. Here is the sequence we use.
        //
        // The main test thread starts by picking a CPU and taking on the role of the secondary,
        // setting affinity for and migrating to the CPU it chose (CPU-S). It then creates a thread
        // to become the primary which will (as soon as it starts) set affinity for the primary CPU
        // (CPU-P).
        //
        // The primary now does the following:
        //
        // 1) Enters the lock, disabling interrupts in the process.
        // 2) Sets the state to WaitingForSecondaryReady. Now the secondary can tell that the
        //    primary has started, is running on the proper CPU, has interrupts off, and is ready to
        //    start the test.
        // 3) Now it spin waits for the secondary to declare that it is ready by setting the state
        //    to SecondaryIsReady.
        // 4) If a small amount of time has passed, and the secondary is still not ready, the
        //    primary will back up. Specifically it will:
        // 4.1) CMPX the state variable, expecting WaitingForSecondaryReady, and attempting to
        //      exchange for WaitingForThreadStart.
        // 4.2) If the CMPX succeeds, then it can drop the lock (allowing any pending IRQs to be
        //      processed), re-enter the lock, then goto 2, starting the process over again.
        // 4.3) If the CMPX fails, then the secondary must have made it to the check-in point and
        //      observed that we are also ready. We can simply proceed to #5.
        // 5) The primary is now ready to start the test.
        //
        // Meanwhile, the secondary is doing the following.
        //
        // 1) Start by shutting off interrupts.
        // 2) Attempt to CMPX the state variable, exchanging WaitingForSecondaryReady for
        //    SecondaryIsReady.
        // 2.1) If this succeeds, the test is ready to start and we can proceed to #3.
        // 2.2) If the CMPX fails, it must be because the primary has either not started, or it has
        //      rolled the state back.
        // 2.3) So, we check to see if we have been waiting for a while, and if so, we re-enable
        //      interrupts, allowing IRQs to be processed, then we goto #1 and start again.
        // 2.4) If we have not timed out, we simply goto #2, starting the check again.
        // 3) The main test is now ready to start.
        //
        // Overall, if either thread gets stuck with interrupts off waiting for its partner to show
        // up, it will eventually re-enable interrupts (potentially rolling the state machine back
        // in the process) allowing any TLB shootdowns to finish before starting its cycle again.
        //
        // One final note. We don't _technically_ need to disable interrupts on the secondary CPU.
        // It should be sufficient to simply disable preemption. This, however, assumes that it is
        // not possible for the kernel to ever take any interrupt while preemption is disabled which
        // would require an IPI which synchronizes with the primary CPU.
        //
        // At the time that this comment was written, the only known potential cause of this would
        // have been a page fault taken on x64 from a user-mode process. The kernel should never be
        // taking any page faults in this context. That said, if (someday) this assumption becomes
        // invalid, or if there is _any_ other reason that the secondary CPU might take an interrupt
        // which requires synchronization with the primary, it could cause problems. Since this is
        // not production code, we choose to take the future-proofed option and simply shut
        // interrupts off instead.

        // Determine the cores that this test will use.
        let mut remaining_cpus = online_cpus;
        let first_cpu_mask = cpu_num_to_mask(remove_cpu_from_mask(&mut remaining_cpus));
        let second_cpu_mask = cpu_num_to_mask(remove_cpu_from_mask(&mut remaining_cpus));

        stack_pin_init!(let args = pin_init!(TestArgs {
            lock <- ksync::KMutex::init(),
            first_cpu_mask,
            second_cpu_mask,
            state: AtomicTestState::new(TestState::WaitingForThreadStart),
        }));
        let args: &TestArgs = args.into_ref().get_ref();

        // Migrate to the secondary CPU we have chosen. No matter what happens after this, don't
        // forget to set our affinity mask back to what it was before.
        // SAFETY: Kernel unit tests run after `LK_INIT_LEVEL_THREADING` in normal thread context
        // with no thread lock, scheduler queue lock, or `ChainLockTransaction` held.
        let prev_affinity = unsafe { ThreadPtr::current().set_cpu_affinity(args.second_cpu_mask) };
        let _restore_affinity = DropGuard::new(prev_affinity, |prev_affinity| {
            // SAFETY: Runs on the current test thread before returning, with no thread lock,
            // scheduler queue lock, or `ChainLockTransaction` held.
            let _ = unsafe { ThreadPtr::current().set_cpu_affinity(prev_affinity) };
        });

        /// Primary worker thread entry point.
        ///
        /// # Safety
        ///
        /// `ctx` must point to a valid, pinned `TestArgs` that outlives this thread.
        unsafe extern "C" fn work_thread_entry(ctx: *mut c_void) -> i32 {
            // SAFETY: Guaranteed by the caller (`_cleanup_thread` joins before `args` drops).
            let args = unsafe { &*ctx.cast::<TestArgs>() };

            // Migrate to our chosen cpu.
            // SAFETY: Running in normal thread context after `LK_INIT_LEVEL_THREADING` with no
            // thread lock, scheduler queue lock, or `ChainLockTransaction` held.
            let _ = unsafe { ThreadPtr::current().set_cpu_affinity(args.first_cpu_mask) };

            // Enter the lock (disabling interrupts) and signal that we are waiting for our
            // secondary buddy to join us.
            let mut deadline = current_mono_time() + DROP_LOCK_TIMEOUT;
            {
                ksync::lock!(let mut guard = args.lock_lock());
                args.state.store(TestState::WaitingForSecondaryReady);

                // Spin waiting for the signal from our secondary.
                while args.state.load() != TestState::SecondaryIsReady {
                    // If the deadline has been exceeded, attempt to back up the state machine.
                    if current_mono_time() >= deadline {
                        // Try to exchange WaitingForSecondaryReady for WaitingForThreadStart.
                        match args.state.compare_exchange(
                            TestState::WaitingForSecondaryReady,
                            TestState::WaitingForThreadStart,
                        ) {
                            Ok(_) => {
                                // We succeeded in backing up the state machine. Drop the lock
                                // briefly, and let any pending interrupts take place.
                                guard.as_mut().call_unlocked(libarch::r#yield);
                                debug_assert!(
                                    args.state.load() == TestState::WaitingForThreadStart
                                );

                                // Now advance the state machine back to waiting for secondary,
                                // reset our deadline, and go back to waiting for the secondary to
                                // join us.
                                args.state.store(TestState::WaitingForSecondaryReady);
                                deadline = current_mono_time() + DROP_LOCK_TIMEOUT;
                            }
                            Err(actual) => {
                                // The secondary must have already moved us to SecondaryIsReady.
                                // Break out of our loop so we can start the test.
                                debug_assert!(actual == TestState::SecondaryIsReady);
                                break;
                            }
                        }
                    }
                    libarch::r#yield();
                }

                // Advance to the ThreadWaitingInLock state, signaling to the secondary that the
                // main test has started. Then wait until the secondary tells us that an IPI has
                // been queued so we can drop the lock and conclude the test.
                args.state.store(TestState::ThreadWaitingInLock);
                while args.state.load() != TestState::IpiHasBeenQueued {
                    libarch::r#yield();
                }
            }
            0
        }

        // Start up our work thread. It will migrate to our first chosen core and then signal us
        // via the test args state.
        let work_thread = unwrap_ok!(
            // SAFETY: A null `t` allocates the `Thread`, `work_thread_entry` only accesses `args`
            // via shared reference, blocking is permitted with no active `ChainLockTransaction`,
            // and `_cleanup_thread` joins `work_thread` before `args` is dropped.
            unsafe {
                thread::create_etc(
                    core::ptr::null_mut(),
                    b"bug_84827_test_thread",
                    Some(work_thread_entry),
                    core::ptr::from_ref(args).cast_mut().cast::<c_void>(),
                    &scheduler::BaseProfile::new_fair(DEFAULT_PRIORITY),
                    None,
                )
            },
            "Thread create failed"
        );
        // SAFETY: `work_thread` was just created and has not been resumed, destroyed, or joined
        // yet, and no spinlocks, scheduler queue locks, or `ChainLockTransaction` are held.
        unsafe { work_thread.resume() };

        // Make sure we clean up our thread before `args` is dropped. Installed immediately after
        // `resume()` (both `resume()` and `DropGuard::new()` are infallible, with no fallible
        // operations in between) so `join()` is never called on an unstarted thread, which would
        // deadlock. Abort if joining fails so `args` is never dropped while `work_thread` may
        // still reference it.
        let _cleanup_thread = DropGuard::new(work_thread, |work_thread| {
            // SAFETY: `work_thread` was created and resumed above, `DropGuard` runs once, this
            // thread is not `work_thread`, no `&Thread` or lock is held, and blocking is permitted
            // with no active `ChainLockTransaction`.
            assert!(
                unsafe { work_thread.join(InstantMono::INFINITE) }.is_ok(),
                "joining work_thread failed"
            );
        });

        // Start by turning off interrupts and joining up with our primary buddy.
        {
            let mut irqd = InterruptDisableGuard::new();
            let mut deadline = current_mono_time() + DROP_LOCK_TIMEOUT;

            loop {
                // Try to advance from WaitingForSecondaryReady to SecondaryIsReady. If this
                // succeeds, we can break out of the loop and start the main test.
                if args
                    .state
                    .compare_exchange(
                        TestState::WaitingForSecondaryReady,
                        TestState::SecondaryIsReady,
                    )
                    .is_ok()
                {
                    break;
                }

                // We have exceeded our deadline waiting for our primary. Re-enable interrupts
                // briefly, allowing any pending IRQs to take place. Then shut them off again,
                // reset our deadline, and go back to waiting.
                if current_mono_time() >= deadline {
                    drop(irqd);
                    libarch::r#yield();
                    irqd = InterruptDisableGuard::new();
                    deadline = current_mono_time() + DROP_LOCK_TIMEOUT;
                } else {
                    libarch::r#yield();
                }
            }

            // Wait until we know that our work_thread is in the waiting state.
            while args.state.load() != TestState::ThreadWaitingInLock {
                libarch::r#yield();
            }

            // OK, our work thread is now inside of the test spinlock and spinning, waiting for us
            // to release it by setting the test state variable to IpiHasBeenQueued.
            //
            // We now schedule a small closure to run at IRQ time on both our core, as well as the
            // core the work_thread is on, using `mp::sync_exec`.
            //
            // What should happen here is that the task sent to the work_thread will become pending,
            // but not able to run because the thread we just started is spinning in the spinlock.
            // _After_ this task has been queued and the IPI sent, the local core will run its copy
            // of the task. Note that this is currently a side effect of the behavior of
            // `mp::sync_exec`, but one that we depend on. The order is important here.
            //
            // The local core will spin for just a little bit (to make absolutely sure that the IPI
            // has been registered with the other core) and then release the work thread by changing
            // the state variable.
            //
            // When the work thread eventually drops the lock, the IPI should immediately fire and
            // cause the thread to re-obtain the lock again. If the lockdep bookkeeping has not been
            // cleared at this point in time, it will appear to the lockdep code that our thread is
            // re-entering a lock it is already holding (even though the lock has already been
            // dropped) triggering an OOPS.
            // SAFETY: `MpIpiTarget::Mask` does not require interrupts to be disabled, and the
            // closure only captures `args: &TestArgs`, which is `Sync` and outlives `sync_exec`.
            unsafe {
                mp::sync_exec(
                    MpIpiTarget::Mask,
                    args.first_cpu_mask | args.second_cpu_mask,
                    || {
                        if cpu_num_to_mask(curr_cpu_num()) == args.first_cpu_mask {
                            ksync::lock!(let _guard = args.lock_lock());
                        } else {
                            let spin_deadline = current_mono_time() + IPI_SETTLE_DELAY;
                            while current_mono_time() < spin_deadline {
                                libarch::r#yield();
                            }
                            args.state.store(TestState::IpiHasBeenQueued);
                        }
                    },
                );
            }
        }
    }
}
