// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

/// Platform suspend tests.
#[unittest::suite(name = "platform_suspend_tests")]
mod tests {
    #[cfg(target_arch = "aarch64")]
    use crate::arch_rs::arm64::Arm64PmuSetup;
    use crate::arch_rs::{InterruptDisableGuard, curr_cpu_num};
    use crate::kconcurrent::{IRQ_SAVE_OPTION, clt_tag, single_chain_lock_guard_owned};
    use crate::kernel::auto_preempt_disabler::AutoPreemptDisabler;
    use crate::kernel::event::Event;
    use crate::kernel::mp::{self, MpIpiTarget, cpu_num_to_mask};
    use crate::kernel::scheduler::{peek_active_mask, peek_deep_suspend_mask, peek_is_active};
    use crate::kernel::scheduler_state::ThreadStateKind;
    use crate::kernel::thread::{self, DEFAULT_PRIORITY, ThreadPtr, sleep_relative};
    use crate::kernel::timer::{Timer, ZX_CLOCK_MONOTONIC};
    use crate::kernel::types::{
        BOOT_CPU_ID, INVALID_CPU, cpu_num_t, highest_cpu_set, remove_cpu_from_mask,
    };
    use crate::pdev_power::PowerCpuState;
    use crate::platform_rs::power::{
        PlatformAllowDomainPowerDown, platform_get_cpu_state, platform_resume_off_cpu,
        platform_supports_suspend_cpu, platform_supports_suspend_off_cpu,
        platform_supports_suspend_system, platform_suspend_cpu, platform_suspend_off_cpu,
        platform_suspend_off_cpu_refuse_for_testing, platform_suspend_system,
    };
    use crate::platform_rs::timer::{
        DurationBoot, DurationMono, InstantMono, current_boot_time, current_mono_time, zx_sec,
    };
    use crate::thread_sampler::THREAD_SAMPLER;
    use core::ffi::{CStr, c_void};
    use core::marker::PhantomData;
    use core::pin::Pin;
    use core::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicU32, Ordering};
    use kprint::kprintln;
    use pin_init::stack_pin_init;
    use unittest::{
        assert_eq, assert_err, assert_ok, assert_true, expect_eq, expect_err, expect_false,
        expect_ne, expect_ok, expect_true, subtest, unwrap_ok,
    };
    use zx_status::Status;
    use zx_types::{ZX_OK, ZX_TIME_INFINITE, zx_sampler_config_t};

    /// Creates two worker threads pinned to `cpu_a` and `cpu_b` and resumes both only if both
    /// succeed, forgetting `a` if creating `b` fails.
    ///
    /// # Safety
    ///
    /// - `entry_a` and `entry_b` must be safe to run on kernel-only worker threads with `args.0`
    ///   and `args.1` (and must neither detach their thread nor change their own CPU affinity).
    /// - `cpu_a` and `cpu_b` must be valid active CPU numbers.
    /// - Must be called in post-threading context where blocking is permitted with no thread lock,
    ///   scheduler queue lock, spinlock, or active `ChainLockTransaction` held.
    unsafe fn start_worker_pair(
        name_a: &'static CStr,
        entry_a: extern "C" fn(*mut c_void) -> i32,
        cpu_a: cpu_num_t,
        name_b: &'static CStr,
        entry_b: extern "C" fn(*mut c_void) -> i32,
        cpu_b: cpu_num_t,
        args: (*mut c_void, *mut c_void),
    ) -> Result<(ThreadPtr, ThreadPtr), Status> {
        // SAFETY: `name_a` is a static `CStr`; `entry_a`, `args.0`, and context preconditions are
        // forwarded from the caller.
        let a = unsafe {
            thread::create_with_priority(name_a.as_ptr(), entry_a, args.0, DEFAULT_PRIORITY)
        }?;
        // SAFETY: `name_b` is a static `CStr`; `entry_b`, `args.1`, and context preconditions are
        // forwarded from the caller.
        let b = match unsafe {
            thread::create_with_priority(name_b.as_ptr(), entry_b, args.1, DEFAULT_PRIORITY)
        } {
            Ok(b) => b,
            Err(err) => {
                // SAFETY: `a` is an unresumed `Initial` thread not used afterwards.
                unsafe { a.forget() };
                return Err(err);
            }
        };
        // SAFETY: `a` and `b` are newly created, non-destroyed `Thread`s with no locks or
        // `ChainLockTransaction` held.
        unsafe {
            a.set_cpu_affinity(cpu_num_to_mask(cpu_a));
            b.set_cpu_affinity(cpu_num_to_mask(cpu_b));
        }
        // SAFETY: `a` and `b` are non-idle, non-detached `Initial` threads with no spinlocks or
        // `ChainLockTransaction` held.
        unsafe {
            a.resume();
            b.resume();
        }
        Ok((a, b))
    }

    /// Runs `f` on a freshly spawned kernel-only worker thread (no user `VmAspace` attached).
    ///
    /// # Safety
    ///
    /// Must be called in post-threading context where blocking is permitted, with no thread lock,
    /// scheduler queue lock, spinlock, or active `ChainLockTransaction` held.
    unsafe fn run_on_kernel_thread<R: Send, F: FnOnce() -> R + Send>(
        name: &'static CStr,
        f: F,
    ) -> Result<R, Status> {
        struct Task<F, R> {
            op: Option<F>,
            result: Option<R>,
        }

        extern "C" fn entry<F: FnOnce() -> R, R>(arg_ptr: *mut c_void) -> i32 {
            // SAFETY: `arg_ptr` points to `task` on the caller's stack, exclusively accessed by
            // this thread until `t.join` returns below.
            let task = unsafe { &mut *arg_ptr.cast::<Task<F, R>>() };
            if let Some(op) = task.op.take() {
                task.result = Some(op());
            }
            0
        }

        let mut task = Task { op: Some(f), result: None };
        let task_ptr = core::ptr::from_mut(&mut task).cast::<c_void>();
        // SAFETY: `name` is a static `CStr`, `task` outlives the worker thread (joined below), and
        // context preconditions are forwarded from the caller.
        let t = unsafe {
            thread::create_with_priority(name.as_ptr(), entry::<F, R>, task_ptr, DEFAULT_PRIORITY)
        }?;
        // SAFETY: `t` is a newly created, non-idle, non-detached `Thread` with no locks held.
        unsafe { t.resume() };
        // SAFETY: `t` is a live, non-detached worker thread joined only here with `INFINITE`.
        let _ = unsafe { t.join(InstantMono::INFINITE) }
            .expect("uninterruptible infinite join on non-detached thread cannot fail");
        Ok(task.result.expect("worker entry always populates result"))
    }

    /// Pins the current thread to `cpu` and returns a `!Send + !Sync` guard that restores its
    /// previous affinity.
    ///
    /// # Safety
    ///
    /// Must be called in post-threading context with no thread lock, scheduler queue lock, or
    /// active `ChainLockTransaction` held on entry or when the guard drops on this same thread.
    unsafe fn pin_current_to_cpu(cpu: cpu_num_t) -> zr::Deferred<impl FnOnce()> {
        // SAFETY: Caller guarantees post-threading context with no locks or transaction held.
        let current = unsafe { ThreadPtr::current() };
        // SAFETY: `current` is live and the caller guarantees no locks or transaction held.
        let previous_affinity = unsafe { current.set_cpu_affinity(cpu_num_to_mask(cpu)) };
        let not_send_sync: PhantomData<*mut ()> = PhantomData;
        zr::defer(move || {
            let _not_send_sync = not_send_sync;
            // SAFETY: Runs on the same thread in post-threading context with no locks or
            // transaction held.
            let current = unsafe { ThreadPtr::current() };
            // SAFETY: `current` is live and no locks or transaction are held.
            unsafe { current.set_cpu_affinity(previous_affinity) };
        })
    }

    /// Selects `(cpu_a, cpu_b)` from active CPUs (`BOOT_CPU_ID` as `cpu_b`, a secondary as
    /// `cpu_a`).
    fn select_secondary_and_boot_cpu() -> Result<Option<(cpu_num_t, cpu_num_t)>, Status> {
        let mut active_cpus = peek_active_mask();
        if active_cpus.count_ones() <= 1 {
            return Ok(None);
        }
        if (active_cpus & cpu_num_to_mask(BOOT_CPU_ID)) == 0 {
            return Err(Status::BAD_STATE);
        }
        let cpu_b: cpu_num_t = BOOT_CPU_ID;
        active_cpus &= !cpu_num_to_mask(BOOT_CPU_ID);
        let cpu_a: cpu_num_t = remove_cpu_from_mask(&mut active_cpus);
        Ok(Some((cpu_a, cpu_b)))
    }

    /// Verifies that `platform_suspend_cpu` fails with `Status::NOT_SUPPORTED` when unsupported.
    #[test]
    fn cpu_suspend_not_supported() {
        if platform_supports_suspend_cpu() {
            kprintln!("platform_suspend_cpu is supported, skipping test");
            return true;
        }

        let suspend = || {
            let _apd = AutoPreemptDisabler::new();
            let _irqd = InterruptDisableGuard::new();
            // SAFETY: Runs on a freshly spawned kernel-only worker thread with preemption and
            // interrupts disabled.
            unsafe { platform_suspend_cpu(PlatformAllowDomainPowerDown::No) }
        };
        // SAFETY: Normal post-threading test context with no locks or `ChainLockTransaction` held.
        let status = unwrap_ok!(
            unsafe { run_on_kernel_thread(c"cpu_suspend_not_supported", suspend) },
            "failed to create worker thread"
        );
        assert_err!(status, Status::NOT_SUPPORTED);
    }

    /// Verifies that `platform_suspend_cpu` returns promptly when an IPI is already pending.
    #[test]
    fn cpu_suspend_pending_ipi() {
        if !platform_supports_suspend_cpu() {
            kprintln!("platform_suspend_cpu is not supported, skipping test");
            return true;
        }

        let suspend = || {
            let _apd = AutoPreemptDisabler::new();
            let _irqd = InterruptDisableGuard::new();
            let curr_cpu = curr_cpu_num();

            // Pend an interrupt to ourselves to ensure that `platform_suspend_cpu` returns
            // quickly.
            mp::interrupt(MpIpiTarget::Mask, cpu_num_to_mask(curr_cpu));

            // SAFETY: Runs on a freshly spawned kernel-only worker thread with preemption and
            // interrupts disabled.
            unsafe { platform_suspend_cpu(PlatformAllowDomainPowerDown::No) }
        };
        // SAFETY: Normal post-threading test context with no locks or `ChainLockTransaction` held.
        let status = unwrap_ok!(
            unsafe { run_on_kernel_thread(c"cpu_suspend_pending_ipi", suspend) },
            "failed to create worker thread"
        );
        assert_ok!(status);
    }

    /// Verifies that one CPU can wake another suspended CPU via an IPI.
    #[test]
    fn cpu_suspend_one_wakes_another() {
        // This test creates two threads, A and B. Each on their own CPU. A will suspend and wait
        // to be woken by B. B will wait to observe that A has suspended before waking it via IPI.
        // Because A might wake from suspend due to a stray interrupt, we retry the test until it
        // succeeds, an error occurs or the timeout has elapsed.
        const TIMEOUT: DurationBoot = DurationBoot(zx_sec(10));

        if !platform_supports_suspend_cpu() {
            kprintln!("platform_suspend_cpu is not supported, skipping test");
            return true;
        }

        // First, select the CPU that will wake the other. Choose the boot CPU because we know it
        // must be active and because we want the suspending CPU to be one of the secondaries since
        // they receive fewer (if any) hardware interrupts (SPIs).
        let Some((cpu_a, cpu_b)) = unwrap_ok!(select_secondary_and_boot_cpu()) else {
            kprintln!("not enough active CPUs, skipping test");
            return true;
        };

        enum State {
            Ready = 0,
            Suspending = 1,
            Done = 2,
        }

        struct Arg {
            target: cpu_num_t,
            /// Single-variable monotonic state (`Ready` -> `Suspending` -> `Done`);
            /// `Release`/`Acquire` suffices without `SeqCst`.
            target_state: AtomicU32,
        }

        extern "C" fn a_entry(arg_ptr: *mut c_void) -> i32 {
            // SAFETY: `arg_ptr` points to `arg` on the caller's stack, which outlives both worker
            // threads (both are joined before `arg` drops).
            let arg = unsafe { &*arg_ptr.cast::<Arg>() };

            let _apd = AutoPreemptDisabler::new();
            let _irqd = InterruptDisableGuard::new();

            arg.target_state.store(State::Suspending as u32, Ordering::Release);
            // SAFETY: Runs on a kernel-only worker thread with preemption and interrupts disabled.
            let status = unsafe { platform_suspend_cpu(PlatformAllowDomainPowerDown::No) };
            arg.target_state.store(State::Done as u32, Ordering::Release);

            Status::result_into_raw(status)
        }

        extern "C" fn b_entry(arg_ptr: *mut c_void) -> i32 {
            // SAFETY: `arg_ptr` points to `arg` on the caller's stack, which outlives both worker
            // threads (both are joined before `arg` drops).
            let arg = unsafe { &*arg_ptr.cast::<Arg>() };

            // Wait until the target reports that it's about to suspend.
            let mut reported = arg.target_state.load(Ordering::Acquire);
            while reported == State::Ready as u32 {
                libarch::r#yield();
                reported = arg.target_state.load(Ordering::Acquire);
            }

            if reported == State::Suspending as u32 {
                // Wait a short amount of time, see that the thread is still suspended,
                // then wake it.
                let _ = sleep_relative(DurationMono::from_micros(200));
                if arg.target_state.load(Ordering::Acquire) == State::Suspending as u32 {
                    mp::interrupt(MpIpiTarget::Mask, cpu_num_to_mask(arg.target));
                    return ZX_OK;
                }
            }

            // Somehow the CPU must have returned from suspend.
            Status::BAD_STATE.into_raw()
        }

        // Run this thread on CPU B for the duration of the test. Otherwise, this thread may be
        // running on CPU A when it resumes thread A. If thread A then preempts it, this thread is
        // stuck in CPU A's run queue and cannot start thread B until CPU A wakes for some other
        // reason (e.g. the preemption timer), at which point thread A has already returned and the
        // attempt is wasted.
        // SAFETY: Normal post-threading test context with no locks or `ChainLockTransaction` held.
        let _restore_affinity = unsafe { pin_current_to_cpu(cpu_b) };
        assert_eq!(cpu_b, curr_cpu_num());

        let start = current_boot_time();
        let mut attempt: usize = 0;
        while current_boot_time() - start < TIMEOUT {
            kprintln!("attempt {}", attempt);
            attempt += 1;

            let arg = Arg { target: cpu_a, target_state: AtomicU32::new(State::Ready as u32) };
            let arg_ptr = core::ptr::from_ref(&arg).cast::<c_void>().cast_mut();

            // Create both threads before resuming either so that, if creating one fails, the
            // other is not left suspended on `cpu_a` with no thread B to wake it.
            // SAFETY: `arg` outlives both worker threads (joined below), `cpu_a`/`cpu_b` are
            // active CPUs, and blocking is permitted with no locks or `ChainLockTransaction` held.
            let pair = unsafe {
                start_worker_pair(
                    c"one_wakes_another-a",
                    a_entry,
                    cpu_a,
                    c"one_wakes_another-b",
                    b_entry,
                    cpu_b,
                    (arg_ptr, arg_ptr),
                )
            };
            let (a, b) = unwrap_ok!(pair);

            // SAFETY: `a` is a live, non-detached worker thread joined only here with `INFINITE`.
            let a_ret = unsafe { a.join(InstantMono::INFINITE) }
                .expect("uninterruptible infinite join on non-detached thread cannot fail");
            // Join `b` before checking `a_ret` so `arg` outlives `b` on failure too (`a_entry`
            // unconditionally stores `State::Done` before exiting, so `b_entry` finishes too).
            // SAFETY: `b` is a live, non-detached worker thread joined only here with `INFINITE`.
            let b_ret = unsafe { b.join(InstantMono::INFINITE) }
                .expect("uninterruptible infinite join on non-detached thread cannot fail");
            assert_ok!(Status::ok(a_ret));
            let b_status = Status::ok(b_ret);

            // Perhaps CPU-A woke from suspend early. Try again.
            if b_status == Err(Status::BAD_STATE) {
                continue;
            }

            assert_ok!(b_status);
            return true;
        }

        kprintln!("failed to complete successfully before timeout");
        assert_true!(false);
    }

    /// Verifies that a CPU does not lose a pending IPI when it suspends and resumes.
    #[test]
    fn cpu_suspend_sync_exec() {
        // Thread A, on CPU A, disables interrupts and waits for thread B, on the boot CPU, to start
        // an `mp::sync_exec` targeting CPU A. Thread A then suspends CPU A. The resulting generic
        // IPI is either already pending when CPU A suspends or it wakes CPU A. Either way, it must
        // still be pending when CPU A resumes so that the task runs once thread A re-enables
        // interrupts. Otherwise, thread B's `mp::sync_exec` would not return.
        //
        // Note, this test only exercises the resume path that reinitializes the CPU's interrupt
        // state on platforms where suspending a CPU may power it down.
        const TIMEOUT: DurationMono = DurationMono::from_seconds(10);

        if !platform_supports_suspend_cpu() {
            kprintln!("platform_suspend_cpu is not supported, skipping test");
            return true;
        }

        // As in `cpu_suspend_one_wakes_another`, thread B runs on the boot CPU and thread A runs on
        // one of the secondaries.
        let Some((cpu_a, cpu_b)) = unwrap_ok!(select_secondary_and_boot_cpu()) else {
            kprintln!("not enough active CPUs, skipping test");
            return true;
        };

        #[fbl::ref_counted]
        #[derive(fbl::Recyclable)]
        #[repr(C)]
        struct Arg {
            target: cpu_num_t,
            /// Set by thread A once interrupts are disabled (`Release`/`Acquire` handoff).
            ready: AtomicBool,
            /// Set by thread B just before `mp::sync_exec` (`Release`/`Acquire` handoff).
            sending: AtomicBool,
        }

        extern "C" fn a_entry(arg_ptr: *mut c_void) -> i32 {
            // SAFETY: `arg_ptr` is an owned raw `fbl::RefPtr<Arg>` from `into_raw`.
            let arg = unsafe { fbl::RefPtr::from_raw(arg_ptr.cast::<Arg>()) };

            let status = {
                let _apd = AutoPreemptDisabler::new();
                let _irqd = InterruptDisableGuard::new();

                arg.ready.store(true, Ordering::Release);
                while !arg.sending.load(Ordering::Acquire) {
                    libarch::r#yield();
                }
                // SAFETY: Runs on a kernel-only worker thread with preemption and interrupts
                // disabled.
                unsafe { platform_suspend_cpu(PlatformAllowDomainPowerDown::No) }
            };
            // Drop `arg` after `_irqd` and `_apd` so any final `RefPtr` deallocation runs with
            // preemption and interrupts enabled.
            drop(arg);
            Status::result_into_raw(status)
        }

        extern "C" fn b_entry(arg_ptr: *mut c_void) -> i32 {
            let target = {
                // SAFETY: `arg_ptr` is an owned raw `fbl::RefPtr<Arg>` from `into_raw`.
                let arg = unsafe { fbl::RefPtr::from_raw(arg_ptr.cast::<Arg>()) };
                while !arg.ready.load(Ordering::Acquire) {
                    libarch::r#yield();
                }
                let target = arg.target;
                arg.sending.store(true, Ordering::Release);
                target
            };

            // `arg` is dropped above so this thread releases its `RefPtr` before `mp::sync_exec`,
            // which may block indefinitely on IPI loss.
            // SAFETY: `MpIpiTarget::Mask` does not require interrupts to be disabled.
            unsafe { mp::sync_exec(MpIpiTarget::Mask, cpu_num_to_mask(target), || {}) };
            ZX_OK
        }

        // Run this thread on CPU B for the duration of the test. Otherwise, this thread may be
        // running on CPU A when it resumes thread A. If thread A then preempts it before it has
        // resumed thread B, thread A would spin, with interrupts disabled, waiting for thread B,
        // which this thread can no longer resume because it is stuck in CPU A's run queue. CPU A
        // would make no progress until another CPU happened to steal this thread, and the lockup
        // detector would report CPU A.
        // SAFETY: Normal post-threading test context with no locks or `ChainLockTransaction` held.
        let _restore_affinity = unsafe { pin_current_to_cpu(cpu_b) };
        assert_eq!(cpu_b, curr_cpu_num());

        let arg = unwrap_ok!(fbl::make_ref_counted!(Arg {
            target: cpu_a,
            ready: AtomicBool::new(false),
            sending: AtomicBool::new(false),
        }));
        let arg_a = fbl::RefPtr::into_raw(arg.clone()).cast::<c_void>().cast_mut();
        let arg_b = fbl::RefPtr::into_raw(arg).cast::<c_void>().cast_mut();

        // Create both threads before resuming either so that, if creating one fails, the other is
        // not left running (e.g. thread A spinning forever on CPU A with interrupts disabled).
        // SAFETY: `arg_a` and `arg_b` are owned `fbl::RefPtr<Arg>`s (reclaimed on `Err` below),
        // `cpu_a`/`cpu_b` are active CPUs, and blocking is permitted with no locks held.
        let pair = unsafe {
            start_worker_pair(
                c"suspend_sync_exec-a",
                a_entry,
                cpu_a,
                c"suspend_sync_exec-b",
                b_entry,
                cpu_b,
                (arg_a, arg_b),
            )
        };
        let (a, b) = unwrap_ok!(pair.inspect_err(|_| {
            // SAFETY: `start_worker_pair` never runs entry points on `Err`, so `arg_a`/`arg_b`
            // remain unconsumed owned `fbl::RefPtr<Arg>` references.
            drop(unsafe { fbl::RefPtr::from_raw(arg_a.cast::<Arg>()) });
            // SAFETY: As above for `arg_b`.
            drop(unsafe { fbl::RefPtr::from_raw(arg_b.cast::<Arg>()) });
        }));

        // SAFETY: `a` is a live, non-detached worker thread joined only here with `INFINITE`.
        let a_ret = unsafe { a.join(InstantMono::INFINITE) }
            .expect("uninterruptible infinite join on non-detached thread cannot fail");
        let mut detach_b = zr::defer(move || {
            // SAFETY: `b` is a live, non-detached thread not joined or detached elsewhere and no
            // locks or `ChainLockTransaction` are held.
            let _ = unsafe { b.detach() };
        });
        assert_ok!(Status::ok(a_ret));

        // If the IPI was lost, thread B's `mp::sync_exec` does not return (at least not until some
        // later generic IPI targets CPU A). Fail rather than hang in that case.
        // SAFETY: `b` is a live, non-detached worker thread joined only here with no locks held.
        let b_join = unsafe { b.join(current_mono_time() + TIMEOUT) };
        let b_ret = unwrap_ok!(b_join);
        detach_b.cancel();
        let b_status = Status::ok(b_ret);
        assert_ok!(b_status);
    }

    /// Unplugs secondary CPUs, runs `platform_suspend_system` on a fresh kernel-only thread on
    /// `BOOT_CPU_ID`, and restores secondary CPUs and thread affinity before returning.
    ///
    /// # Safety
    ///
    /// Must be called in post-threading context where blocking is permitted, with no thread lock,
    /// scheduler queue lock, spinlock, or active `ChainLockTransaction` held.
    unsafe fn run_system_suspend_test(
        name: &'static CStr,
        pend_ipi: bool,
        expected: Result<(), Status>,
    ) -> bool {
        (subtest!(|| {
            if cfg!(target_arch = "riscv64") {
                // TODO(https://fxbug.dev/42086046): Re-enable when RISC-V supports CPU hotplug.
                kprintln!("skipping test, hotplug only supported on x64 and arm64");
                return true;
            }

            // SAFETY: Caller guarantees post-threading context with no locks or transaction held;
            // `_restore_cpus` drops before `_restore_affinity` so CPUs return before affinity does.
            let _restore_affinity = unsafe { pin_current_to_cpu(BOOT_CPU_ID) };
            assert_eq!(BOOT_CPU_ID, curr_cpu_num());

            let online_before = mp::get_online_mask();
            let _restore_cpus = zr::defer(move || {
                let to_hotplug = online_before & !mp::get_online_mask();
                if to_hotplug != 0 {
                    let status = mp::hotplug_cpu_mask(to_hotplug);
                    assert!(
                        status.is_ok(),
                        "mp::hotplug_cpu_mask({:#x}) failed: {}",
                        to_hotplug,
                        Status::result_into_raw(status),
                    );
                    // Bound the wait so that a CPU which fails to come back produces a clear
                    // failure rather than a hang. Subsequent tests could not run correctly without
                    // it anyway.
                    let deadline = current_mono_time() + DurationMono::from_seconds(10);
                    while (mp::get_online_mask() & to_hotplug) != to_hotplug
                        || (peek_active_mask() & to_hotplug) != to_hotplug
                    {
                        assert!(
                            current_mono_time() < deadline,
                            "timed out waiting for CPUs {:#x} to come online \
                             (online {:#x}, active {:#x})",
                            to_hotplug,
                            mp::get_online_mask(),
                            peek_active_mask(),
                        );
                        let _ = sleep_relative(DurationMono::from_micros(200));
                    }
                }
            });

            let secondaries = online_before & !cpu_num_to_mask(BOOT_CPU_ID);
            if secondaries != 0 {
                assert_ok!(mp::unplug_cpu_mask(secondaries, ZX_TIME_INFINITE));
            }
            assert_eq!(cpu_num_to_mask(BOOT_CPU_ID), mp::get_online_mask());

            let suspend = || {
                let _apd = AutoPreemptDisabler::new();
                let curr_cpu = curr_cpu_num();
                if curr_cpu != BOOT_CPU_ID {
                    return (curr_cpu, Err(Status::BAD_STATE));
                }
                let _irqd = InterruptDisableGuard::new();
                if pend_ipi {
                    // Pend an interrupt to ourselves to ensure that `platform_suspend_system`
                    // returns quickly.
                    mp::interrupt(MpIpiTarget::Mask, cpu_num_to_mask(curr_cpu));
                }
                // SAFETY: Runs on a freshly spawned kernel-only worker thread on `BOOT_CPU_ID`
                // while all secondaries are unplugged, with preemption and interrupts disabled.
                let status = unsafe { platform_suspend_system() };
                (curr_cpu, status)
            };
            // SAFETY: Context preconditions are forwarded from `run_system_suspend_test`.
            let (curr_cpu, status) = unwrap_ok!(
                unsafe { run_on_kernel_thread(name, suspend) },
                "failed to create worker thread"
            );
            assert_eq!(BOOT_CPU_ID, curr_cpu);
            match expected {
                Ok(()) => {
                    assert_ok!(status);
                }
                Err(err) => {
                    assert_err!(status, err);
                }
            }
        }))()
    }

    /// Verifies that `platform_suspend_system` fails with `Status::NOT_SUPPORTED` when unsupported.
    #[test]
    fn system_suspend_not_supported() {
        // Secondary CPUs are unplugged so that all of `platform_suspend_system`'s preconditions are
        // met.
        if platform_supports_suspend_system() {
            kprintln!("platform_suspend_system is supported, skipping test");
            return true;
        }

        // SAFETY: Normal post-threading test context with no locks or `ChainLockTransaction` held.
        let ok = unsafe {
            run_system_suspend_test(
                c"system_suspend_not_supported",
                false,
                Err(Status::NOT_SUPPORTED),
            )
        };
        assert_true!(ok);
    }

    /// Verifies that `platform_suspend_system` returns promptly when an IPI is already pending.
    #[test]
    fn system_suspend_pending_ipi() {
        if !platform_supports_suspend_system() {
            kprintln!("platform_suspend_system is not supported, skipping test");
            return true;
        }

        // SAFETY: Normal post-threading test context with no locks or `ChainLockTransaction` held.
        let ok = unsafe { run_system_suspend_test(c"system_suspend_pending_ipi", true, Ok(())) };
        assert_true!(ok);
    }

    /// Runs `f` on a freshly spawned kernel-only worker thread pinned to `cpu`.
    ///
    /// # Safety
    ///
    /// As for [`run_on_kernel_thread`], `cpu` must be a valid active CPU number, and `f` must not
    /// return with any thread lock, scheduler queue lock, or `ChainLockTransaction` held.
    unsafe fn run_on_cpu<R: Send, F: FnOnce() -> R + Send>(
        name: &'static CStr,
        cpu: cpu_num_t,
        f: F,
    ) -> Result<R, Status> {
        let pinned = move || {
            // SAFETY: Runs on a freshly spawned worker thread in post-threading context with no
            // locks or `ChainLockTransaction` held, here and (per the caller) when `f` returns.
            let _restore_affinity = unsafe { pin_current_to_cpu(cpu) };
            f()
        };
        // SAFETY: Context preconditions are forwarded from the caller.
        unsafe { run_on_kernel_thread(name, pinned) }
    }

    /// Creates a worker thread pinned to `cpu` and resumes it.
    ///
    /// # Safety
    ///
    /// - `entry` must be safe to run on a kernel-only worker thread with `arg` (and must neither
    ///   detach its thread nor change its own CPU affinity).
    /// - `cpu` must be a valid active CPU number.
    /// - Must be called in post-threading context where blocking is permitted with no thread lock,
    ///   scheduler queue lock, spinlock, or active `ChainLockTransaction` held.
    unsafe fn start_worker_on_cpu(
        name: &'static CStr,
        entry: extern "C" fn(*mut c_void) -> i32,
        cpu: cpu_num_t,
        arg: *mut c_void,
    ) -> Result<ThreadPtr, Status> {
        // SAFETY: `name` is a static `CStr`; `entry`, `arg`, and context preconditions are
        // forwarded from the caller.
        let t =
            unsafe { thread::create_with_priority(name.as_ptr(), entry, arg, DEFAULT_PRIORITY) }?;
        // SAFETY: `t` is a newly created, non-destroyed `Thread` with no locks or
        // `ChainLockTransaction` held.
        unsafe { t.set_cpu_affinity(cpu_num_to_mask(cpu)) };
        // SAFETY: `t` is a non-idle, non-detached `Initial` thread with no spinlocks or
        // `ChainLockTransaction` held.
        unsafe { t.resume() };
        Ok(t)
    }

    /// How long the `cpu_off_*` tests wait for something another CPU does before they give up.
    const CPU_OFF_TIMEOUT: DurationMono = DurationMono::from_seconds(10);

    /// How often the `cpu_off_*` tests look while they wait.
    const CPU_OFF_POLL_INTERVAL: DurationMono = DurationMono::from_micros(200);

    /// Polls until `condition` holds. Returns false if it does not within [`CPU_OFF_TIMEOUT`].
    fn wait_until(mut condition: impl FnMut() -> bool) -> bool {
        let deadline = current_mono_time() + CPU_OFF_TIMEOUT;
        loop {
            if condition() {
                return true;
            }
            if current_mono_time() >= deadline {
                return false;
            }
            let _ = sleep_relative(CPU_OFF_POLL_INTERVAL);
        }
    }

    /// Returns whether `thread` is blocked.
    ///
    /// # Safety
    ///
    /// `thread` must point to a live `Thread` that is not joined or destroyed while this runs, and
    /// the caller must not hold any locks or an active `ChainLockTransaction`.
    unsafe fn is_blocked(thread: ThreadPtr) -> bool {
        // SAFETY: The caller guarantees that `thread` stays live while this runs, and
        // `thread_ref` does not outlive this function.
        let thread_ref = unsafe { thread.as_ref() };
        single_chain_lock_guard_owned!(
            guard,
            thread_ref,
            IRQ_SAVE_OPTION,
            clt_tag!("platform_suspend_tests_is_blocked")
        );
        guard.proof().state() == ThreadStateKind::Blocked
    }

    /// Returns a secondary CPU that is online and active, if there is one.
    fn pick_secondary_cpu() -> Option<cpu_num_t> {
        let candidates = mp::get_online_mask() & peek_active_mask() & !cpu_num_to_mask(BOOT_CPU_ID);
        if candidates == 0 { None } else { Some(highest_cpu_set(candidates)) }
    }

    /// Returns true iff the platform reports `cpu`'s power state as `want`.
    fn cpu_state_is(cpu: cpu_num_t, want: PowerCpuState) -> bool {
        platform_get_cpu_state(cpu) == Ok(want)
    }

    /// Calls `platform_suspend_off_cpu` on a worker thread pinned to `cpu`, the way its contract
    /// requires, and returns its result.
    ///
    /// # Safety
    ///
    /// As for [`run_on_cpu`], and `cpu` must be a secondary CPU that nothing unplugs meanwhile.
    unsafe fn suspend_off_cpu_on(
        name: &'static CStr,
        cpu: cpu_num_t,
    ) -> Result<Result<(), Status>, Status> {
        let suspend = || {
            let _apd = AutoPreemptDisabler::new();
            let _irqd = InterruptDisableGuard::new();
            // SAFETY: Runs on a freshly spawned kernel-only worker thread pinned to a secondary
            // CPU, with preemption and interrupts disabled, outside of any `mp::sync_exec` task.
            // The caller keeps the CPU from being unplugged, and nothing starts it.
            unsafe { platform_suspend_off_cpu() }
        };
        // SAFETY: Context preconditions are forwarded from the caller, and `suspend` returns
        // with no locks held.
        unsafe { run_on_cpu(name, cpu, suspend) }
    }

    /// Returns the CPU that a new worker thread pinned to `cpu` runs on after sleeping, which
    /// takes a timer interrupt.
    ///
    /// # Safety
    ///
    /// As for [`run_on_cpu`].
    unsafe fn sleep_then_report_cpu_on(
        name: &'static CStr,
        cpu: cpu_num_t,
    ) -> Result<cpu_num_t, Status> {
        let sleep_then_report = || {
            let _ = sleep_relative(DurationMono::from_millis(1));
            curr_cpu_num()
        };
        // SAFETY: Context preconditions are forwarded from the caller, and `sleep_then_report`
        // returns with no locks held.
        unsafe { run_on_cpu(name, cpu, sleep_then_report) }
    }

    /// Verifies that `platform_suspend_off_cpu` fails with `NOT_SUPPORTED` when unsupported.
    #[test]
    fn cpu_off_not_supported() {
        if platform_supports_suspend_off_cpu() {
            kprintln!("platform_suspend_off_cpu is supported, skipping test");
            return true;
        }
        let Some(target) = pick_secondary_cpu() else {
            kprintln!("no secondary CPU, skipping test");
            return true;
        };

        // SAFETY: Normal post-threading test context with no locks or `ChainLockTransaction` held;
        // `target` is an active secondary CPU, and nothing unplugs it.
        let status = unwrap_ok!(
            unsafe { suspend_off_cpu_on(c"cpu_off_not_supported", target) },
            "failed to create worker thread"
        );
        assert_err!(status, Status::NOT_SUPPORTED);
        // SAFETY: Nothing else resumes, unplugs, or starts `target`.
        assert_err!(unsafe { platform_resume_off_cpu(target) }, Status::NOT_SUPPORTED);
        assert_true!(mp::is_cpu_online(target));
    }

    /// What the threads and the timer of `cpu_off_keeps_state` share.
    struct CpuOffArgs<'a> {
        target: cpu_num_t,

        /// Armed by thread A on `target` just before it powers off, to fire while `target` is
        /// off.
        timer: Pin<&'a Timer>,
        timer_deadline: AtomicI64,
        timer_fired_on: AtomicU32,

        /// Thread B, pinned to `target`, waits on this. Thread A signals it just before powering
        /// off, so that B sits ready in `target`'s run queue while `target` is off.
        wake_b: &'a Event,
        b_waiting: AtomicBool,
        b_ran_on: AtomicU32,

        /// The CPU thread A is on when `platform_suspend_off_cpu` returns.
        a_resumed_on: AtomicU32,
        /// Set once thread A is past `platform_suspend_off_cpu`, or has given up before it.
        a_done: AtomicBool,
    }

    /// Verifies that a CPU powered off and resumed in place keeps its timers and threads.
    #[test]
    fn cpu_off_keeps_state() {
        // Powers one secondary CPU off with `platform_suspend_off_cpu` and back on with
        // `platform_resume_off_cpu`. A timer armed on it and a thread made ready on it before it
        // powered off must both run on that same CPU afterwards, and not before. On arm64, its PMU
        // must also be set up again as it was at boot.
        if !platform_supports_suspend_off_cpu() {
            kprintln!("platform_suspend_off_cpu is not supported, skipping test");
            return true;
        }

        unsafe extern "C" fn timer_fired(_timer: *mut Timer, _now: i64, arg: *mut c_void) {
            // SAFETY: `arg` points to `args` on the test's stack, and the test cancels the timer
            // before `args` drops.
            let args = unsafe { &*arg.cast::<CpuOffArgs<'_>>() };
            args.timer_fired_on.store(curr_cpu_num(), Ordering::Release);
        }

        extern "C" fn b_entry(arg_ptr: *mut c_void) -> i32 {
            // SAFETY: `arg_ptr` points to `args` on the test's stack, which outlives both worker
            // threads (both are joined before `args` drops).
            let args = unsafe { &*arg_ptr.cast::<CpuOffArgs<'_>>() };
            args.b_waiting.store(true, Ordering::Release);
            let status = args.wake_b.wait_infinite();
            args.b_ran_on.store(curr_cpu_num(), Ordering::Release);
            Status::result_into_raw(status)
        }

        extern "C" fn a_entry(arg_ptr: *mut c_void) -> i32 {
            // SAFETY: As for `b_entry`.
            let args = unsafe { &*arg_ptr.cast::<CpuOffArgs<'_>>() };
            let status = {
                // With preemption disabled, nothing else runs on this CPU between here and
                // power-off.
                let _apd = AutoPreemptDisabler::new();
                if curr_cpu_num() == args.target {
                    // Thread B is pinned to this CPU, so this puts it in this CPU's run queue.
                    args.wake_b.signal();

                    // Arm the timer only once interrupts are disabled. However long it takes to
                    // get from here to power-off, the timer cannot fire before the CPU is off.
                    let _irqd = InterruptDisableGuard::new();
                    let deadline = (current_mono_time() + DurationMono::from_millis(50)).0;
                    args.timer_deadline.store(deadline, Ordering::Release);
                    // SAFETY: The timer is pinned on the test's stack and canceled before it or
                    // `args` drops, nothing else sets or cancels it concurrently, and
                    // `timer_fired` only reads `args`.
                    unsafe { args.timer.set_oneshot(deadline, timer_fired, arg_ptr) };

                    // SAFETY: Runs on a kernel-only worker thread pinned to a secondary CPU, with
                    // preemption and interrupts disabled, outside of any `mp::sync_exec` task.
                    // The test does not unplug or start this CPU.
                    let status = unsafe { platform_suspend_off_cpu() };
                    args.a_resumed_on.store(curr_cpu_num(), Ordering::Release);
                    status
                } else {
                    Err(Status::BAD_STATE)
                }
            };
            args.a_done.store(true, Ordering::Release);
            Status::result_into_raw(status)
        }

        // Run this thread on the boot CPU so that it keeps running while the target is off.
        // SAFETY: Normal post-threading test context with no locks or `ChainLockTransaction` held.
        let _restore_affinity = unsafe { pin_current_to_cpu(BOOT_CPU_ID) };
        assert_eq!(BOOT_CPU_ID, curr_cpu_num());

        let online_before = mp::get_online_mask();
        let active_before = peek_active_mask();

        let Some(target) = pick_secondary_cpu() else {
            kprintln!("no secondary CPU, skipping test");
            return true;
        };

        // The boot CPU is never powered off in place.
        // SAFETY: Nothing else resumes, unplugs, or starts a CPU.
        assert_err!(unsafe { platform_resume_off_cpu(BOOT_CPU_ID) }, Status::INVALID_ARGS);

        // Do it twice, to check that a CPU that was resumed can be powered off again.
        for cycle in 0..2 {
            kprintln!("powering off cpu-{target} (cycle {cycle})");

            // A CPU that is running cannot be resumed.
            // SAFETY: Nothing else resumes, unplugs, or starts `target`.
            assert_err!(unsafe { platform_resume_off_cpu(target) }, Status::BAD_STATE);

            stack_pin_init!(let timer = Timer::init(ZX_CLOCK_MONOTONIC));
            stack_pin_init!(let wake_b = Event::init_unsignaled());
            let args = CpuOffArgs {
                target,
                timer: timer.as_ref(),
                timer_deadline: AtomicI64::new(ZX_TIME_INFINITE),
                timer_fired_on: AtomicU32::new(INVALID_CPU),
                wake_b: wake_b.as_ref().get_ref(),
                b_waiting: AtomicBool::new(false),
                b_ran_on: AtomicU32::new(INVALID_CPU),
                a_resumed_on: AtomicU32::new(INVALID_CPU),
                a_done: AtomicBool::new(false),
            };
            let args_ptr = core::ptr::from_ref(&args).cast::<c_void>().cast_mut();

            // SAFETY: `args` outlives thread B (joined below), `target` is an active CPU, and
            // blocking is permitted with no locks or `ChainLockTransaction` held.
            let b = unwrap_ok!(unsafe {
                start_worker_on_cpu(c"cpu_off_keeps_state-b", b_entry, target, args_ptr)
            });
            expect_true!(wait_until(|| args.b_waiting.load(Ordering::Acquire)));
            // Give thread B time to block after setting the flag. If it has not blocked yet, the
            // test still holds: preemption is disabled on the target from before the signal until
            // after the resume.
            let _ = sleep_relative(DurationMono::from_millis(1));

            // From here on, do not return before the target has been resumed and both threads
            // have been joined: they use `args`, and a CPU left powered off would break every
            // later test. That is why the checks below use `expect_*` rather than `assert_*`.
            // SAFETY: As for thread B.
            let a =
                unsafe { start_worker_on_cpu(c"cpu_off_keeps_state-a", a_entry, target, args_ptr) };
            expect_true!(a.is_ok());

            let powered_off = a.is_ok() && wait_until(|| cpu_state_is(target, PowerCpuState::Off));
            expect_true!(powered_off);

            if powered_off {
                // The CPU is off and not online, but still active: its threads and timers were not
                // moved.
                expect_false!(mp::is_cpu_online(target));
                expect_true!(peek_is_active(target));

                // Let the timer's deadline pass while the CPU is off.
                let timer_deadline = args.timer_deadline.load(Ordering::Acquire);
                expect_ne!(ZX_TIME_INFINITE, timer_deadline);
                if timer_deadline != ZX_TIME_INFINITE {
                    let _ =
                        thread::sleep(InstantMono(timer_deadline) + DurationMono::from_millis(20));
                }

                // Nothing ran on the CPU and nothing was moved off it.
                expect_eq!(INVALID_CPU, args.timer_fired_on.load(Ordering::Acquire));
                expect_eq!(INVALID_CPU, args.b_ran_on.load(Ordering::Acquire));
                expect_eq!(INVALID_CPU, args.a_resumed_on.load(Ordering::Acquire));
                expect_true!(cpu_state_is(target, PowerCpuState::Off));

                // Hotplug must not start the CPU from scratch on top of the state it kept.
                expect_err!(mp::hotplug_cpu(target), Status::BAD_STATE);
                expect_true!(cpu_state_is(target, PowerCpuState::Off));
            }

            // Resume the target and wait for thread A to come back. If the target was not seen
            // off in time above, it may still power off later, so keep looking for as long as
            // thread A is not back.
            let mut resume_status = None;
            let a_is_back = a.is_err()
                || wait_until(|| {
                    if args.a_done.load(Ordering::Acquire) {
                        return true;
                    }
                    if resume_status != Some(Ok(())) && cpu_state_is(target, PowerCpuState::Off) {
                        // SAFETY: Nothing else resumes, unplugs, or starts `target`.
                        resume_status = Some(unsafe { platform_resume_off_cpu(target) });
                    }
                    false
                });
            // A CPU that stays powered off cannot be worked around: its threads never run again,
            // and joining thread A would hang. Fail clearly rather than hang.
            assert!(a_is_back, "cpu-{target} did not come back after being powered off in place");
            if powered_off {
                expect_true!(resume_status == Some(Ok(())));
            }

            if let Ok(a) = a {
                // SAFETY: `a` is a live, non-detached worker thread joined only here with
                // `INFINITE`.
                let a_ret = unsafe { a.join(InstantMono::INFINITE) };
                expect_true!(a_ret == Ok(ZX_OK));
            }
            // Thread A signals this just before it powers off. Signal it here too, in case
            // thread A did not get that far. Signaling twice is harmless.
            args.wake_b.signal();
            // SAFETY: `b` is a live, non-detached worker thread joined only here with `INFINITE`.
            let b_ret = unsafe { b.join(InstantMono::INFINITE) };
            expect_true!(b_ret == Ok(ZX_OK));

            // The timer was already due when the CPU came back, so it fires as soon as the CPU
            // takes interrupts again.
            if powered_off {
                let _ = wait_until(|| args.timer_fired_on.load(Ordering::Acquire) != INVALID_CPU);
            }
            // Whatever happened above, make sure the callback can no longer run before `args`
            // drops.
            let _ = args.timer.cancel();

            if powered_off {
                expect_eq!(target, args.a_resumed_on.load(Ordering::Acquire));
                expect_eq!(target, args.b_ran_on.load(Ordering::Acquire));
                expect_eq!(target, args.timer_fired_on.load(Ordering::Acquire));
            }

            expect_true!(wait_until(|| cpu_state_is(target, PowerCpuState::On)));
            expect_eq!(online_before, mp::get_online_mask());
            expect_eq!(active_before, peek_active_mask());

            // A CPU that was resumed has nothing left to resume from.
            // SAFETY: Nothing else resumes, unplugs, or starts `target`.
            expect_err!(unsafe { platform_resume_off_cpu(target) }, Status::BAD_STATE);

            // The CPU takes timer interrupts and runs new threads again.
            // SAFETY: Normal post-threading test context with no locks or `ChainLockTransaction`
            // held.
            let ran_on = unsafe { sleep_then_report_cpu_on(c"cpu_off_keeps_state-c", target) };
            expect_true!(ran_on == Ok(target));

            // Powering off lost the PMU setup, and the resume path skips `arm64_cpu_early_init`,
            // so the PSCI driver must have set it up again.
            #[cfg(target_arch = "aarch64")]
            {
                if let Some(boot) = Arm64PmuSetup::expected() {
                    // SAFETY: Normal post-threading test context with no locks or
                    // `ChainLockTransaction` held, and `Arm64PmuSetup::current` returns with none
                    // held.
                    let now = unsafe {
                        run_on_cpu(c"cpu_off_keeps_state-pmu", target, Arm64PmuSetup::current)
                    };
                    expect_true!(now.is_ok());
                    if let Ok(Some(now)) = now {
                        expect_eq!(boot.pmcr_el0, now.pmcr_el0);
                        expect_eq!(boot.pmcntenset_el0, now.pmcntenset_el0);
                        expect_eq!(boot.pmuserenr_el0, now.pmuserenr_el0);
                    }
                } else if cycle == 0 {
                    kprintln!("FEAT_PMUv3 is not implemented, so the PMU setup is not checked");
                }
            }
        }
    }

    /// Verifies that a CPU which the platform refuses to power off is left running.
    #[test]
    fn cpu_off_refused() {
        if !platform_supports_suspend_off_cpu() {
            kprintln!("platform_suspend_off_cpu is not supported, skipping test");
            return true;
        }

        // SAFETY: Normal post-threading test context with no locks or `ChainLockTransaction` held.
        let _restore_affinity = unsafe { pin_current_to_cpu(BOOT_CPU_ID) };
        assert_eq!(BOOT_CPU_ID, curr_cpu_num());

        let Some(target) = pick_secondary_cpu() else {
            kprintln!("no secondary CPU, skipping test");
            return true;
        };

        let online_before = mp::get_online_mask();
        let active_before = peek_active_mask();

        // No firmware we test on refuses CPU_OFF, so have the platform act as if it had.
        platform_suspend_off_cpu_refuse_for_testing(Some(|| {}));
        let _stop_refusing = zr::defer(|| platform_suspend_off_cpu_refuse_for_testing(None));

        // Do it twice, to check that the first refusal left the CPU able to try again.
        for _ in 0..2 {
            // SAFETY: Normal post-threading test context with no locks or `ChainLockTransaction`
            // held; `target` is an active secondary CPU, and nothing unplugs it.
            let status = unwrap_ok!(
                unsafe { suspend_off_cpu_on(c"cpu_off_refused", target) },
                "failed to create worker thread"
            );
            assert_err!(status, Status::ACCESS_DENIED);

            assert_eq!(online_before, mp::get_online_mask());
            assert_eq!(active_before, peek_active_mask());
            assert_true!(cpu_state_is(target, PowerCpuState::On));
            // Placement no longer avoids it either.
            assert_eq!(0, peek_deep_suspend_mask() & cpu_num_to_mask(target));

            // A CPU that did not power off has nothing to resume from.
            // SAFETY: Nothing else resumes, unplugs, or starts `target`.
            assert_err!(unsafe { platform_resume_off_cpu(target) }, Status::BAD_STATE);

            // The CPU still takes IPIs and timer interrupts, and still runs threads.
            // SAFETY: `MpIpiTarget::Mask` does not require interrupts to be disabled.
            unsafe { mp::sync_exec(MpIpiTarget::Mask, cpu_num_to_mask(target), || {}) };
            // SAFETY: Normal post-threading test context with no locks or `ChainLockTransaction`
            // held.
            let ran_on = unsafe { sleep_then_report_cpu_on(c"cpu_off_refused-c", target) };
            assert_true!(ran_on == Ok(target));
        }
    }

    /// Verifies that `platform_resume_off_cpu` does not start a CPU that was unplugged.
    #[test]
    fn cpu_off_resume_rejects_unplugged_cpu() {
        if !platform_supports_suspend_off_cpu() {
            kprintln!("platform_suspend_off_cpu is not supported, skipping test");
            return true;
        }

        // SAFETY: Normal post-threading test context with no locks or `ChainLockTransaction` held.
        let _restore_affinity = unsafe { pin_current_to_cpu(BOOT_CPU_ID) };
        assert_eq!(BOOT_CPU_ID, curr_cpu_num());

        let Some(target) = pick_secondary_cpu() else {
            kprintln!("no secondary CPU, skipping test");
            return true;
        };

        assert_ok!(mp::unplug_cpu_mask(cpu_num_to_mask(target), ZX_TIME_INFINITE));
        // From here on, do not return before the CPU has been plugged back in.
        let off = wait_until(|| cpu_state_is(target, PowerCpuState::Off));
        expect_true!(off);

        // The CPU is off, but it did not power itself off in place, so it has no state to resume
        // from. Resuming it must not start it.
        // SAFETY: Nothing else resumes, unplugs, or starts `target`.
        expect_err!(unsafe { platform_resume_off_cpu(target) }, Status::BAD_STATE);
        expect_false!(mp::is_cpu_online(target));
        if off {
            expect_true!(cpu_state_is(target, PowerCpuState::Off));
        }

        // Hotplug waits until the CPU has finished starting.
        let hotplug_status = mp::hotplug_cpu(target);
        assert!(
            hotplug_status.is_ok(),
            "mp::hotplug_cpu({}) failed: {}",
            target,
            Status::result_into_raw(hotplug_status),
        );
        expect_true!(mp::is_cpu_online(target));
        expect_true!(peek_is_active(target));
    }

    /// Set once the target of `cpu_off_leaves_sampling_session` is past its power-off.
    static SAMPLED_TARGET_DONE: AtomicBool = AtomicBool::new(false);
    /// What `platform_suspend_off_cpu` returned in `cpu_off_leaves_sampling_session`.
    static SAMPLED_TARGET_STATUS: AtomicI32 = AtomicI32::new(ZX_OK);
    /// Set once the sampling session of `cpu_off_leaves_sampling_session` has stopped.
    static SAMPLING_STOPPED: AtomicBool = AtomicBool::new(false);
    /// What stopping it returned.
    static SAMPLING_STOP_STATUS: AtomicI32 = AtomicI32::new(ZX_OK);

    /// Verifies that a sampling session can be stopped while a CPU that was in it is powered off.
    #[test]
    fn cpu_off_leaves_sampling_session() {
        // Stopping a session waits until no CPU has a sampling timer armed. A CPU that is powered
        // off in place keeps its timers but cannot be told to cancel one, so it has to leave the
        // session before it powers off, and join again when it is back.
        if !platform_supports_suspend_off_cpu() {
            kprintln!("platform_suspend_off_cpu is not supported, skipping test");
            return true;
        }

        extern "C" fn target_entry(_arg: *mut c_void) -> i32 {
            let status = {
                let _apd = AutoPreemptDisabler::new();
                let _irqd = InterruptDisableGuard::new();
                // SAFETY: Runs on a kernel-only worker thread pinned to a secondary CPU, with
                // preemption and interrupts disabled, outside of any `mp::sync_exec` task. The
                // test does not unplug or start this CPU.
                unsafe { platform_suspend_off_cpu() }
            };
            SAMPLED_TARGET_STATUS.store(Status::result_into_raw(status), Ordering::Release);
            SAMPLED_TARGET_DONE.store(true, Ordering::Release);
            ZX_OK
        }

        extern "C" fn stop_entry(_arg: *mut c_void) -> i32 {
            let status = THREAD_SAMPLER.stop();
            SAMPLING_STOP_STATUS.store(Status::result_into_raw(status), Ordering::Release);
            SAMPLING_STOPPED.store(true, Ordering::Release);
            ZX_OK
        }

        // SAFETY: Normal post-threading test context with no locks or `ChainLockTransaction` held.
        let _restore_affinity = unsafe { pin_current_to_cpu(BOOT_CPU_ID) };
        assert_eq!(BOOT_CPU_ID, curr_cpu_num());

        let Some(target) = pick_secondary_cpu() else {
            kprintln!("no secondary CPU, skipping test");
            return true;
        };

        SAMPLED_TARGET_DONE.store(false, Ordering::Release);
        SAMPLED_TARGET_STATUS.store(ZX_OK, Ordering::Release);
        SAMPLING_STOPPED.store(false, Ordering::Release);
        SAMPLING_STOP_STATUS.store(ZX_OK, Ordering::Release);

        // Sample often, so that every CPU always has a sampling timer armed.
        let config =
            zx_sampler_config_t { period: DurationMono::from_millis(1).0, buffer_size: page::SIZE };
        assert_ok!(THREAD_SAMPLER.set_up(&config));
        let _destroy = zr::defer(|| {
            let _ = THREAD_SAMPLER.destroy();
        });
        assert_ok!(THREAD_SAMPLER.start());

        // From here on, do not return before the target has been resumed and every thread has
        // been joined.
        // SAFETY: `target_entry` ignores its argument, `target` is an active CPU, and blocking
        // is permitted with no locks or `ChainLockTransaction` held.
        let target_thread = unsafe {
            start_worker_on_cpu(
                c"cpu_off_sampling-target",
                target_entry,
                target,
                core::ptr::null_mut(),
            )
        };
        expect_true!(target_thread.is_ok());
        let powered_off =
            target_thread.is_ok() && wait_until(|| cpu_state_is(target, PowerCpuState::Off));
        expect_true!(powered_off);

        // Stop the session on another thread, so that this one can resume the target if stopping
        // gets stuck.
        // SAFETY: `stop_entry` ignores its argument, the boot CPU is active, and blocking is
        // permitted with no locks or `ChainLockTransaction` held.
        let stop_thread = unsafe {
            start_worker_on_cpu(
                c"cpu_off_sampling-stop",
                stop_entry,
                BOOT_CPU_ID,
                core::ptr::null_mut(),
            )
        };
        expect_true!(stop_thread.is_ok());
        if powered_off && stop_thread.is_ok() {
            // The session stops while the target is still off.
            expect_true!(wait_until(|| SAMPLING_STOPPED.load(Ordering::Acquire)));
            expect_true!(cpu_state_is(target, PowerCpuState::Off));
        }

        let mut resume_status = None;
        let target_is_back = target_thread.is_err()
            || wait_until(|| {
                if SAMPLED_TARGET_DONE.load(Ordering::Acquire) {
                    return true;
                }
                if resume_status != Some(Ok(())) && cpu_state_is(target, PowerCpuState::Off) {
                    // SAFETY: Nothing else resumes, unplugs, or starts `target`.
                    resume_status = Some(unsafe { platform_resume_off_cpu(target) });
                }
                false
            });
        assert!(target_is_back, "cpu-{target} did not come back after being powered off in place");

        if let Ok(target_thread) = target_thread {
            // SAFETY: `target_thread` is a live, non-detached worker thread joined only here.
            let ret = unsafe { target_thread.join(InstantMono::INFINITE) };
            expect_true!(ret == Ok(ZX_OK));
            expect_eq!(ZX_OK, SAMPLED_TARGET_STATUS.load(Ordering::Acquire));
        }
        if let Ok(stop_thread) = stop_thread {
            // With the target back, stopping finishes in any case.
            // SAFETY: `stop_thread` is a live, non-detached worker thread joined only here.
            let ret = unsafe { stop_thread.join(InstantMono::INFINITE) };
            expect_true!(ret == Ok(ZX_OK));
            expect_eq!(ZX_OK, SAMPLING_STOP_STATUS.load(Ordering::Acquire));
        }

        // The target takes part in a new session again.
        expect_ok!(THREAD_SAMPLER.start());
        expect_ok!(THREAD_SAMPLER.stop());
    }

    /// Set by `cpu_off_refused_while_others_suspend` to let go of the CPU it holds at CPU_OFF.
    static HOLD_AT_CPU_OFF_RELEASE: AtomicBool = AtomicBool::new(false);
    /// Set once that CPU is held at CPU_OFF.
    static HOLD_AT_CPU_OFF_REACHED: AtomicBool = AtomicBool::new(false);
    /// Tells the threads that `cpu_off_refused_while_others_suspend` suspends to stop.
    static SUSPENDERS_STOP: AtomicBool = AtomicBool::new(false);
    /// Which CPUs those threads have been about to suspend, as a CPU mask.
    static SUSPENDERS_ENTERED: AtomicU32 = AtomicU32::new(0);
    /// The CPUs that `cpu_off_refused_while_others_suspend` suspends, as a CPU mask. The threads
    /// it starts wake them, rather than every CPU but their own, which would also reach CPUs the
    /// test knows nothing about.
    static SUSPENDERS_MASK: AtomicU32 = AtomicU32::new(0);
    /// What `platform_suspend_off_cpu` returned in `cpu_off_refused_while_others_suspend`.
    static REFUSED_STATUS: AtomicI32 = AtomicI32::new(ZX_OK);

    /// Verifies that a CPU may be refused power-off while every other CPU is suspended.
    #[test]
    fn cpu_off_refused_while_others_suspend() {
        // `platform_suspend_cpu` keeps track of which CPUs are suspended, so that the last one
        // to suspend and the first one to wake know that they are. A CPU that powers off in
        // place takes part in that. Here, one CPU is held at the point where it would power
        // off, every other CPU suspends meanwhile, so that the last of them finds that it is
        // the last one, and then the held CPU is refused. It must come out of that and wake
        // the others, which must all come out of their suspend.
        if !platform_supports_suspend_off_cpu() {
            kprintln!("platform_suspend_off_cpu is not supported, skipping test");
            return true;
        }

        /// Runs on the target at the point where it would power off.
        fn hold_at_cpu_off() {
            HOLD_AT_CPU_OFF_REACHED.store(true, Ordering::Release);
            while !HOLD_AT_CPU_OFF_RELEASE.load(Ordering::Acquire) {
                libarch::r#yield();
            }
            // The boot CPU suspends right after it lets go of this CPU. Give it time to.
            let deadline = current_mono_time() + DurationMono::from_millis(20);
            while current_mono_time() < deadline {
                libarch::r#yield();
            }
        }

        /// Suspends the CPU it runs on until told to stop.
        fn suspend_until_stopped() {
            let _apd = AutoPreemptDisabler::new();
            loop {
                // An interrupt that is pending makes `platform_suspend_cpu` return. Each time
                // around, interrupts are enabled for a moment so that it is taken.
                let _irqd = InterruptDisableGuard::new();
                if SUSPENDERS_STOP.load(Ordering::Acquire) {
                    return;
                }
                SUSPENDERS_ENTERED.fetch_or(cpu_num_to_mask(curr_cpu_num()), Ordering::Release);
                // SAFETY: Runs on a kernel-only thread with preemption and interrupts disabled.
                let _ = unsafe { platform_suspend_cpu(PlatformAllowDomainPowerDown::No) };
            }
        }

        extern "C" fn suspender_entry(_arg: *mut c_void) -> i32 {
            suspend_until_stopped();
            ZX_OK
        }

        extern "C" fn target_entry(_arg: *mut c_void) -> i32 {
            let status = {
                let _apd = AutoPreemptDisabler::new();
                let _irqd = InterruptDisableGuard::new();
                // SAFETY: Runs on a kernel-only worker thread pinned to a secondary CPU, with
                // preemption and interrupts disabled, outside of any `mp::sync_exec` task. The
                // test does not unplug or start this CPU.
                unsafe { platform_suspend_off_cpu() }
            };
            REFUSED_STATUS.store(Status::result_into_raw(status), Ordering::Release);
            // Wake every CPU that suspended meanwhile, whatever happened above. The boot CPU
            // suspends too once it lets go of this one, and this CPU is in neither mask.
            SUSPENDERS_STOP.store(true, Ordering::Release);
            let wake = SUSPENDERS_MASK.load(Ordering::Acquire) | cpu_num_to_mask(BOOT_CPU_ID);
            mp::interrupt(MpIpiTarget::Mask, wake);
            ZX_OK
        }

        // SAFETY: Normal post-threading test context with no locks or `ChainLockTransaction` held.
        let _restore_affinity = unsafe { pin_current_to_cpu(BOOT_CPU_ID) };
        assert_eq!(BOOT_CPU_ID, curr_cpu_num());

        let Some(target) = pick_secondary_cpu() else {
            kprintln!("no secondary CPU, skipping test");
            return true;
        };
        let online_before = mp::get_online_mask();
        let active_before = peek_active_mask();

        HOLD_AT_CPU_OFF_RELEASE.store(false, Ordering::Release);
        HOLD_AT_CPU_OFF_REACHED.store(false, Ordering::Release);
        SUSPENDERS_STOP.store(false, Ordering::Release);
        SUSPENDERS_ENTERED.store(0, Ordering::Release);
        REFUSED_STATUS.store(ZX_OK, Ordering::Release);

        platform_suspend_off_cpu_refuse_for_testing(Some(hold_at_cpu_off));
        let _stop_refusing = zr::defer(|| platform_suspend_off_cpu_refuse_for_testing(None));

        // From here on, do not return before every thread has been told to stop and joined.
        // Suspend every CPU other than the boot CPU and the target.
        let mut others = online_before
            & active_before
            & !cpu_num_to_mask(BOOT_CPU_ID)
            & !cpu_num_to_mask(target);
        let others_mask = others;
        SUSPENDERS_MASK.store(others_mask, Ordering::Release);
        let mut suspenders: [Option<ThreadPtr>; 32] = [const { None }; 32];
        let mut all_started = true;
        while others != 0 {
            let cpu = remove_cpu_from_mask(&mut others);
            // SAFETY: `suspender_entry` ignores its argument, `cpu` is an active CPU, and
            // blocking is permitted with no locks or `ChainLockTransaction` held.
            let t = unsafe {
                start_worker_on_cpu(
                    c"cpu_off_refused-suspender",
                    suspender_entry,
                    cpu,
                    core::ptr::null_mut(),
                )
            };
            all_started &= t.is_ok();
            suspenders[cpu as usize] = t.ok();
        }
        expect_true!(all_started);
        // Every one of them, not just that many entries: a CPU that wakes and goes around again
        // must not stand in for one that has not entered yet.
        expect_true!(wait_until(|| {
            SUSPENDERS_ENTERED.load(Ordering::Acquire) & others_mask == others_mask
        }));
        // Give the last of them time to get from there to its suspend.
        let _ = sleep_relative(DurationMono::from_millis(1));

        // SAFETY: `target_entry` ignores its argument, `target` is an active CPU, and blocking
        // is permitted with no locks or `ChainLockTransaction` held.
        let target_thread = unsafe {
            start_worker_on_cpu(
                c"cpu_off_refused-target",
                target_entry,
                target,
                core::ptr::null_mut(),
            )
        };
        expect_true!(target_thread.is_ok());
        let held =
            target_thread.is_ok() && wait_until(|| HOLD_AT_CPU_OFF_REACHED.load(Ordering::Acquire));
        expect_true!(held);

        if held {
            // Every other CPU is suspended and the target is held where it would power off. Let
            // go of the target, and suspend this CPU too, until the target wakes it.
            HOLD_AT_CPU_OFF_RELEASE.store(true, Ordering::Release);
            suspend_until_stopped();
        } else {
            HOLD_AT_CPU_OFF_RELEASE.store(true, Ordering::Release);
            SUSPENDERS_STOP.store(true, Ordering::Release);
            // This CPU never suspended, and neither did the target, so only the others need it.
            mp::interrupt(MpIpiTarget::Mask, others_mask);
        }

        if let Ok(target_thread) = target_thread {
            // SAFETY: `target_thread` is a live, non-detached worker thread joined only here.
            let ret = unsafe { target_thread.join(InstantMono::INFINITE) };
            expect_true!(ret == Ok(ZX_OK));
        }
        for t in suspenders.into_iter().flatten() {
            // SAFETY: `t` is a live, non-detached worker thread joined only here.
            let ret = unsafe { t.join(InstantMono::INFINITE) };
            expect_true!(ret == Ok(ZX_OK));
        }

        if held {
            expect_eq!(Status::ACCESS_DENIED.into_raw(), REFUSED_STATUS.load(Ordering::Acquire));
        }
        expect_eq!(online_before, mp::get_online_mask());
        expect_eq!(active_before, peek_active_mask());
        expect_true!(cpu_state_is(target, PowerCpuState::On));
    }

    /// What a thread of `cpu_off_is_avoided` reports.
    struct PlacementArgs<'a> {
        /// The thread reports the CPU it is on, waits for this, then reports the CPU it is on
        /// again.
        go: &'a Event,
        first_ran_on: AtomicU32,
        then_ran_on: AtomicU32,
    }

    /// Set once the CPU that `cpu_off_is_avoided` powers off is past its power-off.
    static AVOIDED_TARGET_DONE: AtomicBool = AtomicBool::new(false);
    /// What `platform_suspend_off_cpu` returned in `cpu_off_is_avoided`.
    static AVOIDED_TARGET_STATUS: AtomicI32 = AtomicI32::new(ZX_OK);

    /// Verifies that work stays off a CPU that is powered off in place if it can run elsewhere.
    #[test]
    fn cpu_off_is_avoided() {
        // With a CPU powered off with its state kept, threads that can run elsewhere are placed
        // elsewhere, both when they wake and when an affinity change moves them, and a thread
        // that can only run there waits for it.
        if !platform_supports_suspend_off_cpu() {
            kprintln!("platform_suspend_off_cpu is not supported, skipping test");
            return true;
        }

        extern "C" fn placement_entry(arg: *mut c_void) -> i32 {
            // SAFETY: `arg` points to a `PlacementArgs` on the test's stack, which outlives this
            // thread (the test joins it before the args drop).
            let args = unsafe { &*arg.cast::<PlacementArgs<'_>>() };
            args.first_ran_on.store(curr_cpu_num(), Ordering::Release);
            let status = args.go.wait_infinite();
            args.then_ran_on.store(curr_cpu_num(), Ordering::Release);
            Status::result_into_raw(status)
        }

        extern "C" fn spin_entry(arg: *mut c_void) -> i32 {
            // SAFETY: `arg` points to an `AtomicBool` on the test's stack, which outlives this
            // thread (the test joins it before the flag drops).
            let stop = unsafe { &*arg.cast::<AtomicBool>() };
            while !stop.load(Ordering::Acquire) {
                libarch::r#yield();
            }
            ZX_OK
        }

        extern "C" fn target_entry(_arg: *mut c_void) -> i32 {
            let status = {
                let _apd = AutoPreemptDisabler::new();
                let _irqd = InterruptDisableGuard::new();
                // SAFETY: Runs on a kernel-only worker thread pinned to a secondary CPU, with
                // preemption and interrupts disabled, outside of any `mp::sync_exec` task. The
                // test does not unplug or start this CPU.
                unsafe { platform_suspend_off_cpu() }
            };
            AVOIDED_TARGET_STATUS.store(Status::result_into_raw(status), Ordering::Release);
            AVOIDED_TARGET_DONE.store(true, Ordering::Release);
            ZX_OK
        }

        // SAFETY: Normal post-threading test context with no locks or `ChainLockTransaction` held.
        let _restore_affinity = unsafe { pin_current_to_cpu(BOOT_CPU_ID) };
        assert_eq!(BOOT_CPU_ID, curr_cpu_num());

        let online_before = mp::get_online_mask();
        let active_before = peek_active_mask();

        // `target` is powered off. `other` is a second secondary CPU that stays on, if any.
        let Some(target) = pick_secondary_cpu() else {
            kprintln!("no secondary CPU, skipping test");
            return true;
        };
        let others = online_before
            & active_before
            & !cpu_num_to_mask(BOOT_CPU_ID)
            & !cpu_num_to_mask(target);
        let other = if others == 0 { None } else { Some(highest_cpu_set(others)) };
        kprintln!("powering off cpu-{target}");

        AVOIDED_TARGET_DONE.store(false, Ordering::Release);
        AVOIDED_TARGET_STATUS.store(ZX_OK, Ordering::Release);

        stack_pin_init!(let free_go = Event::init_unsignaled());
        stack_pin_init!(let pinned_go = Event::init_unsignaled());
        // The moved thread is started later and does not wait.
        stack_pin_init!(let moved_go = Event::init_signaled());
        fn new_args(go: &Event) -> PlacementArgs<'_> {
            PlacementArgs {
                go,
                first_ran_on: AtomicU32::new(INVALID_CPU),
                then_ran_on: AtomicU32::new(INVALID_CPU),
            }
        }
        let free_args = new_args(free_go.as_ref().get_ref());
        let pinned_args = new_args(pinned_go.as_ref().get_ref());
        let moved_args = new_args(moved_go.as_ref().get_ref());
        let as_arg =
            |args: &PlacementArgs<'_>| core::ptr::from_ref(args).cast::<c_void>().cast_mut();
        // Returns the CPU in `slot` once a thread has reported one, or `INVALID_CPU` if none does
        // in time.
        let reported = |slot: &AtomicU32| {
            let _ = wait_until(|| slot.load(Ordering::Acquire) != INVALID_CPU);
            slot.load(Ordering::Acquire)
        };

        // A thread that is not started until later, when an affinity change moves it while it is
        // ready.
        // SAFETY: `moved_args` outlives the thread, which is joined below (or forgotten unstarted
        // if starting the others fails), and blocking is permitted with no locks or
        // `ChainLockTransaction` held.
        let moved_thread = unwrap_ok!(unsafe {
            thread::create_with_priority(
                c"cpu_off_is_avoided-moved".as_ptr(),
                placement_entry,
                as_arg(&moved_args),
                DEFAULT_PRIORITY,
            )
        });
        // Two threads that last ran on the target and are blocked. The free one may then run
        // anywhere. The pinned one may only run on the target.
        // SAFETY: The args outlive the threads, which are joined below, `target` is an active
        // CPU, and blocking is permitted with no locks or `ChainLockTransaction` held.
        let pair = unsafe {
            start_worker_pair(
                c"cpu_off_is_avoided-free",
                placement_entry,
                target,
                c"cpu_off_is_avoided-pinned",
                placement_entry,
                target,
                (as_arg(&free_args), as_arg(&pinned_args)),
            )
        };
        if pair.is_err() {
            // SAFETY: `moved_thread` is an unresumed `Initial` thread not used afterwards.
            unsafe { moved_thread.forget() };
        }
        let (free_thread, pinned_thread) = unwrap_ok!(pair);

        // From here on, do not return before every thread has been joined: they use the args on
        // this stack. That is why the checks below use `expect_*` rather than `assert_*`.
        expect_eq!(target, reported(&free_args.first_ran_on));
        expect_eq!(target, reported(&pinned_args.first_ran_on));
        // Wait for both threads to block, then let the free one run anywhere.
        let both_blocked = wait_until(|| {
            // SAFETY: Both threads stay live until they are joined below, and no locks or
            // `ChainLockTransaction` are held.
            unsafe { is_blocked(free_thread) && is_blocked(pinned_thread) }
        });
        expect_true!(both_blocked);
        // SAFETY: `free_thread` is a live thread, and no locks or `ChainLockTransaction` are held.
        unsafe { free_thread.set_cpu_affinity(online_before) };

        // SAFETY: `target_entry` ignores its argument, `target` is an active CPU, and blocking
        // is permitted with no locks or `ChainLockTransaction` held.
        let off_thread = unsafe {
            start_worker_on_cpu(
                c"cpu_off_is_avoided-off",
                target_entry,
                target,
                core::ptr::null_mut(),
            )
        };
        expect_true!(off_thread.is_ok());
        let powered_off =
            off_thread.is_ok() && wait_until(|| cpu_state_is(target, PowerCpuState::Off));
        expect_true!(powered_off);

        if powered_off {
            // While it is off, the CPU is published as deep-suspended.
            expect_ne!(0, peek_deep_suspend_mask() & cpu_num_to_mask(target));

            // Keep every other CPU busy with two spinning threads. The target, which only has the
            // thread that powered it off, is then the least loaded CPU and so the natural place
            // for a thread to go.
            let stop_spinning = AtomicBool::new(false);
            let stop_arg = core::ptr::from_ref(&stop_spinning).cast::<c_void>().cast_mut();
            const SPINNERS_PER_CPU: usize = 2;
            let mut spinners: [Option<ThreadPtr>; mp::SMP_MAX_CPUS * SPINNERS_PER_CPU] =
                [const { None }; mp::SMP_MAX_CPUS * SPINNERS_PER_CPU];
            let mut spinner_count = 0;
            let mut busy = online_before & active_before & !cpu_num_to_mask(target);
            while busy != 0 {
                let cpu = remove_cpu_from_mask(&mut busy);
                for _ in 0..SPINNERS_PER_CPU {
                    // SAFETY: `spin_entry` only reads the flag, which outlives the spinners
                    // (joined below), `cpu` is an active CPU, and blocking is permitted with no
                    // locks or `ChainLockTransaction` held.
                    let spinner = unsafe {
                        start_worker_on_cpu(c"cpu_off_is_avoided-spin", spin_entry, cpu, stop_arg)
                    };
                    expect_true!(spinner.is_ok());
                    if let Ok(spinner) = spinner {
                        spinners[spinner_count] = Some(spinner);
                        spinner_count += 1;
                    }
                }
            }
            // Let the spinners' load show up.
            let _ = sleep_relative(DurationMono::from_millis(20));

            // A waking thread that last ran on the target, and may run elsewhere, runs elsewhere
            // now.
            free_args.go.signal();
            let free_ran_on = reported(&free_args.then_ran_on);
            expect_ne!(INVALID_CPU, free_ran_on);
            expect_ne!(target, free_ran_on);

            // A waking thread that may only run on the target waits for it.
            pinned_args.go.signal();

            // A ready thread that an affinity change moves off its CPU goes to a CPU that is on,
            // even though the target has nothing else to run. Keep the thread ready by not letting
            // it preempt this one.
            if let Some(other) = other {
                {
                    let _apd = AutoPreemptDisabler::new();
                    // SAFETY: `moved_thread` was created above and has not been resumed, joined or
                    // detached, and no locks or `ChainLockTransaction` are held.
                    unsafe {
                        moved_thread.set_cpu_affinity(cpu_num_to_mask(BOOT_CPU_ID));
                        moved_thread.resume();
                        moved_thread
                            .set_cpu_affinity(cpu_num_to_mask(target) | cpu_num_to_mask(other));
                    }
                }
                expect_eq!(other, reported(&moved_args.first_ran_on));
            } else {
                // SAFETY: As above.
                unsafe { moved_thread.resume() };
            }

            // The pinned thread has had plenty of time by now, and has not run.
            let _ = sleep_relative(DurationMono::from_millis(20));
            expect_eq!(INVALID_CPU, pinned_args.then_ran_on.load(Ordering::Acquire));
            expect_true!(cpu_state_is(target, PowerCpuState::Off));

            stop_spinning.store(true, Ordering::Release);
            for spinner in spinners.into_iter().flatten() {
                // SAFETY: Each spinner is a live, non-detached worker thread joined only here.
                let ret = unsafe { spinner.join(InstantMono::INFINITE) };
                expect_true!(ret == Ok(ZX_OK));
            }
        } else {
            // SAFETY: `moved_thread` was created above and has not been resumed, joined or
            // detached, and no locks or `ChainLockTransaction` are held.
            unsafe { moved_thread.resume() };
        }

        // Resume the target and wait for the thread that powered it off to come back. If the
        // target was not seen off in time above, it may still power off later, so keep looking
        // for as long as that thread is not back.
        let mut resume_status = None;
        let target_is_back = off_thread.is_err()
            || wait_until(|| {
                if AVOIDED_TARGET_DONE.load(Ordering::Acquire) {
                    return true;
                }
                if resume_status != Some(Ok(())) && cpu_state_is(target, PowerCpuState::Off) {
                    // SAFETY: Nothing else resumes, unplugs, or starts `target`.
                    resume_status = Some(unsafe { platform_resume_off_cpu(target) });
                }
                false
            });
        // A CPU that stays powered off cannot be worked around: its threads never run again, and
        // joining them would hang. Fail clearly rather than hang.
        assert!(target_is_back, "cpu-{target} did not come back after being powered off in place");
        if powered_off {
            expect_true!(resume_status == Some(Ok(())));
        }
        // Once back, the CPU is no longer published as deep-suspended.
        expect_eq!(0, peek_deep_suspend_mask() & cpu_num_to_mask(target));

        if let Ok(off_thread) = off_thread {
            // SAFETY: `off_thread` is a live, non-detached worker thread joined only here.
            let ret = unsafe { off_thread.join(InstantMono::INFINITE) };
            expect_true!(ret == Ok(ZX_OK));
            expect_eq!(ZX_OK, AVOIDED_TARGET_STATUS.load(Ordering::Acquire));
        }

        // Let every thread finish, whatever happened above. Signaling twice is harmless.
        free_args.go.signal();
        pinned_args.go.signal();
        // SAFETY: Each thread was created and resumed above, and is joined only here.
        unsafe {
            expect_true!(free_thread.join(InstantMono::INFINITE) == Ok(ZX_OK));
            expect_true!(pinned_thread.join(InstantMono::INFINITE) == Ok(ZX_OK));
            expect_true!(moved_thread.join(InstantMono::INFINITE) == Ok(ZX_OK));
        }

        if powered_off {
            // Once the target was back, the pinned thread ran on it.
            expect_eq!(target, pinned_args.then_ran_on.load(Ordering::Acquire));
        }

        expect_true!(wait_until(|| cpu_state_is(target, PowerCpuState::On)));
        expect_eq!(online_before, mp::get_online_mask());
        expect_eq!(active_before, peek_active_mask());
    }
}
