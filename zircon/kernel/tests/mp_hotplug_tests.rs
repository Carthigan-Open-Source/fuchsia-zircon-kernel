// Copyright 2018 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

/// Tests for unplugging and hotplugging cores
#[cfg(ktest)]
#[unittest::suite(name = "hotplug")]
mod mp_hotplug_tests {
    use core::cell::Cell;
    use core::ffi::c_void;
    use core::marker::{PhantomData, PhantomPinned};
    use core::ptr::NonNull;
    use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering};

    use kprint::kprintln;
    use pin_init::{pin_data, pin_init, pin_init_array_from_fn, stack_pin_init};
    use unittest::{
        assert_eq, assert_false, assert_ok, expect_eq, expect_ge, expect_gt, expect_ne,
        expect_true, unwrap_ok, unwrap_some,
    };
    use zx_status::Status;
    use zx_types::{ZX_OK, ZX_TIME_INFINITE};

    use crate::arch_rs::{InterruptDisableGuard, curr_cpu_num};
    use crate::kconcurrent::{
        ChainLockProof, ChainLockTransaction, ChainLocked, IRQ_SAVE_OPTION, clt_tag,
        single_chain_lock_guard_owned,
    };
    use crate::kernel::deadline::{Deadline, TimerSlack};
    use crate::kernel::dpc::{Dpc, DpcRunner, QueueType};
    use crate::kernel::event::{AutounsignalEvent, Event};
    use crate::kernel::mp::{
        self, CPU_MASK_ALL, INVALID_CPU, MpIpiTarget, SMP_MAX_CPUS, cpu_mask_t, cpu_num_t,
        cpu_num_to_mask,
    };
    use crate::kernel::scheduler;
    use crate::kernel::scheduler_state::{HIGHEST_PRIORITY, LOWEST_PRIORITY, ThreadStateKind};
    use crate::kernel::thread::{
        self, DEFAULT_PRIORITY, LOW_PRIORITY, MigrateFn, MigrateStage, Thread, ThreadPtr,
        create_with_priority, migrate_to_cpu, sleep_relative,
    };
    use crate::kernel::types::{BOOT_CPU_ID, highest_cpu_set, lowest_cpu_set};
    use crate::pdev_power::PowerCpuState;
    use crate::platform_rs::power::platform_get_cpu_state;
    use crate::platform_rs::timer::{DurationMono, InstantMono, current_mono_time};

    mod send_const_ptr {
        use core::ptr::NonNull;

        /// `Send` wrapper for shared non-null, aligned pointers captured by `'static` `MigrateFn`
        /// closures.
        pub struct SendConstPtr<T> {
            // Safety invariant: properly aligned for `T` and derived from a valid `&T` with
            // shared-read provenance.
            ptr: NonNull<T>,
        }

        impl<T> Clone for SendConstPtr<T> {
            fn clone(&self) -> Self {
                *self
            }
        }

        impl<T> Copy for SendConstPtr<T> {}

        impl<T> SendConstPtr<T> {
            /// Wraps `r` as a `SendConstPtr<T>`, preserving its non-null and alignment guarantees.
            pub const fn from_ref(r: &T) -> Self {
                Self { ptr: NonNull::from_ref(r) }
            }

            /// Returns a shared reference to the pointee.
            ///
            /// # Safety
            ///
            /// The caller must ensure that from the `from_ref` call through the end of `'a`, the
            /// pointed-to `T` remains valid and initialized in the same allocation and is neither
            /// mutably borrowed (`&mut T`) nor mutated outside `UnsafeCell`.
            #[inline]
            pub unsafe fn as_ref<'a>(self) -> &'a T {
                // SAFETY: By `SendConstPtr`'s field invariant (`from_ref`), `self.ptr` is properly
                // aligned for `T`.
                unsafe {
                    core::hint::assert_unchecked(self.ptr.as_ptr().cast_const().is_aligned());
                }
                // SAFETY: `self.ptr` is non-null and aligned per `from_ref`'s field invariant;
                // validity, initialization, and absence of mutable aliasing or non-`UnsafeCell`
                // mutation from `from_ref` through `'a` are guaranteed by the caller.
                unsafe { self.ptr.as_ref() }
            }
        }

        // SAFETY: `SendConstPtr` encapsulates `ptr` (constructible only from `&T` via `from_ref`)
        // and only exposes `as_ref<'a>(self) -> &'a T` (which cannot mutate `T` and requires its
        // own `unsafe` liveness and aliasing proof), and `T: Sync` ensures shared `&T` access
        // across threads is sound.
        unsafe impl<T: Sync> Send for SendConstPtr<T> {}
    }

    use send_const_ptr::SendConstPtr;

    /// "Unplug" online secondary (non-BOOT) cores
    fn unplug_all_cores() -> Result<(), Status> {
        let cpumask: cpu_mask_t = mp::get_online_mask() & !cpu_num_to_mask(BOOT_CPU_ID);
        mp::unplug_cpu_mask(cpumask, ZX_TIME_INFINITE)
    }

    fn hotplug_core(i: cpu_num_t) -> Result<(), Status> {
        let cpumask: cpu_mask_t = cpu_num_to_mask(i);
        mp::hotplug_cpu_mask(cpumask)
    }

    fn get_num_cpus_online() -> u32 {
        let mut count = 0;
        let mut online: cpu_mask_t = mp::get_online_mask();
        while online != 0 {
            online >>= 1;
            count += 1;
        }
        count
    }

    fn wait_for_cpu_offline(i: cpu_num_t) -> Result<(), Status> {
        let mut print_time: InstantMono = current_mono_time() + DurationMono::from_seconds(5);
        loop {
            match platform_get_cpu_state(i) {
                Err(err) => {
                    if err == Status::NOT_SUPPORTED {
                        // x86 does not implement platform_get_cpu_state, so return OK if the call
                        // returns `Status::NOT_SUPPORTED`.
                        return Ok(());
                    }
                    return Err(err);
                }
                Ok(PowerCpuState::Off | PowerCpuState::Stopped) => {
                    return Ok(());
                }
                Ok(_) => {}
            }
            if current_mono_time() > print_time {
                print_time = current_mono_time() + DurationMono::from_seconds(5);
                kprintln!("Still waiting for CPU {i} to go offline, waiting 5 more seconds");
            }
            let _ = sleep_relative(DurationMono::from_micros(200));
        }
    }

    fn wait_for_cpu_active(i: cpu_num_t) {
        let mut print_time: InstantMono = current_mono_time() + DurationMono::from_seconds(5);
        loop {
            if scheduler::peek_is_active(i) {
                return;
            }
            if current_mono_time() > print_time {
                print_time = current_mono_time() + DurationMono::from_seconds(5);
                kprintln!("Still waiting for CPU {i} to become active, waiting 5 more seconds");
            }
            let _ = sleep_relative(DurationMono::from_micros(200));
        }
    }

    /// Wait until `i`'s `DpcRunner` is running, by queuing a `Dpc` on each of `i`'s `Dpc` queues
    /// and waiting for them to execute.
    ///
    /// A hotplugged core becomes active (see `wait_for_cpu_active`) before it has created its `Dpc`
    /// threads, and a core must not be unplugged before then (`mp::unplug_cpu_mask` shuts down its
    /// `Dpc` threads). The general queue's thread is created (and may start executing `Dpc`s)
    /// before the low latency queue's thread, so both queues must be checked.
    ///
    /// # Safety
    ///
    /// The caller must ensure that this function is called after `LK_INIT_LEVEL_THREADING` from a
    /// normal thread context where blocking is permitted (with interrupts enabled and no spinlocks
    /// held), and without holding `Thread::get_list_lock()`, any scheduler queue lock, or an active
    /// `ChainLockTransaction`.
    unsafe fn wait_for_cpu_dpc_runner(i: cpu_num_t) -> Result<(), Status> {
        extern "C" fn entry(_arg: *mut c_void) -> i32 {
            extern "C" fn signal_event(dpc: &Dpc) {
                let event_ptr = dpc.arg::<Event>().unwrap().as_ptr();
                // SAFETY: `event_ptr` points to the stack-pinned `event` in `entry`, which stays
                // live until `wait_infinite` returns after `signal_worker` releases `wait.lock()`,
                // and no `ChainLockTransaction` is active in DPC context.
                unsafe { Event::signal_worker(event_ptr, Ok(()), None) };
            }

            const QUEUE_TYPES: [QueueType; 2] = [QueueType::General, QueueType::LowLatency];
            for queue_type in QUEUE_TYPES {
                stack_pin_init!(let event = Event::init_unsignaled());
                let event_ref: &Event = event.as_ref().get_ref();
                let dpc = Dpc::new(signal_event, Some(NonNull::from(event_ref)));
                // SAFETY: `dpc` and `event` remain valid and unmoved on this thread's stack until
                // the DPC is dequeued and `event_ref.wait_infinite()` returns below;
                // `signal_event` only signals `event`.
                let status = unsafe { DpcRunner::enqueue(&dpc, queue_type) };
                if let Err(err) = status {
                    return err.into_raw();
                }
                // Wait non-interruptibly, since `dpc` and `event` live on this thread's stack.
                let _ = event_ref.wait_infinite();
            }
            ZX_OK
        }

        // SAFETY: `c"wait-for-dpc-runner"` is a valid NUL-terminated C string, `entry` is a valid
        // start routine that ignores its argument, and the caller guarantees blocking is permitted
        // with no active `ChainLockTransaction`; the thread is joined before returning.
        let t = unsafe {
            thread::create(c"wait-for-dpc-runner".as_ptr(), entry, core::ptr::null_mut())
        }?;
        // SAFETY: `t` was just created and has not been resumed, destroyed, or joined yet, and the
        // caller guarantees normal thread context with no spinlocks, scheduler queue locks, or
        // active `ChainLockTransaction` held.
        unsafe {
            let _ = t.set_cpu_affinity(cpu_num_to_mask(i));
            t.resume();
        }
        // SAFETY: `t` was created and resumed above, has not been joined or detached, this thread
        // is not `t`, no `&Thread` or lock is held, and the caller guarantees
        // `LK_INIT_LEVEL_THREADING` has completed and blocking is permitted with no active
        // `ChainLockTransaction`.
        let retcode = unsafe { t.join(InstantMono::INFINITE) }?;
        Status::ok(retcode)
    }

    // Unplug all cores (except for Boot core), then hotplug
    // the cores one by one and make sure that we can schedule
    // tasks on that core.
    /// test unplug and hotplug cores one by one
    #[test]
    fn mp_hotplug_test() {
        // TODO(https://fxbug.dev/42086046): Re-enable test on RISC-V.
        if cfg!(target_arch = "riscv64") {
            kprintln!("skipping test mp_hotplug, hotplug only supported on x64 and arm64");
            return true;
        }

        let num_cores: u32 = get_num_cpus_online();
        if num_cores < 2 {
            kprintln!("skipping test mp_hotplug, not enough online cpus");
            return true;
        }
        // SAFETY: `BOOT_CPU_ID` is online and active, and the test runs in normal thread context
        // where blocking/rescheduling is allowed with no spinlocks or active `ChainLockTransaction`
        // held.
        unsafe { migrate_to_cpu(BOOT_CPU_ID) };
        // "Unplug" online secondary (non-BOOT) cores
        assert_ok!(unplug_all_cores(), "unplugging all cores failed");
        for i in 0..num_cores {
            if i == BOOT_CPU_ID {
                continue;
            }
            // Wait until this core is fully offline.
            assert_ok!(wait_for_cpu_offline(i), "waiting for core to go offline failed");
            // Hotplug this core.
            assert_ok!(hotplug_core(i), "hotplugging core failed");
            // Wait until the core is active.
            wait_for_cpu_active(i);
            // Unplug shuts down DPC threads, which start after the core becomes active.
            assert_ok!(
                // SAFETY: Runs after `LK_INIT_LEVEL_THREADING` in normal thread context where
                // blocking is permitted with interrupts enabled and no spinlocks, thread list lock,
                // scheduler queue locks, or active `ChainLockTransaction` held.
                unsafe { wait_for_cpu_dpc_runner(i) },
                "waiting for core's dpc runner failed"
            );
            // Create a thread, affine it to the core just hotplugged
            // and make sure the thread does get scheduled there.
            let mut running_core: cpu_num_t = INVALID_CPU;
            extern "C" fn resume_cpu_test_thread(arg: *mut c_void) -> i32 {
                // SAFETY: `arg` is non-null, properly aligned for `cpu_num_t`, and points to
                // `running_core` on `mp_hotplug_test`'s stack, which is accessed exclusively by
                // this thread before `mp_hotplug_test` joins it prior to reading `running_core` or
                // letting it go out of scope.
                unsafe {
                    *arg.cast::<cpu_num_t>() = curr_cpu_num();
                }
                0
            }
            let nt = unwrap_ok!(
                // SAFETY: `c"resume-test-thread"` is a valid NUL-terminated C string,
                // `resume_cpu_test_thread` writes `running_core` once before exiting, blocking is
                // permitted, no `ChainLockTransaction` is active, and `nt` is joined below before
                // `running_core` goes out of scope.
                unsafe {
                    thread::create(
                        c"resume-test-thread".as_ptr(),
                        resume_cpu_test_thread,
                        (&raw mut running_core).cast::<c_void>(),
                    )
                },
                "Thread create failed"
            );
            let migrate_fn = MigrateFn::new(|_: &Thread, _: MigrateStage| {});
            // SAFETY: `thread_lists_init` has completed; `nt` was just created and has not been
            // resumed, erased, destroyed, or joined yet; and no locks, spinlocks, scheduler queue
            // locks, or `ChainLockTransaction` are held.
            unsafe {
                let _ = nt.set_cpu_affinity(cpu_num_to_mask(i));
                nt.set_migrate_fn(Some(migrate_fn));
                nt.resume();
            }
            assert_ok!(
                // SAFETY: `nt` was created and resumed above, has not been joined or detached, this
                // thread is not `nt`, no `&Thread` or lock is held, and blocking is permitted with
                // no active `ChainLockTransaction`.
                unsafe { nt.join(InstantMono::INFINITE) }.map(drop),
                "thread join failed"
            );
            assert_eq!(i, running_core, "Thread not running on hotplugged core");
        }
    }

    // Repeatedly unplug and hotplug a core while another thread repeatedly calls `mp::sync_exec`
    // targeting it, and make sure that every `mp::sync_exec` call returns.
    //
    // A task may be queued for the core after it has disabled interrupts to go offline, in which
    // case the task is drained when the core is marked offline rather than executed. Otherwise,
    // the task is executed by the core before it goes offline. Either way, `mp::sync_exec` must not
    // wait indefinitely for the core, and must not return while its task is still queued (which
    // `mp::sync_exec` checks with a `debug_assert!`).
    /// test mp_sync_exec while unplugging and hotplugging a core
    #[test]
    fn mp_hotplug_sync_exec_test() {
        // TODO(https://fxbug.dev/42086046): Re-enable test on RISC-V.
        if cfg!(target_arch = "riscv64") {
            kprintln!(
                "skipping test mp_hotplug_sync_exec, hotplug only supported on x64 and arm64"
            );
            return true;
        }

        let online_secondaries: cpu_mask_t = mp::get_online_mask() & !cpu_num_to_mask(BOOT_CPU_ID);
        if online_secondaries == 0 {
            kprintln!("skipping test mp_hotplug_sync_exec, not enough online cpus");
            return true;
        }
        let target_cpu: cpu_num_t = highest_cpu_set(online_secondaries);

        // SAFETY: Kernel unit tests run after `LK_INIT_LEVEL_THREADING` in normal thread context
        // with no thread lock, scheduler queue lock, or `ChainLockTransaction` held.
        let previous_affinity =
            unsafe { ThreadPtr::current().set_cpu_affinity(cpu_num_to_mask(BOOT_CPU_ID)) };
        let _restore_affinity = zr::defer(move || {
            // SAFETY: Runs after `LK_INIT_LEVEL_THREADING` on the current test thread before
            // returning, with no thread lock, scheduler queue lock, or `ChainLockTransaction` held.
            let _ = unsafe { ThreadPtr::current().set_cpu_affinity(previous_affinity) };
        });

        // If an assertion below fails while `target_cpu` is unplugged, hotplug it again so that
        // subsequent tests run with the same set of cores.
        let _restore_target_cpu = zr::defer(move || {
            if !mp::is_cpu_online(target_cpu) {
                let status = hotplug_core(target_cpu);
                assert!(
                    status.is_ok(),
                    "hotplugging core {} failed: {}",
                    target_cpu,
                    Status::result_into_raw(status),
                );
                wait_for_cpu_active(target_cpu);
                // Unplug shuts down DPC threads, which start after the core becomes active.
                // SAFETY: `_restore_target_cpu` runs at test exit after `LK_INIT_LEVEL_THREADING`
                // in normal thread context where blocking is permitted with interrupts enabled and
                // no spinlocks, thread list lock, scheduler queue locks, or active
                // `ChainLockTransaction` held.
                let dpc_status = unsafe { wait_for_cpu_dpc_runner(target_cpu) };
                assert!(
                    dpc_status.is_ok(),
                    "waiting for core {}'s dpc runner failed: {}",
                    target_cpu,
                    Status::result_into_raw(dpc_status),
                );
            }
        });

        /// `stop` is a monotonic cancellation flag and `calls` is mutated only by `sender` and read
        /// on the main thread after `sender.join()`.
        struct State {
            target_cpu: cpu_num_t,
            stop: AtomicBool,
            calls: AtomicU64,
        }
        let state = State { target_cpu, stop: AtomicBool::new(false), calls: AtomicU64::new(0) };

        extern "C" fn sender_entry(arg: *mut c_void) -> i32 {
            // SAFETY: `arg` points to `state` on `mp_hotplug_sync_exec_test`'s stack, which
            // joins `sender` via `stop_sender` before `state` goes out of scope.
            let s = unsafe { &*arg.cast::<State>() };
            while !s.stop.load(Ordering::Relaxed) {
                // Alternate between targeting just the core being unplugged and hotplugged, and
                // all other cores.
                let calls = s.calls.load(Ordering::Relaxed);
                if calls.is_multiple_of(2) {
                    // SAFETY: `MpIpiTarget::Mask` does not require interrupts to be disabled.
                    unsafe {
                        mp::sync_exec(MpIpiTarget::Mask, cpu_num_to_mask(s.target_cpu), || {});
                    }
                } else {
                    // Targeting all but the local core requires interrupts to be disabled.
                    let _irqd = InterruptDisableGuard::new();
                    // SAFETY: Interrupts are disabled by `_irqd` as required for `AllButLocal`.
                    unsafe {
                        mp::sync_exec(MpIpiTarget::AllButLocal, 0, || {});
                    }
                }
                s.calls.store(calls + 1, Ordering::Relaxed);
                // While the target core is offline, every other call returns immediately, so yield
                // to avoid monopolizing this core.
                thread::r#yield();
            }
            0
        }

        // The sender may run on any online core other than the one being unplugged and hotplugged.
        let state_ptr: *mut c_void = core::ptr::from_ref(&state).cast_mut().cast();
        let sender = unwrap_ok!(
            // SAFETY: `c"mp-hotplug-sync-exec-sender"` is a valid NUL-terminated C string,
            // `sender_entry` only accesses `state` via shared reference, blocking is permitted, no
            // `ChainLockTransaction` is active, and `stop_sender` joins `sender` before `state` is
            // dropped.
            unsafe {
                thread::create(c"mp-hotplug-sync-exec-sender".as_ptr(), sender_entry, state_ptr)
            },
            "Thread create failed"
        );
        // SAFETY: `sender` was just created and has not been resumed, destroyed, or joined yet, and
        // no spinlocks, scheduler queue locks, or `ChainLockTransaction` are held.
        unsafe {
            let _ = sender.set_cpu_affinity(mp::get_online_mask() & !cpu_num_to_mask(target_cpu));
            sender.resume();
        }

        // Stop the sender, and wait for it to finish, before `state` goes out of scope, even if an
        // assertion below fails. If any `mp::sync_exec` call fails to return, the sender never
        // observes `stop`, and this test hangs.
        let mut stop_sender = zr::defer(|| {
            state.stop.store(true, Ordering::Relaxed);
            // SAFETY: `sender` was created and resumed above, `stop_sender` runs at most once,
            // this thread is not `sender`, no `&Thread` or lock is held, and blocking is permitted
            // with no active `ChainLockTransaction`.
            let _ = unsafe { sender.join(InstantMono::INFINITE) };
        });

        const ITERATIONS: i32 = 20;
        for _ in 0..ITERATIONS {
            assert_ok!(
                mp::unplug_cpu_mask(cpu_num_to_mask(target_cpu), ZX_TIME_INFINITE),
                "unplugging core failed"
            );
            assert_ok!(wait_for_cpu_offline(target_cpu), "waiting for core to go offline failed");
            assert_ok!(hotplug_core(target_cpu), "hotplugging core failed");
            wait_for_cpu_active(target_cpu);
            // Unplug shuts down DPC threads, which start after the core becomes active.
            assert_ok!(
                // SAFETY: Runs after `LK_INIT_LEVEL_THREADING` in normal thread context where
                // blocking is permitted with interrupts enabled and no spinlocks, thread list
                // lock, scheduler queue locks, or active `ChainLockTransaction` held.
                unsafe { wait_for_cpu_dpc_runner(target_cpu) },
                "waiting for core's dpc runner failed"
            );
        }

        stop_sender.call();
        expect_gt!(state.calls.load(Ordering::Relaxed), 0u64);
    }

    /// Polls until `thread` enters `expected_state`.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `thread` points to a valid, live [`Thread`] that is not joined
    /// or destroyed while this function runs, and that this function is called from normal thread
    /// context where blocking is permitted with no locks or `ChainLockTransaction` held.
    unsafe fn wait_for_thread_state(thread: ThreadPtr, expected_state: ThreadStateKind) {
        let mut print_time: InstantMono = current_mono_time() + DurationMono::from_seconds(5);
        loop {
            {
                // SAFETY: Caller guarantees `thread` remains live across this function, and
                // `thread_ref` is scoped inside this lock block and dropped before
                // `sleep_relative`.
                let thread_ref = unsafe { thread.as_ref() };
                single_chain_lock_guard_owned!(
                    guard,
                    thread_ref,
                    IRQ_SAVE_OPTION,
                    clt_tag!("mp_hotplug_wait_for_thread_state")
                );
                if guard.proof().state() == expected_state {
                    return;
                }
            }
            if current_mono_time() > print_time {
                print_time = current_mono_time() + DurationMono::from_seconds(5);
                kprintln!(
                    "Still waiting for thread to enter state {}, waiting 5 more seconds",
                    expected_state as i32
                );
            }
            let _ = sleep_relative(DurationMono::from_micros(100));
        }
    }

    // Regression test for https://fxbug.dev/578020457:
    // Verify that threads hard-pinned to a single secondary CPU can be woken (both from an
    // `OwnedWaitQueue` via `KMutex` release and from a `WaitQueue` via `Event::signal`) while their
    // pinned CPU is offline or remain `ThreadStateKind::Ready` across unplug (running
    // `MigrateStage::Save` before power-off), stay queued on that inactive CPU's scheduler without
    // panicking or dereferencing `INVALID_CPU`, and execute on that CPU once it is hotplugged back
    // online.
    /// test unblocking pinned threads while their core is offline
    #[test]
    fn mp_hotplug_unblock_pinned_while_offline_test() {
        // TODO(https://fxbug.dev/42086046): Re-enable test on RISC-V.
        if cfg!(target_arch = "riscv64") {
            kprintln!(
                "skipping test mp_hotplug_unblock_pinned_while_offline, hotplug only supported on \
                 x64 and arm64"
            );
            return true;
        }

        let online_secondaries: cpu_mask_t = mp::get_online_mask() & !cpu_num_to_mask(BOOT_CPU_ID);
        if online_secondaries == 0 {
            kprintln!(
                "skipping test mp_hotplug_unblock_pinned_while_offline, not enough online cpus"
            );
            return true;
        }
        let target_cpu: cpu_num_t = highest_cpu_set(online_secondaries);

        // SAFETY: Kernel unit tests run after `LK_INIT_LEVEL_THREADING` in normal thread context
        // with no thread lock, scheduler queue lock, or `ChainLockTransaction` held.
        let previous_affinity =
            unsafe { ThreadPtr::current().set_cpu_affinity(cpu_num_to_mask(BOOT_CPU_ID)) };
        let _restore_affinity = zr::defer(move || {
            // SAFETY: Runs after `LK_INIT_LEVEL_THREADING` on the current test thread before
            // returning, with no thread lock, scheduler queue lock, or `ChainLockTransaction` held.
            let _ = unsafe { ThreadPtr::current().set_cpu_affinity(previous_affinity) };
        });

        /// Relaxed atomic loads/stores on `State` are synchronized by `Event::wait_infinite()`,
        /// `wait_for_thread_state()` / `wait_for_cpu_offline()` lock acquisitions, and
        /// `ThreadPtr::join()`. Heap-allocate `State` to keep this function's kernel stack frame
        /// small.
        #[ksync::guarded]
        #[pin_data]
        struct State {
            #[mutex]
            lock: ksync::KMutex<crate::ksync_kernel::TrackedMutex>,
            #[pin]
            holder_locked_event: Event,
            #[pin]
            release_lock_event: Event,
            #[pin]
            holder_released_event: Event,
            #[pin]
            wake_event: Event,
            #[pin]
            ready_pinned_started_event: Event,
            observe_post_hotplug_cpu: AtomicBool,
            stop_ready_pinned: AtomicBool,
            mutex_waiter_before_cpu: AtomicU32,
            mutex_waiter_after_cpu: AtomicU32,
            event_waiter_before_cpu: AtomicU32,
            event_waiter_after_cpu: AtomicU32,
            ready_pinned_before_cpu: AtomicU32,
            ready_pinned_after_cpu: AtomicU32,
            migrate_save_calls: AtomicU32,
            migrate_restore_calls: AtomicU32,
            ready_migrate_save_calls: AtomicU32,
            ready_migrate_restore_calls: AtomicU32,
        }

        let state = unwrap_ok!(
            kalloc::Box::try_pin_init(pin_init!(State {
                lock <- ksync::KMutex::init(),
                holder_locked_event <- Event::init_unsignaled(),
                release_lock_event <- Event::init_unsignaled(),
                holder_released_event <- Event::init_unsignaled(),
                wake_event <- Event::init_unsignaled(),
                ready_pinned_started_event <- Event::init_unsignaled(),
                observe_post_hotplug_cpu: AtomicBool::new(false),
                stop_ready_pinned: AtomicBool::new(false),
                mutex_waiter_before_cpu: AtomicU32::new(INVALID_CPU),
                mutex_waiter_after_cpu: AtomicU32::new(INVALID_CPU),
                event_waiter_before_cpu: AtomicU32::new(INVALID_CPU),
                event_waiter_after_cpu: AtomicU32::new(INVALID_CPU),
                ready_pinned_before_cpu: AtomicU32::new(INVALID_CPU),
                ready_pinned_after_cpu: AtomicU32::new(INVALID_CPU),
                migrate_save_calls: AtomicU32::new(0),
                migrate_restore_calls: AtomicU32::new(0),
                ready_migrate_save_calls: AtomicU32::new(0),
                ready_migrate_restore_calls: AtomicU32::new(0),
            })),
            "failed to allocate test state"
        );
        let state_ref: &State = state.as_ref().get_ref();
        let state_ptr: *mut c_void = core::ptr::from_ref(state_ref).cast_mut().cast();
        let state_const = SendConstPtr::from_ref(state_ref);

        let mutex_holder: Cell<Option<ThreadPtr>> = Cell::new(None);
        let mutex_waiter: Cell<Option<ThreadPtr>> = Cell::new(None);
        let event_waiter: Cell<Option<ThreadPtr>> = Cell::new(None);
        let ready_pinned: Cell<Option<ThreadPtr>> = Cell::new(None);

        let _cleanup_threads = zr::defer(|| {
            state_ref.stop_ready_pinned.store(true, Ordering::Relaxed);
            state_ref.release_lock_event.signal();
            state_ref.wake_event.signal();
            if let Some(t) = mutex_holder.take() {
                // SAFETY: `t` was created and resumed below, `take()` ensures it is joined at most
                // once, this thread is not `t`, no `&Thread` or lock is held, and blocking is
                // permitted with no active `ChainLockTransaction`.
                let _ = unsafe { t.join(InstantMono::INFINITE) };
            }
            if let Some(t) = mutex_waiter.take() {
                // SAFETY: `t` was created and resumed below, `take()` ensures it is joined at most
                // once, this thread is not `t`, no `&Thread` or lock is held, and blocking is
                // permitted with no active `ChainLockTransaction`.
                let _ = unsafe { t.join(InstantMono::INFINITE) };
            }
            if let Some(t) = event_waiter.take() {
                // SAFETY: `t` was created and resumed below, `take()` ensures it is joined at most
                // once, this thread is not `t`, no `&Thread` or lock is held, and blocking is
                // permitted with no active `ChainLockTransaction`.
                let _ = unsafe { t.join(InstantMono::INFINITE) };
            }
            if let Some(t) = ready_pinned.take() {
                // SAFETY: `t` was created and resumed below, `take()` ensures it is joined at most
                // once, this thread is not `t`, no `&Thread` or lock is held, and blocking is
                // permitted with no active `ChainLockTransaction`.
                let _ = unsafe { t.join(InstantMono::INFINITE) };
            }
        });

        // Declared after `_cleanup_threads` so `target_cpu` is brought back online first during
        // unwinding, allowing any threads pinned to `target_cpu` to run and exit when
        // `_cleanup_threads` joins them.
        let _restore_target_cpu = zr::defer(move || {
            if !mp::is_cpu_online(target_cpu) {
                let status = hotplug_core(target_cpu);
                assert!(
                    status.is_ok(),
                    "hotplugging core {} failed: {}",
                    target_cpu,
                    Status::result_into_raw(status),
                );
                wait_for_cpu_active(target_cpu);
                // Unplug shuts down DPC threads, which start after the core becomes active.
                // SAFETY: `_restore_target_cpu` runs at test exit after `LK_INIT_LEVEL_THREADING`
                // in normal thread context where blocking is permitted with interrupts enabled and
                // no spinlocks, thread list lock, scheduler queue locks, or active
                // `ChainLockTransaction` held.
                let dpc_status = unsafe { wait_for_cpu_dpc_runner(target_cpu) };
                assert!(
                    dpc_status.is_ok(),
                    "waiting for core {}'s dpc runner failed: {}",
                    target_cpu,
                    Status::result_into_raw(dpc_status),
                );
            }
        });

        extern "C" fn mutex_holder_entry(arg: *mut c_void) -> i32 {
            // SAFETY: `arg` points to `state`, which outlives all worker threads via
            // `_cleanup_threads`.
            let s = unsafe { &*arg.cast::<State>() };
            {
                ksync::lock!(let _guard = s.lock_lock());
                s.holder_locked_event.signal();
                let _ = s.release_lock_event.wait_infinite();
            }
            s.holder_released_event.signal();
            0
        }

        let holder = unwrap_ok!(
            // SAFETY: `c"pinned-offline-mutex-holder"` is a valid NUL-terminated C string,
            // `mutex_holder_entry` only accesses `state` via shared reference, blocking is
            // permitted, no `ChainLockTransaction` is active, and `_cleanup_threads` joins the
            // thread before `state` is dropped.
            unsafe {
                thread::create(
                    c"pinned-offline-mutex-holder".as_ptr(),
                    mutex_holder_entry,
                    state_ptr,
                )
            },
            "mutex_holder create failed"
        );
        // SAFETY: `holder` was just created and has not been resumed, destroyed, or joined yet, and
        // no spinlocks, scheduler queue locks, or `ChainLockTransaction` are held.
        unsafe {
            let _ = holder.set_cpu_affinity(cpu_num_to_mask(BOOT_CPU_ID));
            holder.resume();
        }
        mutex_holder.set(Some(holder));
        assert_ok!(
            state_ref.holder_locked_event.wait_infinite(),
            "waiting for holder_locked_event failed"
        );

        extern "C" fn mutex_waiter_entry(arg: *mut c_void) -> i32 {
            // SAFETY: `arg` points to `state`, which outlives all worker threads via
            // `_cleanup_threads`.
            let s = unsafe { &*arg.cast::<State>() };
            s.mutex_waiter_before_cpu.store(curr_cpu_num(), Ordering::Relaxed);
            ksync::lock!(let _guard = s.lock_lock());
            s.mutex_waiter_after_cpu.store(curr_cpu_num(), Ordering::Relaxed);
            0
        }

        let mutex_waiter_thread = unwrap_ok!(
            // SAFETY: `c"pinned-offline-mutex-waiter"` is a valid NUL-terminated C string,
            // `mutex_waiter_entry` only accesses `state` via shared reference, blocking is
            // permitted, no `ChainLockTransaction` is active, and `_cleanup_threads` joins the
            // thread before `state` is dropped.
            unsafe {
                thread::create(
                    c"pinned-offline-mutex-waiter".as_ptr(),
                    mutex_waiter_entry,
                    state_ptr,
                )
            },
            "mutex_waiter create failed"
        );
        // SAFETY: `mutex_waiter_thread` was just created and has not been resumed, destroyed, or
        // joined yet, and no spinlocks, scheduler queue locks, or `ChainLockTransaction` are held.
        unsafe {
            let _ = mutex_waiter_thread.set_cpu_affinity(cpu_num_to_mask(target_cpu));
            mutex_waiter_thread.resume();
        }
        mutex_waiter.set(Some(mutex_waiter_thread));

        extern "C" fn event_waiter_entry(arg: *mut c_void) -> i32 {
            // SAFETY: `arg` points to `state`, which outlives all worker threads via
            // `_cleanup_threads`.
            let s = unsafe { &*arg.cast::<State>() };
            s.event_waiter_before_cpu.store(curr_cpu_num(), Ordering::Relaxed);
            let _ = s.wake_event.wait_infinite();
            s.event_waiter_after_cpu.store(curr_cpu_num(), Ordering::Relaxed);
            0
        }

        let event_waiter_thread = unwrap_ok!(
            // SAFETY: `c"pinned-offline-event-waiter"` is a valid NUL-terminated C string,
            // `event_waiter_entry` only accesses `state` via shared reference, blocking is
            // permitted, no `ChainLockTransaction` is active, and `_cleanup_threads` joins the
            // thread before `state` is dropped.
            unsafe {
                thread::create(
                    c"pinned-offline-event-waiter".as_ptr(),
                    event_waiter_entry,
                    state_ptr,
                )
            },
            "event_waiter create failed"
        );
        let event_waiter_migrate_fn = MigrateFn::new(move |_t: &Thread, stage: MigrateStage| {
            // SAFETY: `state` (`Pin<Box<State>>`) remains valid and initialized in the same
            // allocation, and is never mutably borrowed or mutated outside `UnsafeCell`
            // (`Atomic*`/`Event`/`KMutex`), until `event_waiter_thread` is joined before `state` is
            // dropped.
            let s = unsafe { state_const.as_ref() };
            if stage == MigrateStage::Save {
                s.migrate_save_calls.fetch_add(1, Ordering::Relaxed);
            } else if stage == MigrateStage::Restore {
                s.migrate_restore_calls.fetch_add(1, Ordering::Relaxed);
            }
        });
        // SAFETY: `thread_lists_init` has completed; `event_waiter_thread` was just created and has
        // not been resumed, erased, destroyed, or joined yet; and no locks, spinlocks, scheduler
        // queue locks, or `ChainLockTransaction` are held.
        unsafe {
            let _ = event_waiter_thread.set_cpu_affinity(cpu_num_to_mask(target_cpu));
            event_waiter_thread.set_migrate_fn(Some(event_waiter_migrate_fn));
            event_waiter_thread.resume();
        }
        event_waiter.set(Some(event_waiter_thread));

        extern "C" fn ready_pinned_entry(arg: *mut c_void) -> i32 {
            // SAFETY: `arg` points to `state`, which outlives all worker threads via
            // `_cleanup_threads`.
            let s = unsafe { &*arg.cast::<State>() };
            s.ready_pinned_before_cpu.store(curr_cpu_num(), Ordering::Relaxed);
            s.ready_pinned_started_event.signal();
            while !s.stop_ready_pinned.load(Ordering::Relaxed) {
                if s.observe_post_hotplug_cpu.load(Ordering::Relaxed) {
                    s.ready_pinned_after_cpu.store(curr_cpu_num(), Ordering::Relaxed);
                    break;
                }
                thread::r#yield();
            }
            0
        }

        let ready_pinned_thread = unwrap_ok!(
            // SAFETY: `c"pinned-offline-ready-worker"` is a valid NUL-terminated C string,
            // `ready_pinned_entry` only accesses `state` via shared reference, blocking is
            // permitted, no `ChainLockTransaction` is active, and `_cleanup_threads` joins the
            // thread before `state` is dropped.
            unsafe {
                create_with_priority(
                    c"pinned-offline-ready-worker".as_ptr(),
                    ready_pinned_entry,
                    state_ptr,
                    LOW_PRIORITY,
                )
            },
            "ready_pinned create failed"
        );
        let ready_pinned_migrate_fn = MigrateFn::new(move |_t: &Thread, stage: MigrateStage| {
            // SAFETY: `state` (`Pin<Box<State>>`) remains valid and initialized in the same
            // allocation, and is never mutably borrowed or mutated outside `UnsafeCell`
            // (`Atomic*`/`Event`/`KMutex`), until `ready_pinned_thread` is joined before `state` is
            // dropped.
            let s = unsafe { state_const.as_ref() };
            if stage == MigrateStage::Save {
                s.ready_migrate_save_calls.fetch_add(1, Ordering::Relaxed);
            } else if stage == MigrateStage::Restore {
                s.ready_migrate_restore_calls.fetch_add(1, Ordering::Relaxed);
            }
        });
        // SAFETY: `thread_lists_init` has completed; `ready_pinned_thread` was just created and has
        // not been resumed, erased, destroyed, or joined yet; and no locks, spinlocks, scheduler
        // queue locks, or `ChainLockTransaction` are held.
        unsafe {
            let _ = ready_pinned_thread.set_cpu_affinity(cpu_num_to_mask(target_cpu));
            ready_pinned_thread.set_migrate_fn(Some(ready_pinned_migrate_fn));
            ready_pinned_thread.resume();
        }
        ready_pinned.set(Some(ready_pinned_thread));

        // Wait until both waiters have run on `target_cpu` and entered `ThreadStateKind::Blocked`,
        // and `ready_pinned` has started executing on `target_cpu`.
        // SAFETY: `mutex_waiter_thread` has not been joined yet so it stays live, blocking is
        // permitted, and no locks or `ChainLockTransaction` are held.
        unsafe { wait_for_thread_state(mutex_waiter_thread, ThreadStateKind::Blocked) };
        // SAFETY: `event_waiter_thread` has not been joined yet so it stays live, blocking is
        // permitted, and no locks or `ChainLockTransaction` are held.
        unsafe { wait_for_thread_state(event_waiter_thread, ThreadStateKind::Blocked) };
        assert_ok!(
            state_ref.ready_pinned_started_event.wait_infinite(),
            "waiting for ready_pinned_started_event failed"
        );
        expect_eq!(target_cpu, state_ref.mutex_waiter_before_cpu.load(Ordering::Relaxed));
        expect_eq!(target_cpu, state_ref.event_waiter_before_cpu.load(Ordering::Relaxed));
        expect_eq!(target_cpu, state_ref.ready_pinned_before_cpu.load(Ordering::Relaxed));

        // Take `target_cpu` offline while the waiters are blocked and `ready_pinned` is runnable
        // on `target_cpu` (preempted into `ThreadStateKind::Ready` during unplug).
        assert_ok!(
            mp::unplug_cpu_mask(cpu_num_to_mask(target_cpu), ZX_TIME_INFINITE),
            "unplugging core failed"
        );
        assert_ok!(wait_for_cpu_offline(target_cpu), "waiting for core to go offline failed");
        assert_false!(scheduler::peek_is_active(target_cpu));
        // SAFETY: `ready_pinned_thread` has not been joined yet so it stays live, blocking is
        // permitted, and no locks or `ChainLockTransaction` are held.
        unsafe { wait_for_thread_state(ready_pinned_thread, ThreadStateKind::Ready) };
        expect_eq!(1u32, state_ref.ready_migrate_save_calls.load(Ordering::Relaxed));
        expect_eq!(0u32, state_ref.ready_migrate_restore_calls.load(Ordering::Relaxed));
        state_ref.observe_post_hotplug_cpu.store(true, Ordering::Relaxed);

        // Unblock both pinned waiters while `target_cpu` is offline:
        // 1. Releasing `state.lock` wakes `mutex_waiter` via `OwnedWaitQueue::wake_threads_locked`.
        // 2. Signaling `state.wake_event` wakes `event_waiter` via `WaitQueue::wake_one`.
        state_ref.release_lock_event.signal();
        assert_ok!(
            state_ref.holder_released_event.wait_infinite(),
            "waiting for holder_released_event failed"
        );
        state_ref.wake_event.signal();

        // All three pinned threads should now be queued in `ThreadStateKind::Ready` on inactive
        // `target_cpu`, and must not have run on any other CPU while `target_cpu` is offline.
        // SAFETY: `mutex_waiter_thread` has not been joined yet so it stays live, blocking is
        // permitted, and no locks or `ChainLockTransaction` are held.
        unsafe { wait_for_thread_state(mutex_waiter_thread, ThreadStateKind::Ready) };
        // SAFETY: `event_waiter_thread` has not been joined yet so it stays live, blocking is
        // permitted, and no locks or `ChainLockTransaction` are held.
        unsafe { wait_for_thread_state(event_waiter_thread, ThreadStateKind::Ready) };
        expect_eq!(INVALID_CPU, state_ref.mutex_waiter_after_cpu.load(Ordering::Relaxed));
        expect_eq!(INVALID_CPU, state_ref.event_waiter_after_cpu.load(Ordering::Relaxed));
        expect_eq!(INVALID_CPU, state_ref.ready_pinned_after_cpu.load(Ordering::Relaxed));

        // Hotplug `target_cpu` back online and verify that all queued pinned threads execute on it.
        assert_ok!(hotplug_core(target_cpu), "hotplugging core failed");
        wait_for_cpu_active(target_cpu);
        // Unplug shuts down DPC threads, which start after the core becomes active.
        assert_ok!(
            // SAFETY: Runs after `LK_INIT_LEVEL_THREADING` in normal thread context where
            // blocking is permitted with interrupts enabled and no spinlocks, thread list lock,
            // scheduler queue locks, or active `ChainLockTransaction` held.
            unsafe { wait_for_cpu_dpc_runner(target_cpu) },
            "waiting for core's dpc runner failed"
        );

        let holder = unwrap_some!(mutex_holder.get());
        assert_ok!(
            // SAFETY: `holder` was created and resumed above and has not been joined or detached
            // yet (clearing `mutex_holder` only after `join` succeeds ensures `_cleanup_threads`
            // would still join on a hypothetical `join` error), this thread is not `holder`, no
            // `&Thread` or lock is held, and blocking is permitted with no active
            // `ChainLockTransaction`.
            unsafe { holder.join(InstantMono::INFINITE) }.map(drop),
            "joining mutex_holder failed"
        );
        mutex_holder.set(None);
        let mutex_waiter_thread = unwrap_some!(mutex_waiter.get());
        assert_ok!(
            // SAFETY: `mutex_waiter_thread` was created and resumed above and has not been joined
            // or detached yet (clearing `mutex_waiter` only after `join` succeeds ensures
            // `_cleanup_threads` would still join on a hypothetical `join` error), this thread is
            // not `mutex_waiter_thread`, no `&Thread` or lock is held, and blocking is permitted
            // with no active `ChainLockTransaction`.
            unsafe { mutex_waiter_thread.join(InstantMono::INFINITE) }.map(drop),
            "joining mutex_waiter failed"
        );
        mutex_waiter.set(None);
        let event_waiter_thread = unwrap_some!(event_waiter.get());
        assert_ok!(
            // SAFETY: `event_waiter_thread` was created and resumed above and has not been joined
            // or detached yet (clearing `event_waiter` only after `join` succeeds ensures
            // `_cleanup_threads` would still join on a hypothetical `join` error), this thread is
            // not `event_waiter_thread`, no `&Thread` or lock is held, and blocking is permitted
            // with no active `ChainLockTransaction`.
            unsafe { event_waiter_thread.join(InstantMono::INFINITE) }.map(drop),
            "joining event_waiter failed"
        );
        event_waiter.set(None);
        let ready_pinned_thread = unwrap_some!(ready_pinned.get());
        assert_ok!(
            // SAFETY: `ready_pinned_thread` was created and resumed above and has not been joined
            // or detached yet (clearing `ready_pinned` only after `join` succeeds ensures
            // `_cleanup_threads` would still join on a hypothetical `join` error), this thread is
            // not `ready_pinned_thread`, no `&Thread` or lock is held, and blocking is permitted
            // with no active `ChainLockTransaction`.
            unsafe { ready_pinned_thread.join(InstantMono::INFINITE) }.map(drop),
            "joining ready_pinned failed"
        );
        ready_pinned.set(None);

        expect_eq!(target_cpu, state_ref.mutex_waiter_after_cpu.load(Ordering::Relaxed));
        expect_eq!(target_cpu, state_ref.event_waiter_after_cpu.load(Ordering::Relaxed));
        expect_eq!(target_cpu, state_ref.ready_pinned_after_cpu.load(Ordering::Relaxed));
        expect_eq!(1u32, state_ref.migrate_save_calls.load(Ordering::Relaxed));
        expect_eq!(1u32, state_ref.migrate_restore_calls.load(Ordering::Relaxed));
        expect_eq!(1u32, state_ref.ready_migrate_save_calls.load(Ordering::Relaxed));
        expect_eq!(1u32, state_ref.ready_migrate_restore_calls.load(Ordering::Relaxed));
    }

    // Regression test for https://fxbug.dev/578020457:
    // Verify that unpinned threads with migration functions neither livelock nor spin-deadlock when
    // woken (or unpinned via `set_cpu_affinity`) while their `last_cpu` is offline or deactivating:
    // 1. When `last_cpu` is already offline (`!is_active && !cpu_deactivating`) and a migration
    //    function is installed after `Thread::call_migrate_fn_for_cpu` has already completed,
    //    waking a blocked thread or widening an offline-enqueued thread's affinity places it
    //    directly onto an active CPU without hanging or running `MigrateStage::Save` on the wrong
    //    CPU.
    // 2. When `last_cpu` is deactivating in `Scheduler::migrate_unpinned_threads`, concurrent
    //    wakeups from other CPUs queue onto `last_cpu`'s `save_state_list` without deadlocking
    //    against `Thread::call_migrate_fn_for_cpu` and preserve strict Save-on-`last_cpu` / Restore
    //    ordering.
    /// test unblocking unpinned migrating threads while their last core is offline
    #[test]
    fn mp_hotplug_unblock_unpinned_migrate_while_offline_test() {
        // TODO(https://fxbug.dev/42086046): Re-enable test on RISC-V.
        if cfg!(target_arch = "riscv64") {
            kprintln!(
                "skipping test mp_hotplug_unblock_unpinned_migrate_while_offline, hotplug only \
                 supported on x64 and arm64"
            );
            return true;
        }

        let online_secondaries: cpu_mask_t = mp::get_online_mask() & !cpu_num_to_mask(BOOT_CPU_ID);
        if online_secondaries == 0 {
            kprintln!(
                "skipping test mp_hotplug_unblock_unpinned_migrate_while_offline, not enough \
                 online cpus"
            );
            return true;
        }
        let target_cpu: cpu_num_t = highest_cpu_set(online_secondaries);

        // SAFETY: Kernel unit tests run after `LK_INIT_LEVEL_THREADING` in normal thread context
        // with no thread lock, scheduler queue lock, or `ChainLockTransaction` held.
        let previous_affinity =
            unsafe { ThreadPtr::current().set_cpu_affinity(cpu_num_to_mask(BOOT_CPU_ID)) };
        let _restore_affinity = zr::defer(move || {
            // SAFETY: Runs after `LK_INIT_LEVEL_THREADING` on the current test thread before
            // returning, with no thread lock, scheduler queue lock, or `ChainLockTransaction` held.
            let _ = unsafe { ThreadPtr::current().set_cpu_affinity(previous_affinity) };
        });

        /// Per-worker state shared across the main test thread, `worker_entry`, `waker_entry`, and
        /// `MigrateFn` callbacks. `thread` and `state` use `AtomicPtr` and `zr::AtomicConstPtr`
        /// with `Ordering::Relaxed` for `Sync` interior mutability across shared `&WorkerSlot`
        /// references (with accesses serialized by thread start and `ThreadPtr::join()`);
        /// `save_pending` and `exited` use `AtomicBool` with `Ordering::Relaxed` for `Sync`
        /// interior mutability inside `MigrateFn` callbacks invoked exclusively under each worker
        /// thread's `ChainLock` per `ThreadPtr::set_migrate_fn`'s callback contract.
        #[pin_data]
        struct WorkerSlot {
            thread: AtomicPtr<Thread>,
            state: zr::AtomicConstPtr<State>,
            #[pin]
            started_event: Event,
            #[pin]
            wake_event: AutounsignalEvent,
            wakeups: AtomicU64,
            save_calls: AtomicU64,
            restore_calls: AtomicU64,
            migrate_order_ok: AtomicBool,
            save_pending: AtomicBool,
            exited: AtomicBool,
        }

        const NUM_WORKERS: usize = 4;
        /// Relaxed atomic loads/stores on `State` are synchronized by `Event::wait_infinite()`,
        /// `wait_for_thread_state()` / `wait_for_cpu_offline()` lock acquisitions, and
        /// `ThreadPtr::join()`. Heap-allocate `State` to keep this function's kernel stack frame
        /// small.
        #[pin_data]
        struct State {
            #[pin]
            offline_waiter_started_event: Event,
            #[pin]
            offline_waiter_wake_event: Event,
            #[pin]
            pinned_enqueued_started_event: Event,
            unpinned_observe_cpu: AtomicBool,
            stop_pinned_enqueued: AtomicBool,
            stop_workers: AtomicBool,
            offline_waiter_before_cpu: AtomicU32,
            offline_waiter_after_cpu: AtomicU32,
            pinned_enqueued_before_cpu: AtomicU32,
            pinned_enqueued_after_cpu: AtomicU32,
            offline_waiter_save_calls: AtomicU32,
            offline_waiter_restore_calls: AtomicU32,
            offline_waiter_exiting_calls: AtomicU32,
            offline_waiter_migrate_ok: AtomicBool,
            pinned_enqueued_save_calls: AtomicU32,
            pinned_enqueued_restore_calls: AtomicU32,
            pinned_enqueued_exiting_calls: AtomicU32,
            pinned_enqueued_migrate_ok: AtomicBool,
            #[pin]
            workers: [WorkerSlot; NUM_WORKERS],
        }

        let state = unwrap_ok!(
            kalloc::Box::try_pin_init(pin_init!(State {
                offline_waiter_started_event <- Event::init_unsignaled(),
                offline_waiter_wake_event <- Event::init_unsignaled(),
                pinned_enqueued_started_event <- Event::init_unsignaled(),
                unpinned_observe_cpu: AtomicBool::new(false),
                stop_pinned_enqueued: AtomicBool::new(false),
                stop_workers: AtomicBool::new(false),
                offline_waiter_before_cpu: AtomicU32::new(INVALID_CPU),
                offline_waiter_after_cpu: AtomicU32::new(INVALID_CPU),
                pinned_enqueued_before_cpu: AtomicU32::new(INVALID_CPU),
                pinned_enqueued_after_cpu: AtomicU32::new(INVALID_CPU),
                offline_waiter_save_calls: AtomicU32::new(0),
                offline_waiter_restore_calls: AtomicU32::new(0),
                offline_waiter_exiting_calls: AtomicU32::new(0),
                offline_waiter_migrate_ok: AtomicBool::new(true),
                pinned_enqueued_save_calls: AtomicU32::new(0),
                pinned_enqueued_restore_calls: AtomicU32::new(0),
                pinned_enqueued_exiting_calls: AtomicU32::new(0),
                pinned_enqueued_migrate_ok: AtomicBool::new(true),
                workers <- pin_init_array_from_fn::<_, NUM_WORKERS, _, _>(|_| {
                    pin_init!(WorkerSlot {
                        thread: AtomicPtr::new(core::ptr::null_mut()),
                        state: zr::AtomicConstPtr::new(core::ptr::null()),
                        started_event <- Event::init_unsignaled(),
                        wake_event <- AutounsignalEvent::init_unsignaled(),
                        wakeups: AtomicU64::new(0),
                        save_calls: AtomicU64::new(0),
                        restore_calls: AtomicU64::new(0),
                        migrate_order_ok: AtomicBool::new(true),
                        save_pending: AtomicBool::new(false),
                        exited: AtomicBool::new(false),
                    })
                }),
            })),
            "failed to allocate test state"
        );
        let state_ref: &State = state.as_ref().get_ref();
        let state_ptr: *mut c_void = core::ptr::from_ref(state_ref).cast_mut().cast();
        let state_const = SendConstPtr::from_ref(state_ref);

        let offline_waiter: Cell<Option<ThreadPtr>> = Cell::new(None);
        let pinned_enqueued: Cell<Option<ThreadPtr>> = Cell::new(None);
        let waker: Cell<Option<ThreadPtr>> = Cell::new(None);

        let mut cleanup_threads = zr::defer(|| {
            state_ref.stop_pinned_enqueued.store(true, Ordering::Relaxed);
            state_ref.stop_workers.store(true, Ordering::Relaxed);
            state_ref.offline_waiter_wake_event.signal();
            for slot in &state_ref.workers {
                slot.wake_event.signal();
            }
            if let Some(t) = waker.take() {
                // SAFETY: `t` was created and resumed below, `take()` ensures it is joined at most
                // once, this thread is not `t`, no `&Thread` or lock is held, and blocking is
                // permitted with no active `ChainLockTransaction`.
                let _ = unsafe { t.join(InstantMono::INFINITE) };
            }
            for slot in &state_ref.workers {
                let raw = slot.thread.swap(core::ptr::null_mut(), Ordering::Relaxed);
                // SAFETY: `raw` is either null or was stored from a created and resumed
                // `ThreadPtr`, and `swap` with null ensures it is joined at most once.
                if let Some(t) = unsafe { ThreadPtr::from_raw(raw) } {
                    slot.wake_event.signal();
                    // SAFETY: `t` was resumed and taken exclusively above, this thread is not `t`,
                    // no `&Thread` or lock is held, and blocking is permitted with no active
                    // `ChainLockTransaction`.
                    let _ = unsafe { t.join(InstantMono::INFINITE) };
                }
            }
            if let Some(t) = offline_waiter.take() {
                // SAFETY: `t` was created and resumed below, `take()` ensures it is joined at most
                // once, this thread is not `t`, no `&Thread` or lock is held, and blocking is
                // permitted with no active `ChainLockTransaction`.
                let _ = unsafe { t.join(InstantMono::INFINITE) };
            }
            if let Some(t) = pinned_enqueued.take() {
                // SAFETY: `t` was created and resumed below, `take()` ensures it is joined at most
                // once, this thread is not `t`, no `&Thread` or lock is held, and blocking is
                // permitted with no active `ChainLockTransaction`.
                let _ = unsafe { t.join(InstantMono::INFINITE) };
            }
        });

        // Declared after `cleanup_threads` so `target_cpu` is brought back online first during
        // unwinding.
        let _restore_target_cpu = zr::defer(move || {
            if !mp::is_cpu_online(target_cpu) {
                let status = hotplug_core(target_cpu);
                assert!(
                    status.is_ok(),
                    "hotplugging core {} failed: {}",
                    target_cpu,
                    Status::result_into_raw(status),
                );
                wait_for_cpu_active(target_cpu);
                // Unplug shuts down DPC threads, which start after the core becomes active.
                // SAFETY: `_restore_target_cpu` runs at test exit after `LK_INIT_LEVEL_THREADING`
                // in normal thread context where blocking is permitted with interrupts enabled and
                // no spinlocks, thread list lock, scheduler queue locks, or active
                // `ChainLockTransaction` held.
                let dpc_status = unsafe { wait_for_cpu_dpc_runner(target_cpu) };
                assert!(
                    dpc_status.is_ok(),
                    "waiting for core {}'s dpc runner failed: {}",
                    target_cpu,
                    Status::result_into_raw(dpc_status),
                );
            }
        });

        // Phase 1: Wake an unpinned thread (and unpin an offline-enqueued thread) whose `last_cpu`
        // is already offline and had a migration function installed after
        // `Thread::call_migrate_fn_for_cpu` ran.
        extern "C" fn offline_waiter_entry(arg: *mut c_void) -> i32 {
            // SAFETY: `arg` points to `state`, which outlives all worker threads via
            // `cleanup_threads`.
            let s = unsafe { &*arg.cast::<State>() };
            s.offline_waiter_before_cpu.store(curr_cpu_num(), Ordering::Relaxed);
            s.offline_waiter_started_event.signal();
            let _ = s.offline_waiter_wake_event.wait_infinite();
            s.offline_waiter_after_cpu.store(curr_cpu_num(), Ordering::Relaxed);
            0
        }

        let offline_waiter_thread = unwrap_ok!(
            // SAFETY: `c"unpinned-offline-migrate-waiter"` is a valid NUL-terminated C string,
            // `offline_waiter_entry` only accesses `state` via shared reference, blocking is
            // permitted, no `ChainLockTransaction` is active, and `cleanup_threads` joins the
            // thread before `state` is dropped.
            unsafe {
                thread::create(
                    c"unpinned-offline-migrate-waiter".as_ptr(),
                    offline_waiter_entry,
                    state_ptr,
                )
            },
            "offline_waiter create failed"
        );
        // SAFETY: `offline_waiter_thread` was just created and has not been resumed, destroyed, or
        // joined yet, and no spinlocks, scheduler queue locks, or `ChainLockTransaction` are held.
        unsafe {
            let _ = offline_waiter_thread.set_soft_cpu_affinity(cpu_num_to_mask(target_cpu));
            offline_waiter_thread.resume();
        }
        offline_waiter.set(Some(offline_waiter_thread));

        extern "C" fn pinned_enqueued_entry(arg: *mut c_void) -> i32 {
            // SAFETY: `arg` points to `state`, which outlives all worker threads via
            // `cleanup_threads`.
            let s = unsafe { &*arg.cast::<State>() };
            s.pinned_enqueued_before_cpu.store(curr_cpu_num(), Ordering::Relaxed);
            s.pinned_enqueued_started_event.signal();
            while !s.stop_pinned_enqueued.load(Ordering::Relaxed) {
                if s.unpinned_observe_cpu.load(Ordering::Relaxed) {
                    s.pinned_enqueued_after_cpu.store(curr_cpu_num(), Ordering::Relaxed);
                    break;
                }
                thread::r#yield();
            }
            0
        }

        let pinned_enqueued_thread = unwrap_ok!(
            // SAFETY: `c"unpin-while-offline-migrate-worker"` is a valid NUL-terminated C string,
            // `pinned_enqueued_entry` only accesses `state` via shared reference, blocking is
            // permitted, no `ChainLockTransaction` is active, and `cleanup_threads` joins the
            // thread before `state` is dropped.
            unsafe {
                create_with_priority(
                    c"unpin-while-offline-migrate-worker".as_ptr(),
                    pinned_enqueued_entry,
                    state_ptr,
                    LOW_PRIORITY,
                )
            },
            "pinned_enqueued create failed"
        );
        // SAFETY: `pinned_enqueued_thread` was just created and has not been resumed, destroyed, or
        // joined yet, and no spinlocks, scheduler queue locks, or `ChainLockTransaction` are held.
        unsafe {
            let _ = pinned_enqueued_thread.set_cpu_affinity(cpu_num_to_mask(target_cpu));
            pinned_enqueued_thread.resume();
        }
        pinned_enqueued.set(Some(pinned_enqueued_thread));

        assert_ok!(
            state_ref.offline_waiter_started_event.wait_infinite(),
            "waiting for offline_waiter_started_event failed"
        );
        // SAFETY: `offline_waiter_thread` has not been joined yet so it stays live, blocking is
        // permitted, and no locks or `ChainLockTransaction` are held.
        unsafe { wait_for_thread_state(offline_waiter_thread, ThreadStateKind::Blocked) };
        assert_ok!(
            state_ref.pinned_enqueued_started_event.wait_infinite(),
            "waiting for pinned_enqueued_started_event failed"
        );
        expect_eq!(target_cpu, state_ref.offline_waiter_before_cpu.load(Ordering::Relaxed));
        expect_eq!(target_cpu, state_ref.pinned_enqueued_before_cpu.load(Ordering::Relaxed));

        assert_ok!(
            mp::unplug_cpu_mask(cpu_num_to_mask(target_cpu), ZX_TIME_INFINITE),
            "unplugging core failed"
        );
        assert_ok!(wait_for_cpu_offline(target_cpu), "waiting for core to go offline failed");
        assert_false!(scheduler::peek_is_active(target_cpu));
        // SAFETY: `pinned_enqueued_thread` has not been joined yet so it stays live, blocking is
        // permitted, and no locks or `ChainLockTransaction` are held.
        unsafe { wait_for_thread_state(pinned_enqueued_thread, ThreadStateKind::Ready) };

        // Install migration functions while `target_cpu` is offline so `last_cpu == target_cpu`
        // with `!migrate_pending`.
        let offline_waiter_migrate_fn = MigrateFn::new(move |t: &Thread, stage: MigrateStage| {
            // SAFETY: `state` (`Pin<Box<State>>`) remains valid and initialized in the same
            // allocation, and is never mutably borrowed or mutated outside `UnsafeCell`
            // (`Atomic*`/`Event`), until `offline_waiter_thread` is joined before `state` is
            // dropped.
            let s = unsafe { state_const.as_ref() };
            // SAFETY: Per `ThreadPtr::set_migrate_fn`'s callback contract, migration callbacks are
            // invoked with an active `ChainLockTransaction`; `token` is callback-local and does not
            // outlive the active transaction.
            let token = unsafe { ChainLockTransaction::assert_active() };
            t.lock().assert_held(&token);
            match stage {
                MigrateStage::Save => {
                    // SAFETY: Per `ThreadPtr::set_migrate_fn`'s callback contract, `t`'s thread
                    // lock is held exclusively across this callback (preventing concurrent writes
                    // to `last_cpu`), the scheduler caller only borrows `t.migrate_fn`, and this
                    // temporary proof is used solely for the shared `.last_cpu()` read accessor.
                    let last_cpu =
                        unsafe { ChainLockProof::assume_synchronized_read_only(t) }.last_cpu();
                    if curr_cpu_num() != last_cpu {
                        s.offline_waiter_migrate_ok.store(false, Ordering::Relaxed);
                    }
                    s.offline_waiter_save_calls.fetch_add(1, Ordering::Relaxed);
                }
                MigrateStage::Restore => {
                    s.offline_waiter_restore_calls.fetch_add(1, Ordering::Relaxed);
                    s.offline_waiter_migrate_ok.store(false, Ordering::Relaxed);
                }
                MigrateStage::Exiting => {
                    s.offline_waiter_exiting_calls.fetch_add(1, Ordering::Relaxed);
                }
            }
        });
        // SAFETY: `thread_lists_init` has completed; `offline_waiter_thread` is alive (`Blocked`
        // on `offline_waiter_wake_event`) and not erased; and no thread lock, list lock, scheduler
        // queue lock, or `ChainLockTransaction` is held.
        unsafe {
            offline_waiter_thread.set_migrate_fn(Some(offline_waiter_migrate_fn));
        }

        state_ref.offline_waiter_wake_event.signal();
        let offline_waiter_thread = unwrap_some!(offline_waiter.get());
        assert_ok!(
            // SAFETY: `offline_waiter_thread` was created and resumed above and has not been joined
            // or detached yet (clearing `offline_waiter` only after `join` succeeds ensures
            // `cleanup_threads` would still join on a hypothetical `join` error), this thread is
            // not `offline_waiter_thread`, no `&Thread` or lock is held, and blocking is permitted
            // with no active `ChainLockTransaction`.
            unsafe { offline_waiter_thread.join(InstantMono::INFINITE) }.map(drop),
            "joining offline_waiter failed"
        );
        offline_waiter.set(None);

        let waiter_after_cpu: cpu_num_t =
            state_ref.offline_waiter_after_cpu.load(Ordering::Relaxed);
        expect_ne!(INVALID_CPU, waiter_after_cpu);
        expect_ne!(target_cpu, waiter_after_cpu);
        expect_eq!(0u32, state_ref.offline_waiter_save_calls.load(Ordering::Relaxed));
        expect_eq!(0u32, state_ref.offline_waiter_restore_calls.load(Ordering::Relaxed));
        expect_eq!(1u32, state_ref.offline_waiter_exiting_calls.load(Ordering::Relaxed));
        expect_true!(state_ref.offline_waiter_migrate_ok.load(Ordering::Relaxed));

        let pinned_enqueued_migrate_fn = MigrateFn::new(move |t: &Thread, stage: MigrateStage| {
            // SAFETY: `state` (`Pin<Box<State>>`) remains valid and initialized in the same
            // allocation, and is never mutably borrowed or mutated outside `UnsafeCell`
            // (`Atomic*`/`Event`), until `pinned_enqueued_thread` is joined before `state` is
            // dropped.
            let s = unsafe { state_const.as_ref() };
            // SAFETY: Per `ThreadPtr::set_migrate_fn`'s callback contract, migration callbacks are
            // invoked with an active `ChainLockTransaction`; `token` is callback-local and does not
            // outlive the active transaction.
            let token = unsafe { ChainLockTransaction::assert_active() };
            t.lock().assert_held(&token);
            match stage {
                MigrateStage::Save => {
                    // SAFETY: Per `ThreadPtr::set_migrate_fn`'s callback contract, `t`'s thread
                    // lock is held exclusively across this callback (preventing concurrent writes
                    // to `last_cpu`), the scheduler caller only borrows `t.migrate_fn`, and this
                    // temporary proof is used solely for the shared `.last_cpu()` read accessor.
                    let last_cpu =
                        unsafe { ChainLockProof::assume_synchronized_read_only(t) }.last_cpu();
                    if curr_cpu_num() != last_cpu {
                        s.pinned_enqueued_migrate_ok.store(false, Ordering::Relaxed);
                    }
                    s.pinned_enqueued_save_calls.fetch_add(1, Ordering::Relaxed);
                }
                MigrateStage::Restore => {
                    s.pinned_enqueued_restore_calls.fetch_add(1, Ordering::Relaxed);
                    s.pinned_enqueued_migrate_ok.store(false, Ordering::Relaxed);
                }
                MigrateStage::Exiting => {
                    s.pinned_enqueued_exiting_calls.fetch_add(1, Ordering::Relaxed);
                }
            }
        });
        // SAFETY: `thread_lists_init` has completed; `pinned_enqueued_thread` is alive (`Ready` on
        // offline `target_cpu`) and not erased; and no thread lock, list lock, scheduler queue
        // lock, or `ChainLockTransaction` is held.
        unsafe {
            pinned_enqueued_thread.set_migrate_fn(Some(pinned_enqueued_migrate_fn));
        }

        state_ref.unpinned_observe_cpu.store(true, Ordering::Relaxed);
        // SAFETY: `pinned_enqueued_thread` is alive and no thread lock, scheduler queue lock, or
        // `ChainLockTransaction` is held.
        unsafe {
            let _ = pinned_enqueued_thread.set_cpu_affinity(CPU_MASK_ALL);
        }
        let pinned_enqueued_thread = unwrap_some!(pinned_enqueued.get());
        assert_ok!(
            // SAFETY: `pinned_enqueued_thread` was created and resumed above and has not been
            // joined or detached yet (clearing `pinned_enqueued` only after `join` succeeds ensures
            // `cleanup_threads` would still join on a hypothetical `join` error), this thread is
            // not `pinned_enqueued_thread`, no `&Thread` or lock is held, and blocking is permitted
            // with no active `ChainLockTransaction`.
            unsafe { pinned_enqueued_thread.join(InstantMono::INFINITE) }.map(drop),
            "joining pinned_enqueued failed"
        );
        pinned_enqueued.set(None);

        let enqueued_after_cpu: cpu_num_t =
            state_ref.pinned_enqueued_after_cpu.load(Ordering::Relaxed);
        expect_ne!(INVALID_CPU, enqueued_after_cpu);
        expect_ne!(target_cpu, enqueued_after_cpu);
        expect_eq!(0u32, state_ref.pinned_enqueued_save_calls.load(Ordering::Relaxed));
        expect_eq!(0u32, state_ref.pinned_enqueued_restore_calls.load(Ordering::Relaxed));
        expect_eq!(1u32, state_ref.pinned_enqueued_exiting_calls.load(Ordering::Relaxed));
        expect_true!(state_ref.pinned_enqueued_migrate_ok.load(Ordering::Relaxed));

        assert_ok!(hotplug_core(target_cpu), "hotplugging core failed");
        wait_for_cpu_active(target_cpu);
        // Unplug shuts down DPC threads, which start after the core becomes active.
        assert_ok!(
            // SAFETY: Runs after `LK_INIT_LEVEL_THREADING` in normal thread context where
            // blocking is permitted with interrupts enabled and no spinlocks, thread list lock,
            // scheduler queue locks, or active `ChainLockTransaction` held.
            unsafe { wait_for_cpu_dpc_runner(target_cpu) },
            "waiting for core's dpc runner failed"
        );

        // Phase 2: Repeatedly unplug and hotplug `target_cpu` while unpinned workers with
        // migration functions block on `target_cpu` and are woken concurrently from `BOOT_CPU_ID`.
        extern "C" fn worker_entry(arg: *mut c_void) -> i32 {
            // SAFETY: `arg` points to a `WorkerSlot` inside `state`, which outlives all worker
            // threads via `cleanup_threads`.
            let w = unsafe { &*arg.cast::<WorkerSlot>() };
            // SAFETY: `w.state` was initialized to `state_ref` before `worker_entry` was resumed.
            let s = unsafe { &*w.state.load(Ordering::Relaxed) };
            w.started_event.signal();
            let mut iter: u64 = 0;
            while !s.stop_workers.load(Ordering::Relaxed) {
                iter += 1;
                if (iter & 1) == 0 {
                    let _ = w.wake_event.wait(&Deadline::after_mono(
                        DurationMono::from_micros(150),
                        TimerSlack::none(),
                    ));
                } else {
                    let _ = sleep_relative(DurationMono::from_micros(50));
                }
                w.wakeups.fetch_add(1, Ordering::Relaxed);
            }
            0
        }

        for slot in &state_ref.workers {
            slot.state.store(core::ptr::from_ref(state_ref), Ordering::Relaxed);
            let slot_ptr: *mut c_void = core::ptr::from_ref(slot).cast_mut().cast();
            let worker = unwrap_ok!(
                // SAFETY: `c"unpinned-deactivating-migrate-worker"` is a valid NUL-terminated C
                // string, `worker_entry` only accesses `slot` and `state` via shared references,
                // blocking is permitted, no `ChainLockTransaction` is active, and `cleanup_threads`
                // joins the worker before `state` is dropped.
                unsafe {
                    thread::create(
                        c"unpinned-deactivating-migrate-worker".as_ptr(),
                        worker_entry,
                        slot_ptr,
                    )
                },
                "worker create failed"
            );
            let slot_const = SendConstPtr::from_ref(slot);
            let worker_migrate_fn = MigrateFn::new(move |t: &Thread, stage: MigrateStage| {
                // SAFETY: `state` (`Pin<Box<State>>`) remains valid and initialized in the same
                // allocation, and `WorkerSlot` is never mutably borrowed or mutated outside
                // `UnsafeCell` (`Atomic*`/`Event`), until all workers are joined before `state` is
                // dropped.
                let slot = unsafe { slot_const.as_ref() };
                // SAFETY: Per `ThreadPtr::set_migrate_fn`'s callback contract, migration callbacks
                // are invoked with an active `ChainLockTransaction`; `token` is callback-local and
                // does not outlive the active transaction.
                let token = unsafe { ChainLockTransaction::assert_active() };
                t.lock().assert_held(&token);
                match stage {
                    MigrateStage::Save => {
                        // SAFETY: Per `ThreadPtr::set_migrate_fn`'s callback contract, `t`'s thread
                        // lock is held exclusively across this callback (preventing concurrent
                        // writes to `last_cpu`), the scheduler caller only borrows `t.migrate_fn`,
                        // and this temporary proof is used solely for the shared `.last_cpu()` read
                        // accessor.
                        let last_cpu =
                            unsafe { ChainLockProof::assume_synchronized_read_only(t) }.last_cpu();
                        if slot.exited.load(Ordering::Relaxed)
                            || slot.save_pending.load(Ordering::Relaxed)
                            || curr_cpu_num() != last_cpu
                        {
                            slot.migrate_order_ok.store(false, Ordering::Relaxed);
                        }
                        slot.save_pending.store(true, Ordering::Relaxed);
                        slot.save_calls.fetch_add(1, Ordering::Relaxed);
                    }
                    MigrateStage::Restore => {
                        if slot.exited.load(Ordering::Relaxed)
                            || !slot.save_pending.load(Ordering::Relaxed)
                        {
                            slot.migrate_order_ok.store(false, Ordering::Relaxed);
                        }
                        slot.save_pending.store(false, Ordering::Relaxed);
                        slot.restore_calls.fetch_add(1, Ordering::Relaxed);
                    }
                    MigrateStage::Exiting => {
                        if slot.exited.load(Ordering::Relaxed)
                            || slot.save_pending.load(Ordering::Relaxed)
                        {
                            slot.migrate_order_ok.store(false, Ordering::Relaxed);
                        }
                        slot.exited.store(true, Ordering::Relaxed);
                    }
                }
            });
            // SAFETY: `thread_lists_init` has completed; `worker` was just created and has not been
            // resumed, erased, destroyed, or joined yet; and no locks, spinlocks, scheduler queue
            // locks, or `ChainLockTransaction` are held.
            unsafe {
                let _ = worker.set_cpu_affinity(cpu_num_to_mask(target_cpu));
                worker.set_migrate_fn(Some(worker_migrate_fn));
                worker.resume();
            }
            slot.thread.store(worker.as_raw(), Ordering::Relaxed);
        }

        for slot in &state_ref.workers {
            assert_ok!(
                slot.started_event.wait_infinite(),
                "waiting for worker to start on target_cpu failed"
            );
            let raw = slot.thread.load(Ordering::Relaxed);
            let worker = unwrap_some!(
                // SAFETY: `raw` was populated with a valid resumed `ThreadPtr` in the loop above
                // (or null, which `unwrap_some!` rejects) and has not been joined yet.
                unsafe { ThreadPtr::from_raw(raw) },
                "worker slot thread pointer should be populated"
            );
            // SAFETY: `worker` is alive and no thread lock, scheduler queue lock, or
            // `ChainLockTransaction` is held.
            unsafe {
                let _ = worker.set_cpu_affinity(CPU_MASK_ALL);
                let _ = worker.set_soft_cpu_affinity(cpu_num_to_mask(target_cpu));
            }
        }

        extern "C" fn waker_entry(arg: *mut c_void) -> i32 {
            // SAFETY: `arg` points to `state`, which outlives `waker` via `cleanup_threads`.
            let s = unsafe { &*arg.cast::<State>() };
            while !s.stop_workers.load(Ordering::Relaxed) {
                for slot in &s.workers {
                    slot.wake_event.signal();
                }
                let _ = sleep_relative(DurationMono::from_micros(25));
            }
            0
        }

        let waker_thread = unwrap_ok!(
            // SAFETY: `c"unpinned-deactivating-migrate-waker"` is a valid NUL-terminated C string,
            // `waker_entry` only accesses `state` via shared reference, blocking is permitted, no
            // `ChainLockTransaction` is active, and `cleanup_threads` joins `waker` before `state`
            // is dropped.
            unsafe {
                thread::create(
                    c"unpinned-deactivating-migrate-waker".as_ptr(),
                    waker_entry,
                    state_ptr,
                )
            },
            "waker create failed"
        );
        // SAFETY: `waker_thread` was just created and has not been resumed, destroyed, or joined
        // yet, and no spinlocks, scheduler queue locks, or `ChainLockTransaction` are held.
        unsafe {
            let _ = waker_thread.set_cpu_affinity(cpu_num_to_mask(BOOT_CPU_ID));
            waker_thread.resume();
        }
        waker.set(Some(waker_thread));

        const UNPLUG_CYCLES: i32 = 20;
        for _ in 0..UNPLUG_CYCLES {
            let _ = sleep_relative(DurationMono::from_micros(250));
            assert_ok!(
                mp::unplug_cpu_mask(cpu_num_to_mask(target_cpu), ZX_TIME_INFINITE),
                "unplugging core failed"
            );
            assert_ok!(wait_for_cpu_offline(target_cpu), "waiting for core to go offline failed");
            assert_ok!(hotplug_core(target_cpu), "hotplugging core failed");
            wait_for_cpu_active(target_cpu);
            // Unplug shuts down DPC threads, which start after the core becomes active.
            assert_ok!(
                // SAFETY: Runs after `LK_INIT_LEVEL_THREADING` in normal thread context where
                // blocking is permitted with interrupts enabled and no spinlocks, thread list
                // lock, scheduler queue locks, or active `ChainLockTransaction` held.
                unsafe { wait_for_cpu_dpc_runner(target_cpu) },
                "waiting for core's dpc runner failed"
            );
        }

        cleanup_threads.call();

        let mut total_wakeups: u64 = 0;
        let mut total_save_calls: u64 = 0;
        let mut total_restore_calls: u64 = 0;
        for slot in &state_ref.workers {
            total_wakeups += slot.wakeups.load(Ordering::Relaxed);
            total_save_calls += slot.save_calls.load(Ordering::Relaxed);
            total_restore_calls += slot.restore_calls.load(Ordering::Relaxed);
            expect_true!(slot.migrate_order_ok.load(Ordering::Relaxed));
        }
        expect_ge!(total_wakeups, NUM_WORKERS as u64);
        expect_ge!(total_save_calls, NUM_WORKERS as u64);
        expect_eq!(total_save_calls, total_restore_calls);
    }

    // Regression test for https://fxbug.dev/578020457 and https://fxbug.dev/448121736:
    // Repeatedly unplug and hotplug a secondary CPU while unpinned fair threads of widely
    // differing weights (driving `fair_affine_transform.slope < 1.0`) actively run on and migrate
    // off that CPU. Verifies that `Scheduler::migrate_unpinned_threads` converts fair start/finish
    // times from variable to monotonic time only once rather than corrupting the fair timeline
    // across unplug cycles.
    /// test fair timeline integrity across repeated core unplug migrations
    #[test]
    fn mp_hotplug_migrate_fair_timeline_test() {
        // TODO(https://fxbug.dev/42086046): Re-enable test on RISC-V.
        if cfg!(target_arch = "riscv64") {
            kprintln!(
                "skipping test mp_hotplug_migrate_fair_timeline, hotplug only supported on x64 \
                 and arm64"
            );
            return true;
        }

        let online_secondaries: cpu_mask_t = mp::get_online_mask() & !cpu_num_to_mask(BOOT_CPU_ID);
        if online_secondaries == 0 {
            kprintln!("skipping test mp_hotplug_migrate_fair_timeline, not enough online cpus");
            return true;
        }
        let target_cpu: cpu_num_t = highest_cpu_set(online_secondaries);

        // SAFETY: Kernel unit tests run after `LK_INIT_LEVEL_THREADING` in normal thread context
        // with no thread lock, scheduler queue lock, or `ChainLockTransaction` held.
        let previous_affinity =
            unsafe { ThreadPtr::current().set_cpu_affinity(cpu_num_to_mask(BOOT_CPU_ID)) };
        let _restore_affinity = zr::defer(move || {
            // SAFETY: Runs after `LK_INIT_LEVEL_THREADING` on the current test thread before
            // returning, with no thread lock, scheduler queue lock, or `ChainLockTransaction` held.
            let _ = unsafe { ThreadPtr::current().set_cpu_affinity(previous_affinity) };
        });

        /// `stop` is a monotonic cancellation flag and `iterations` is read after
        /// `ThreadPtr::join()`.
        struct State {
            stop: AtomicBool,
            iterations: AtomicU64,
        }
        let state = State { stop: AtomicBool::new(false), iterations: AtomicU64::new(0) };
        let state_ptr: *mut c_void = core::ptr::from_ref(&state).cast_mut().cast();

        /// Combining `LOWEST_PRIORITY` and `HIGHEST_PRIORITY` fair threads with soft affinity
        /// preferring `target_cpu` guarantees `min_weight < weight_total * K_MIN_FAIR_UTILIZATION`
        /// on `target_cpu`, forcing `fair_affine_transform.slope` well below 1.0 while keeping
        /// `hard_affinity` unpinned so `migrate_unpinned_threads` migrates them on each unplug
        /// cycle.
        const PRIORITIES: [i32; 5] = [
            LOWEST_PRIORITY,
            LOWEST_PRIORITY,
            DEFAULT_PRIORITY,
            HIGHEST_PRIORITY,
            HIGHEST_PRIORITY,
        ];
        let workers: [Cell<Option<ThreadPtr>>; PRIORITIES.len()] =
            [const { Cell::new(None) }; PRIORITIES.len()];

        let mut stop_workers = zr::defer(|| {
            state.stop.store(true, Ordering::Relaxed);
            for worker in &workers {
                if let Some(t) = worker.take() {
                    // SAFETY: `t` was created and resumed below, `take()` ensures it is joined at
                    // most once, this thread is not `t`, no `&Thread` or lock is held, and blocking
                    // is permitted with no active `ChainLockTransaction`.
                    let _ = unsafe { t.join(InstantMono::INFINITE) };
                }
            }
        });

        let _restore_target_cpu = zr::defer(move || {
            if !mp::is_cpu_online(target_cpu) {
                let status = hotplug_core(target_cpu);
                assert!(
                    status.is_ok(),
                    "hotplugging core {} failed: {}",
                    target_cpu,
                    Status::result_into_raw(status),
                );
                wait_for_cpu_active(target_cpu);
                // Unplug shuts down DPC threads, which start after the core becomes active.
                // SAFETY: `_restore_target_cpu` runs at test exit after `LK_INIT_LEVEL_THREADING`
                // in normal thread context where blocking is permitted with interrupts enabled and
                // no spinlocks, thread list lock, scheduler queue locks, or active
                // `ChainLockTransaction` held.
                let dpc_status = unsafe { wait_for_cpu_dpc_runner(target_cpu) };
                assert!(
                    dpc_status.is_ok(),
                    "waiting for core {}'s dpc runner failed: {}",
                    target_cpu,
                    Status::result_into_raw(dpc_status),
                );
            }
        });

        extern "C" fn worker_entry(arg: *mut c_void) -> i32 {
            // SAFETY: `arg` points to `state`, which outlives all workers via `stop_workers`.
            let s = unsafe { &*arg.cast::<State>() };
            while !s.stop.load(Ordering::Relaxed) {
                s.iterations.fetch_add(1, Ordering::Relaxed);
                thread::r#yield();
            }
            0
        }

        for (i, &priority) in PRIORITIES.iter().enumerate() {
            let worker = unwrap_ok!(
                // SAFETY: `c"mp-hotplug-fair-timeline-worker"` is a valid NUL-terminated C string,
                // `worker_entry` only accesses `state` via shared reference, blocking is permitted,
                // no `ChainLockTransaction` is active, and `stop_workers` joins each worker before
                // `state` goes out of scope.
                unsafe {
                    create_with_priority(
                        c"mp-hotplug-fair-timeline-worker".as_ptr(),
                        worker_entry,
                        state_ptr,
                        priority,
                    )
                },
                "worker create failed"
            );
            // SAFETY: `worker` was just created and has not been resumed, destroyed, or joined yet,
            // and no spinlocks, scheduler queue locks, or `ChainLockTransaction` are held.
            unsafe {
                let _ = worker.set_soft_cpu_affinity(cpu_num_to_mask(target_cpu));
                worker.resume();
            }
            workers[i].set(Some(worker));
        }

        const UNPLUG_CYCLES: i32 = 25;
        for _ in 0..UNPLUG_CYCLES {
            let _ = sleep_relative(DurationMono::from_millis(1));
            assert_ok!(
                mp::unplug_cpu_mask(cpu_num_to_mask(target_cpu), ZX_TIME_INFINITE),
                "unplugging core failed"
            );
            assert_ok!(wait_for_cpu_offline(target_cpu), "waiting for core to go offline failed");
            assert_ok!(hotplug_core(target_cpu), "hotplugging core failed");
            wait_for_cpu_active(target_cpu);
            // Unplug shuts down DPC threads, which start after the core becomes active.
            assert_ok!(
                // SAFETY: Runs after `LK_INIT_LEVEL_THREADING` in normal thread context where
                // blocking is permitted with interrupts enabled and no spinlocks, thread list
                // lock, scheduler queue locks, or active `ChainLockTransaction` held.
                unsafe { wait_for_cpu_dpc_runner(target_cpu) },
                "waiting for core's dpc runner failed"
            );
        }

        stop_workers.call();
        expect_gt!(state.iterations.load(Ordering::Relaxed), 0u64);
    }

    // Regression test for https://fxbug.dev/578020457:
    // Repeatedly unplug and hotplug `target_cpu` while worker threads on other active CPUs
    // transition their own soft affinity to `target_cpu` and yield. If `target_cpu` deactivates
    // after `Scheduler::needs_migration_local` initiates migration away from the current CPU,
    // target selection falls back to hard affinity and may re-select the current CPU; verifies that
    // `Scheduler::reschedule_common` does not assert, invoke a spurious `MigrateStage::Save`
    // without leaving the CPU, or lose the local reschedule.
    /// test soft affinity migration fallback during core unplug
    #[test]
    fn mp_hotplug_soft_affinity_migration_fallback_test() {
        // TODO(https://fxbug.dev/42086046): Re-enable test on RISC-V.
        if cfg!(target_arch = "riscv64") {
            kprintln!(
                "skipping test mp_hotplug_soft_affinity_migration_fallback, hotplug only \
                 supported on x64 and arm64"
            );
            return true;
        }

        let online_secondaries: cpu_mask_t = mp::get_online_mask() & !cpu_num_to_mask(BOOT_CPU_ID);
        if online_secondaries == 0 {
            kprintln!(
                "skipping test mp_hotplug_soft_affinity_migration_fallback, not enough online cpus"
            );
            return true;
        }
        let target_cpu: cpu_num_t = highest_cpu_set(online_secondaries);

        // SAFETY: Kernel unit tests run after `LK_INIT_LEVEL_THREADING` in normal thread context
        // with no thread lock, scheduler queue lock, or `ChainLockTransaction` held.
        let previous_affinity =
            unsafe { ThreadPtr::current().set_cpu_affinity(cpu_num_to_mask(BOOT_CPU_ID)) };
        let _restore_affinity = zr::defer(move || {
            // SAFETY: Runs after `LK_INIT_LEVEL_THREADING` on the current test thread before
            // returning, with no thread lock, scheduler queue lock, or `ChainLockTransaction` held.
            let _ = unsafe { ThreadPtr::current().set_cpu_affinity(previous_affinity) };
        });

        /// Per-worker slot shared across the main test thread, `worker_entry`, and `MigrateFn`
        /// callbacks. `thread`, `state`, and `home_cpu` use `Atomic*` / `zr::AtomicConstPtr` with
        /// `Ordering::Relaxed` for `Sync` interior mutability across shared `&WorkerSlot`
        /// references (with accesses serialized by thread start and `ThreadPtr::join()`);
        /// `save_pending` and `exited` use `AtomicBool` with `Ordering::Relaxed` for `Sync`
        /// interior mutability inside `MigrateFn` callbacks invoked exclusively under each worker
        /// thread's `ChainLock`.
        #[pin_data]
        struct WorkerSlot {
            thread: AtomicPtr<Thread>,
            state: zr::AtomicConstPtr<State>,
            home_cpu: AtomicU32,
            migrate_save_calls: AtomicU64,
            migrate_order_ok: AtomicBool,
            save_pending: AtomicBool,
            exited: AtomicBool,
            #[pin]
            _pin: PhantomData<PhantomPinned>,
        }

        /// `stop` is a monotonic cancellation flag, `probe_target` is an advisory toggle carrying
        /// no dependent state, and `iterations`, `migrate_save_calls`, and `migrate_order_ok` are
        /// read after `ThreadPtr::join()`. Heap-allocate `State` in place to keep this function's
        /// kernel stack frame small.
        #[pin_data]
        struct State {
            stop: AtomicBool,
            probe_target: AtomicBool,
            iterations: AtomicU64,
            #[pin]
            workers: [WorkerSlot; SMP_MAX_CPUS],
            target_cpu: cpu_num_t,
        }

        let state = unwrap_ok!(
            kalloc::Box::try_pin_init(pin_init!(State {
                stop: AtomicBool::new(false),
                probe_target: AtomicBool::new(false),
                iterations: AtomicU64::new(0),
                workers <- pin_init_array_from_fn::<_, SMP_MAX_CPUS, _, _>(|_| {
                    pin_init!(WorkerSlot {
                        thread: AtomicPtr::new(core::ptr::null_mut()),
                        state: zr::AtomicConstPtr::new(core::ptr::null()),
                        home_cpu: AtomicU32::new(INVALID_CPU),
                        migrate_save_calls: AtomicU64::new(0),
                        migrate_order_ok: AtomicBool::new(true),
                        save_pending: AtomicBool::new(false),
                        exited: AtomicBool::new(false),
                        _pin: PhantomData,
                    })
                }),
                target_cpu,
            })),
            "failed to allocate test state"
        );
        let state_ref: &State = state.as_ref().get_ref();

        let mut stop_workers = zr::defer(|| {
            state_ref.stop.store(true, Ordering::Relaxed);
            for slot in &state_ref.workers {
                let raw = slot.thread.swap(core::ptr::null_mut(), Ordering::Relaxed);
                // SAFETY: `raw` is either null or was stored from a created and resumed
                // `ThreadPtr`, and `swap` with null ensures it is joined at most once.
                if let Some(t) = unsafe { ThreadPtr::from_raw(raw) } {
                    // SAFETY: `t` was resumed and taken exclusively above, this thread is not `t`,
                    // no `&Thread` or lock is held, and blocking is permitted with no active
                    // `ChainLockTransaction`.
                    let _ = unsafe { t.join(InstantMono::INFINITE) };
                }
            }
        });

        let _restore_target_cpu = zr::defer(move || {
            if !mp::is_cpu_online(target_cpu) {
                let status = hotplug_core(target_cpu);
                assert!(
                    status.is_ok(),
                    "hotplugging core {} failed: {}",
                    target_cpu,
                    Status::result_into_raw(status),
                );
                wait_for_cpu_active(target_cpu);
                // Unplug shuts down DPC threads, which start after the core becomes active.
                // SAFETY: `_restore_target_cpu` runs at test exit after `LK_INIT_LEVEL_THREADING`
                // in normal thread context where blocking is permitted with interrupts enabled and
                // no spinlocks, thread list lock, scheduler queue locks, or active
                // `ChainLockTransaction` held.
                let dpc_status = unsafe { wait_for_cpu_dpc_runner(target_cpu) };
                assert!(
                    dpc_status.is_ok(),
                    "waiting for core {}'s dpc runner failed: {}",
                    target_cpu,
                    Status::result_into_raw(dpc_status),
                );
            }
        });

        extern "C" fn worker_entry(arg: *mut c_void) -> i32 {
            // SAFETY: `arg` points to a `WorkerSlot` inside `state`, which outlives all workers
            // via `stop_workers`.
            let w = unsafe { &*arg.cast::<WorkerSlot>() };
            // SAFETY: `w.state` was initialized to `state_ref` before `worker_entry` was resumed.
            let s = unsafe { &*w.state.load(Ordering::Relaxed) };
            let home_mask: cpu_mask_t = cpu_num_to_mask(w.home_cpu.load(Ordering::Relaxed));
            let target_mask: cpu_mask_t = cpu_num_to_mask(s.target_cpu);
            // SAFETY: `worker_entry` runs after `LK_INIT_LEVEL_THREADING` in normal thread
            // context.
            let self_thread = unsafe { ThreadPtr::current() };
            let mut step: u64 = 0;
            while !s.stop.load(Ordering::Relaxed) {
                let probe_target = s.probe_target.load(Ordering::Relaxed);
                if probe_target {
                    step += 1;
                }
                if probe_target && (step & 1) == 0 {
                    // SAFETY: `self_thread` is the running current thread, and no thread lock,
                    // scheduler queue lock, or `ChainLockTransaction` is held.
                    let _ = unsafe { self_thread.set_soft_cpu_affinity(target_mask) };
                } else {
                    // SAFETY: `self_thread` is the running current thread, and no thread lock,
                    // scheduler queue lock, or `ChainLockTransaction` is held.
                    let _ = unsafe { self_thread.set_soft_cpu_affinity(home_mask) };
                }
                s.iterations.fetch_add(1, Ordering::Relaxed);
                thread::r#yield();
            }
            0
        }

        let mut remaining_cpus: cpu_mask_t = mp::get_online_mask() & !cpu_num_to_mask(target_cpu);
        let mut worker_index: usize = 0;
        while remaining_cpus != 0 {
            let home_cpu: cpu_num_t = lowest_cpu_set(remaining_cpus);
            remaining_cpus &= !cpu_num_to_mask(home_cpu);

            let slot: &WorkerSlot = &state_ref.workers[worker_index];
            slot.state.store(core::ptr::from_ref(state_ref), Ordering::Relaxed);
            slot.home_cpu.store(home_cpu, Ordering::Relaxed);
            let slot_ptr: *mut c_void = core::ptr::from_ref(slot).cast_mut().cast();
            let worker = unwrap_ok!(
                // SAFETY: `c"mp-hotplug-soft-affinity-worker"` is a valid NUL-terminated C string,
                // `worker_entry` only accesses `slot` and `state` via shared references, blocking
                // is permitted, no `ChainLockTransaction` is active, and `stop_workers` joins each
                // worker before `state` is dropped.
                unsafe {
                    thread::create(
                        c"mp-hotplug-soft-affinity-worker".as_ptr(),
                        worker_entry,
                        slot_ptr,
                    )
                },
                "worker create failed"
            );
            // SAFETY: `worker` was just created and has not been resumed, destroyed, or joined
            // yet, and no thread lock, scheduler queue lock, or `ChainLockTransaction` is held.
            unsafe {
                let _ = worker
                    .set_cpu_affinity(cpu_num_to_mask(home_cpu) | cpu_num_to_mask(target_cpu));
                let _ = worker.set_soft_cpu_affinity(cpu_num_to_mask(home_cpu));
            }
            if worker_index.is_multiple_of(2) {
                let slot_const = SendConstPtr::from_ref(slot);
                let worker_migrate_fn = MigrateFn::new(move |_t: &Thread, stage: MigrateStage| {
                    // SAFETY: `state` (`Pin<Box<State>>`) remains valid and initialized in the same
                    // allocation, and `WorkerSlot` is never mutably borrowed or mutated outside
                    // `UnsafeCell` (`Atomic*`), until all workers are joined before `state` is
                    // dropped.
                    let slot = unsafe { slot_const.as_ref() };
                    match stage {
                        MigrateStage::Save => {
                            if slot.exited.load(Ordering::Relaxed)
                                || slot.save_pending.load(Ordering::Relaxed)
                            {
                                slot.migrate_order_ok.store(false, Ordering::Relaxed);
                            }
                            slot.save_pending.store(true, Ordering::Relaxed);
                            slot.migrate_save_calls.fetch_add(1, Ordering::Relaxed);
                        }
                        MigrateStage::Restore => {
                            if slot.exited.load(Ordering::Relaxed)
                                || !slot.save_pending.load(Ordering::Relaxed)
                            {
                                slot.migrate_order_ok.store(false, Ordering::Relaxed);
                            }
                            slot.save_pending.store(false, Ordering::Relaxed);
                        }
                        MigrateStage::Exiting => {
                            if slot.exited.load(Ordering::Relaxed) {
                                slot.migrate_order_ok.store(false, Ordering::Relaxed);
                            }
                            slot.exited.store(true, Ordering::Relaxed);
                        }
                    }
                });
                // SAFETY: `thread_lists_init` has completed; `worker` was just created and is not
                // erased from lists; and no thread lock, list lock, scheduler queue lock, or
                // `ChainLockTransaction` is held.
                unsafe { worker.set_migrate_fn(Some(worker_migrate_fn)) };
            }
            // SAFETY: `worker` is non-idle, has not been joined or destroyed, and no spinlocks or
            // `ChainLockTransaction` are held.
            unsafe { worker.resume() };
            slot.thread.store(worker.as_raw(), Ordering::Relaxed);
            worker_index += 1;
        }

        const UNPLUG_CYCLES: i32 = 30;
        for _ in 0..UNPLUG_CYCLES {
            state_ref.probe_target.store(false, Ordering::Relaxed);
            let _ = sleep_relative(DurationMono::from_micros(250));
            state_ref.probe_target.store(true, Ordering::Relaxed);
            assert_ok!(
                mp::unplug_cpu_mask(cpu_num_to_mask(target_cpu), ZX_TIME_INFINITE),
                "unplugging core failed"
            );
            state_ref.probe_target.store(false, Ordering::Relaxed);
            assert_ok!(wait_for_cpu_offline(target_cpu), "waiting for core to go offline failed");
            assert_ok!(hotplug_core(target_cpu), "hotplugging core failed");
            wait_for_cpu_active(target_cpu);
            // Unplug shuts down DPC threads, which start after the core becomes active.
            assert_ok!(
                // SAFETY: Runs after `LK_INIT_LEVEL_THREADING` in normal thread context where
                // blocking is permitted with interrupts enabled and no spinlocks, thread list
                // lock, scheduler queue locks, or active `ChainLockTransaction` held.
                unsafe { wait_for_cpu_dpc_runner(target_cpu) },
                "waiting for core's dpc runner failed"
            );
        }

        stop_workers.call();
        expect_gt!(state_ref.iterations.load(Ordering::Relaxed), 0u64);
        let mut total_migrate_save_calls: u64 = 0;
        for slot in &state_ref.workers {
            total_migrate_save_calls += slot.migrate_save_calls.load(Ordering::Relaxed);
            expect_true!(slot.migrate_order_ok.load(Ordering::Relaxed));
        }
        expect_gt!(total_migrate_save_calls, 0u64);
    }

    // Regression test for https://fxbug.dev/578020457:
    // Concurrently mutate soft and hard CPU affinity on runnable worker threads queued on
    // `target_cpu` while repeatedly unplugging and hotplugging `target_cpu`. Verifies that
    // `Scheduler::migrate_unpinned_threads` and `Scheduler::set_cpu_affinity` do not race on
    // run-queue removal, `unblock_list_node`, or thread migration state when `queue_lock` is
    // released.
    /// test concurrent SetCpuAffinity during core unplug migrations
    #[test]
    fn mp_hotplug_set_affinity_during_unplug_test() {
        // TODO(https://fxbug.dev/42086046): Re-enable test on RISC-V.
        if cfg!(target_arch = "riscv64") {
            kprintln!(
                "skipping test mp_hotplug_set_affinity_during_unplug, hotplug only supported on \
                 x64 and arm64"
            );
            return true;
        }

        let online_secondaries: cpu_mask_t = mp::get_online_mask() & !cpu_num_to_mask(BOOT_CPU_ID);
        if online_secondaries == 0 {
            kprintln!(
                "skipping test mp_hotplug_set_affinity_during_unplug, not enough online cpus"
            );
            return true;
        }
        let target_cpu: cpu_num_t = highest_cpu_set(online_secondaries);

        // SAFETY: Kernel unit tests run after `LK_INIT_LEVEL_THREADING` in normal thread context
        // with no thread lock, scheduler queue lock, or `ChainLockTransaction` held.
        let previous_affinity =
            unsafe { ThreadPtr::current().set_cpu_affinity(cpu_num_to_mask(BOOT_CPU_ID)) };
        let _restore_affinity = zr::defer(move || {
            // SAFETY: Runs after `LK_INIT_LEVEL_THREADING` on the current test thread before
            // returning, with no thread lock, scheduler queue lock, or `ChainLockTransaction` held.
            let _ = unsafe { ThreadPtr::current().set_cpu_affinity(previous_affinity) };
        });

        const NUM_WORKERS: usize = 4;
        /// `stop` is a monotonic cancellation flag; counters are checked after `ThreadPtr::join()`.
        /// `workers` uses `AtomicPtr<Thread>` with `Ordering::Relaxed` for `Sync` interior
        /// mutability across shared `&State` references (slots are populated on the main thread
        /// before `mutator` starts and swapped out in `cleanup_threads` after `mutator` is joined).
        struct State {
            stop: AtomicBool,
            worker_iterations: AtomicU64,
            affinity_updates: AtomicU64,
            workers: [AtomicPtr<Thread>; NUM_WORKERS],
            target_cpu: cpu_num_t,
        }
        let state = State {
            stop: AtomicBool::new(false),
            worker_iterations: AtomicU64::new(0),
            affinity_updates: AtomicU64::new(0),
            workers: [const { AtomicPtr::new(core::ptr::null_mut()) }; NUM_WORKERS],
            target_cpu,
        };
        let state_ptr: *mut c_void = core::ptr::from_ref(&state).cast_mut().cast();

        let mutator: Cell<Option<ThreadPtr>> = Cell::new(None);
        let mut cleanup_threads = zr::defer(|| {
            state.stop.store(true, Ordering::Relaxed);
            if let Some(t) = mutator.take() {
                // SAFETY: `t` was created and resumed below, `take()` ensures it is joined at most
                // once, this thread is not `t`, no `&Thread` or lock is held, and blocking is
                // permitted with no active `ChainLockTransaction`.
                let _ = unsafe { t.join(InstantMono::INFINITE) };
            }
            for worker in &state.workers {
                let raw = worker.swap(core::ptr::null_mut(), Ordering::Relaxed);
                // SAFETY: `raw` is either null or was stored from a created and resumed
                // `ThreadPtr`, and `swap` with null ensures it is joined at most once.
                if let Some(t) = unsafe { ThreadPtr::from_raw(raw) } {
                    // SAFETY: `t` was resumed and taken exclusively above, this thread is not `t`,
                    // no `&Thread` or lock is held, and blocking is permitted with no active
                    // `ChainLockTransaction`.
                    let _ = unsafe { t.join(InstantMono::INFINITE) };
                }
            }
        });

        let _restore_target_cpu = zr::defer(move || {
            if !mp::is_cpu_online(target_cpu) {
                let status = hotplug_core(target_cpu);
                assert!(
                    status.is_ok(),
                    "hotplugging core {} failed: {}",
                    target_cpu,
                    Status::result_into_raw(status),
                );
                wait_for_cpu_active(target_cpu);
                // Unplug shuts down DPC threads, which start after the core becomes active.
                // SAFETY: `_restore_target_cpu` runs at test exit after `LK_INIT_LEVEL_THREADING`
                // in normal thread context where blocking is permitted with interrupts enabled and
                // no spinlocks, thread list lock, scheduler queue locks, or active
                // `ChainLockTransaction` held.
                let dpc_status = unsafe { wait_for_cpu_dpc_runner(target_cpu) };
                assert!(
                    dpc_status.is_ok(),
                    "waiting for core {}'s dpc runner failed: {}",
                    target_cpu,
                    Status::result_into_raw(dpc_status),
                );
            }
        });

        extern "C" fn worker_entry(arg: *mut c_void) -> i32 {
            // SAFETY: `arg` points to `state`, which outlives all workers via `cleanup_threads`.
            let s = unsafe { &*arg.cast::<State>() };
            while !s.stop.load(Ordering::Relaxed) {
                s.worker_iterations.fetch_add(1, Ordering::Relaxed);
                thread::r#yield();
            }
            0
        }

        for slot in &state.workers {
            let worker = unwrap_ok!(
                // SAFETY: `c"mp-hotplug-affinity-worker"` is a valid NUL-terminated C string,
                // `worker_entry` only accesses `state` via shared reference, blocking is permitted,
                // no `ChainLockTransaction` is active, and `cleanup_threads` joins each worker
                // before `state` goes out of scope.
                unsafe {
                    thread::create(c"mp-hotplug-affinity-worker".as_ptr(), worker_entry, state_ptr)
                },
                "worker create failed"
            );
            // SAFETY: `worker` was just created and has not been resumed, destroyed, or joined yet,
            // and no spinlocks, scheduler queue locks, or `ChainLockTransaction` are held.
            unsafe {
                let _ = worker.set_soft_cpu_affinity(cpu_num_to_mask(target_cpu));
                worker.resume();
            }
            slot.store(worker.as_raw(), Ordering::Relaxed);
        }

        extern "C" fn mutator_entry(arg: *mut c_void) -> i32 {
            // SAFETY: `arg` points to `state`, which outlives `mutator` via `cleanup_threads`.
            let s = unsafe { &*arg.cast::<State>() };
            let target_mask: cpu_mask_t = cpu_num_to_mask(s.target_cpu);
            let boot_or_target: cpu_mask_t = cpu_num_to_mask(BOOT_CPU_ID) | target_mask;
            let mut step: u64 = 0;
            while !s.stop.load(Ordering::Relaxed) {
                for worker in &s.workers {
                    let raw = worker.load(Ordering::Relaxed);
                    // SAFETY: All `s.workers` slots were populated with valid `ThreadPtr`s before
                    // `mutator` was created and remain alive until `cleanup_threads` joins
                    // `mutator` before joining any worker.
                    let w = unsafe { ThreadPtr::from_raw(raw) }.unwrap();
                    let soft_mask = if (step & 1) != 0 { target_mask } else { CPU_MASK_ALL };
                    let hard_mask = if (step & 2) != 0 { boot_or_target } else { CPU_MASK_ALL };
                    // SAFETY: `w` remains alive until `mutator` is joined, and no thread lock,
                    // scheduler queue lock, or `ChainLockTransaction` is held.
                    unsafe {
                        let _ = w.set_soft_cpu_affinity(soft_mask);
                        let _ = w.set_cpu_affinity(hard_mask);
                    }
                    s.affinity_updates.fetch_add(1, Ordering::Relaxed);
                }
                step += 1;
                thread::r#yield();
            }
            0
        }

        let mutator_thread = unwrap_ok!(
            // SAFETY: `c"mp-hotplug-affinity-mutator"` is a valid NUL-terminated C string,
            // `mutator_entry` only accesses `state` via shared reference, blocking is permitted, no
            // `ChainLockTransaction` is active, and `cleanup_threads` joins `mutator` before
            // `state` goes out of scope.
            unsafe {
                thread::create(c"mp-hotplug-affinity-mutator".as_ptr(), mutator_entry, state_ptr)
            },
            "mutator create failed"
        );
        // SAFETY: `mutator_thread` was just created and has not been resumed, destroyed, or joined
        // yet, and no spinlocks, scheduler queue locks, or `ChainLockTransaction` are held.
        unsafe {
            let _ = mutator_thread.set_cpu_affinity(cpu_num_to_mask(BOOT_CPU_ID));
            mutator_thread.resume();
        }
        mutator.set(Some(mutator_thread));

        const UNPLUG_CYCLES: i32 = 20;
        for _ in 0..UNPLUG_CYCLES {
            let _ = sleep_relative(DurationMono::from_millis(1));
            assert_ok!(
                mp::unplug_cpu_mask(cpu_num_to_mask(target_cpu), ZX_TIME_INFINITE),
                "unplugging core failed"
            );
            assert_ok!(wait_for_cpu_offline(target_cpu), "waiting for core to go offline failed");
            assert_ok!(hotplug_core(target_cpu), "hotplugging core failed");
            wait_for_cpu_active(target_cpu);
            // Unplug shuts down DPC threads, which start after the core becomes active.
            assert_ok!(
                // SAFETY: Runs after `LK_INIT_LEVEL_THREADING` in normal thread context where
                // blocking is permitted with interrupts enabled and no spinlocks, thread list
                // lock, scheduler queue locks, or active `ChainLockTransaction` held.
                unsafe { wait_for_cpu_dpc_runner(target_cpu) },
                "waiting for core's dpc runner failed"
            );
        }

        cleanup_threads.call();
        expect_gt!(state.worker_iterations.load(Ordering::Relaxed), 0u64);
        expect_gt!(state.affinity_updates.load(Ordering::Relaxed), 0u64);
    }
}
