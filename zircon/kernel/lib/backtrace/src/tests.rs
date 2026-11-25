// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

/// backtrace tests
#[unittest::suite(name = "backtrace_rust")]
mod backtrace_tests {
    use super::super::{Backtrace, FrameType};
    use libc::stdio::StringFile;
    use unittest::{assert_eq, expect_false, expect_true};

    fn contains(haystack: &[u8], needle: &[u8]) -> bool {
        haystack.windows(needle.len()).any(|window| window == needle)
    }

    /// VectorOps
    #[test]
    fn vector_ops() {
        let mut bt = Backtrace::default();
        assert_eq!(0, bt.size());
        expect_true!(bt.data().is_empty());
        bt.reset();
        assert_eq!(0, bt.size());
        expect_true!(bt.data().is_empty());

        for x in 0..Backtrace::MAX_SIZE {
            bt.push_back(x);
            assert_eq!(x, bt.size() - 1);
        }
        let expected: [usize; Backtrace::MAX_SIZE] = core::array::from_fn(|i| i);
        expect_true!(bt.data() == expected);

        // Pushing beyond MAX_SIZE is ignored and leaves the contents unchanged.
        bt.push_back(Backtrace::MAX_SIZE);
        assert_eq!(Backtrace::MAX_SIZE, bt.size());
        expect_true!(bt.data() == expected);

        bt.reset();
        assert_eq!(0, bt.size());
        expect_true!(bt.data().is_empty());
    }

    /// Print
    #[test]
    fn print() {
        let mut bt = Backtrace::default();
        bt.push_back(0xffffffff76543210);
        bt.push_back(0xffffffff76543214);
        bt.push_back(0xffffffff76543218);
        let mut buffer = [0u8; 1024];

        // All frames are return addresses.
        {
            let mut file = StringFile::new(&mut buffer);
            file.with_file(|f| {
                // SAFETY: `f.as_mut_ptr()` is non-null and points to an initialized `StringFile`
                // `FILE` whose non-null write callback writes into `file` without mutating the
                // `FILE` and remains valid for the duration of the call.
                unsafe { bt.print_to_file(f.as_mut_ptr()) };
            });
            expect_true!(contains(file.as_bytes(), b"zx_system_get_version_string"));
            expect_true!(contains(file.as_bytes(), b"{{{bt:0:0xffffffff76543210:ra}}}\n"));
            expect_true!(contains(file.as_bytes(), b"{{{bt:1:0xffffffff76543214:ra}}}\n"));
            expect_true!(contains(file.as_bytes(), b"{{{bt:2:0xffffffff76543218:ra}}}\n"));
        }

        buffer.fill(0);

        // And now with the first frame as a precise location.
        {
            let mut file = StringFile::new(&mut buffer);
            bt.set_first_frame_type(FrameType::PreciseLocation);
            file.with_file(|f| {
                // SAFETY: `f.as_mut_ptr()` is non-null and points to an initialized `StringFile`
                // `FILE` whose non-null write callback writes into `file` without mutating the
                // `FILE` and remains valid for the duration of the call.
                unsafe { bt.print_to_file(f.as_mut_ptr()) };
            });
            expect_true!(contains(file.as_bytes(), b"zx_system_get_version_string"));
            expect_true!(contains(file.as_bytes(), b"{{{bt:0:0xffffffff76543210:pc}}}\n"));
            expect_true!(contains(file.as_bytes(), b"{{{bt:1:0xffffffff76543214:ra}}}\n"));
            expect_true!(contains(file.as_bytes(), b"{{{bt:2:0xffffffff76543218:ra}}}\n"));
        }

        buffer.fill(0);

        // A zero address formats via `%p` as `0`.
        {
            let mut zero_bt = Backtrace::default();
            zero_bt.push_back(0);
            let mut file = StringFile::new(&mut buffer);
            file.with_file(|f| {
                // SAFETY: `f.as_mut_ptr()` is non-null and points to an initialized `StringFile`
                // `FILE` whose non-null write callback writes into `file` without mutating the
                // `FILE` and remains valid for the duration of the call.
                unsafe { zero_bt.print_to_file(f.as_mut_ptr()) };
            });
            expect_true!(contains(file.as_bytes(), b"{{{bt:0:0:ra}}}\n"));
        }
    }

    /// PrintWithoutVersion
    #[test]
    fn print_without_version() {
        let mut bt = Backtrace::default();
        bt.push_back(0xffffffff76543210);

        let mut buffer = [0u8; 1024];
        let mut file = StringFile::new(&mut buffer);
        file.with_file(|f| {
            // SAFETY: `f.as_mut_ptr()` is non-null and points to an initialized `StringFile`
            // `FILE` whose non-null write callback writes into `file` without mutating the `FILE`
            // and remains valid for the duration of the call.
            unsafe { bt.print_without_version(f.as_mut_ptr()) };
        });
        expect_false!(contains(file.as_bytes(), b"zx_system_get_version_string"));
        expect_true!(contains(file.as_bytes(), b"{{{bt:0:0xffffffff76543210:ra}}}\n"));
    }
}

/// cpu context exchange tests
#[unittest::suite(name = "cpu_context_exchange")]
mod cpu_context_exchange_tests {
    #[cfg(target_arch = "x86_64")]
    use core::cell::UnsafeCell;
    use core::ffi::{c_int, c_void};
    use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use super::super::CpuContextExchange;
    #[cfg(target_arch = "x86_64")]
    use super::super::GLOBAL_CPU_CONTEXT_EXCHANGE;
    #[cfg(target_arch = "x86_64")]
    use crate::arch_rs::curr_cpu_num as arch_curr_cpu_num;
    use crate::arch_rs::{Iframe, InterruptDisableGuard};
    #[cfg(target_arch = "x86_64")]
    use crate::kernel::deadline::Deadline;
    use crate::kernel::mp::SMP_MAX_CPUS;
    use crate::kernel::scheduler;
    use crate::kernel::thread::{DEFAULT_PRIORITY, ThreadPtr, create_with_priority};
    #[cfg(target_arch = "x86_64")]
    use crate::kernel::timer::Timer;
    use crate::kernel::types::{
        INVALID_CPU, cpu_mask_t, cpu_num_t, cpu_num_to_mask, remove_cpu_from_mask,
    };
    use crate::platform_rs::timer::{DurationMono, InstantMono, current_mono_time};
    use kprint::kprintln;
    #[cfg(target_arch = "x86_64")]
    use pin_init::stack_pin_init;
    #[cfg(target_arch = "x86_64")]
    use unittest::{assert_false, assert_ok};
    use unittest::{expect_err, expect_ge, expect_ok, unwrap_ok};
    use zx_status::Status;
    #[cfg(target_arch = "x86_64")]
    use zx_types::ZX_CLOCK_MONOTONIC;

    fn no_op_notify(_target: cpu_num_t) {}

    /// See that when there's no active request, `handle_request` returns.
    #[test]
    fn no_active_request() {
        let exchange = CpuContextExchange::new(no_op_notify);

        // No one waiting?  No-op.
        let frame = Iframe::default();
        {
            let _irqd = InterruptDisableGuard::new();
            // SAFETY: Interrupts are disabled by `_irqd`, a current `Thread` is active, `0` lies
            // outside the calling thread's stack bounds, `exchange` is a local instance not
            // re-entered on this CPU, and `exchange` remains live on the stack until
            // `handle_request` returns.
            unsafe { exchange.handle_request(0, &frame) };
        }
    }

    /// Timeout
    #[test]
    fn timeout() {
        let exchange = CpuContextExchange::new(no_op_notify);

        // See that we timeout at or after the specified timeout duration.
        let timeout = DurationMono::from_micros(200);
        let (status, delta) = {
            let _irqd = InterruptDisableGuard::new();
            let before = current_mono_time();
            // SAFETY: Interrupts are disabled by `_irqd`, and `no_op_notify` accepts any CPU.
            let status = unsafe { exchange.request_context(0, timeout) };
            let delta = current_mono_time() - before;
            (status, delta)
        };
        expect_err!(status, Status::TIMED_OUT);
        expect_ge!(delta.into_nanos(), timeout.into_nanos());

        // At this point the exchange is "stuck" waiting on a reply from CPU-0.  See
        // that a subsequent request fails with `Status::TIMED_OUT`.
        let status = {
            let _irqd = InterruptDisableGuard::new();
            // SAFETY: Interrupts are disabled by `_irqd`, and `no_op_notify` accepts any CPU.
            unsafe { exchange.request_context(0, timeout) }
        };
        expect_err!(status, Status::TIMED_OUT);
    }

    /// Have one CPU request the context of all others.
    #[test]
    fn one_to_many() {
        struct Shared {
            exchange: CpuContextExchange<fn(cpu_num_t)>,
            ready: AtomicBool,
            stop: AtomicBool,
            num_running: AtomicUsize,
        }

        let shared = Shared {
            exchange: CpuContextExchange::new(no_op_notify),
            ready: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            num_running: AtomicUsize::new(0),
        };

        struct Responder {
            cpu: cpu_num_t,
            thread: Option<ThreadPtr>,
        }

        impl Drop for Responder {
            fn drop(&mut self) {
                if let Some(thread) = self.thread.take() {
                    // SAFETY: Each responder thread is owned exclusively by its `Responder` slot,
                    // is never detached, is not the calling thread, has no live `&Thread`
                    // references, and is joined at most once here in normal thread context where
                    // blocking is permitted with no active `ChainLockTransaction`.
                    unsafe { thread.join(InstantMono::INFINITE) }
                        .expect("responder thread join failed");
                }
            }
        }

        let mut responders: [Responder; SMP_MAX_CPUS] =
            core::array::from_fn(|_| Responder { cpu: INVALID_CPU, thread: None });
        // Declared after `responders` so `Drop` signals `stop` before `Responder::drop` joins
        // already-resumed responder threads, even on early return.
        let _stop_guard = zr::defer(|| shared.stop.store(true, Ordering::SeqCst));
        let mut num_responders: usize = 0;

        let mut mask: cpu_mask_t = scheduler::peek_active_mask();
        let requester: cpu_num_t = remove_cpu_from_mask(&mut mask);
        if requester == INVALID_CPU || mask == 0 {
            kprintln!("not enough active cpus; skipping test");
            return true;
        }

        // This thread will be the requester.
        // SAFETY: Called in normal thread context after threading initialization
        // (`LK_INIT_LEVEL_THREADING`).
        let current = unsafe { ThreadPtr::current() };
        // SAFETY: `current` is the live current thread, and no locks or `ChainLockTransaction` are
        // held.
        let prev_affinity = unsafe { current.set_cpu_affinity(cpu_num_to_mask(requester)) };
        let _restore_affinity = zr::defer(|| {
            // SAFETY: `current` is the live current thread, and no locks or `ChainLockTransaction`
            // are held.
            unsafe { current.set_cpu_affinity(prev_affinity) };
        });

        // `create_with_priority` requires a non-`unsafe` `extern "C" fn(*mut c_void) -> i32` start
        // routine; nesting `responder_fn` inside `one_to_many` ensures it can only be passed to
        // `create_with_priority` with `&shared` below.
        extern "C" fn responder_fn(arg: *mut c_void) -> c_int {
            // SAFETY: `arg` is `core::ptr::from_ref(&shared)` from `one_to_many`'s stack, so it is
            // non-null, properly aligned, and points to an initialized `Shared` with no conflicting
            // `&mut Shared` references, and remains live until `Responder::drop` joins all
            // responder threads before `shared` is dropped.
            let shared: &Shared = unsafe { &*arg.cast::<Shared>() };
            let frame = Iframe::default();

            // Wait to be signaled.
            shared.num_running.fetch_add(1, Ordering::SeqCst);
            while !shared.ready.load(Ordering::SeqCst) && !shared.stop.load(Ordering::SeqCst) {
                libarch::r#yield();
            }

            // Keep going until told to stop.
            while shared.ready.load(Ordering::SeqCst) && !shared.stop.load(Ordering::SeqCst) {
                {
                    let _irqd = InterruptDisableGuard::new();
                    // SAFETY: Interrupts are disabled by `_irqd`, a current `Thread` is active,
                    // `0` lies outside the thread's stack bounds, `shared.exchange` is not
                    // re-entered on this CPU, and `shared.exchange` (via `&Shared`) remains live
                    // until `handle_request` returns.
                    unsafe { shared.exchange.handle_request(0, &frame) };
                }
                libarch::r#yield();
            }
            0
        }

        // One thread for each responder.
        for responder in &mut responders {
            let cpu = remove_cpu_from_mask(&mut mask);
            if cpu == INVALID_CPU {
                break;
            }
            responder.cpu = cpu;
            // SAFETY: `c"cpu context exchange"` is a valid NUL-terminated string, `responder_fn`
            // is a valid entry point that safely reads `arg` (`&shared`, which outlives
            // `responders`), and this runs in normal thread context where blocking is permitted
            // with no active `ChainLockTransaction`.
            let thread = unwrap_ok!(unsafe {
                create_with_priority(
                    c"cpu context exchange".as_ptr(),
                    responder_fn,
                    core::ptr::from_ref(&shared).cast_mut().cast::<c_void>(),
                    DEFAULT_PRIORITY,
                )
            });

            responder.thread = Some(thread);
            // SAFETY: `thread` is a live, newly created thread not yet destroyed, and no locks or
            // `ChainLockTransaction` are held.
            unsafe { thread.set_cpu_affinity(cpu_num_to_mask(responder.cpu)) };
            // SAFETY: `thread` is a non-idle thread not yet joined or destroyed, no spinlocks are
            // held, and no `ChainLockTransaction` is active.
            unsafe { thread.resume() };
            num_responders += 1;
        }

        // Wait for them to start running.
        while shared.num_running.load(Ordering::SeqCst) < num_responders {
            libarch::r#yield();
        }

        // Go!
        shared.ready.store(true, Ordering::SeqCst);

        for responder in &responders[..num_responders] {
            let status = {
                let _irqd = InterruptDisableGuard::new();
                // SAFETY: Interrupts are disabled by `_irqd`, and `no_op_notify` accepts any CPU.
                unsafe { shared.exchange.request_context(responder.cpu, DurationMono::INFINITE) }
            };
            expect_ok!(status.map(drop));
        }

        shared.ready.store(false, Ordering::SeqCst);
    }

    // TODO(maniscalco): Add a ManyToOne test.

    /// NmiInterruptsTimer
    #[test]
    fn nmi_interrupts_timer() {
        #[cfg(target_arch = "x86_64")]
        {
            struct Args {
                timer_fired: AtomicBool,
                status: UnsafeCell<Result<(), Status>>,
            }

            // SAFETY: `status` is only written by the single `timer_cb` invocation before storing
            // `true` to `timer_fired` with `SeqCst` ordering, and only read by the test thread
            // after observing `timer_fired == true` with `SeqCst` ordering and `t.cancel()`.
            unsafe impl Sync for Args {}

            let args = Args {
                timer_fired: AtomicBool::new(false),
                status: UnsafeCell::new(Err(Status::INTERNAL)),
            };

            stack_pin_init!(let t = Timer::init(ZX_CLOCK_MONOTONIC));
            /// # Safety
            ///
            /// - `args` must be non-null, properly aligned for `Args`, and point to an initialized
            ///   `Args` that outlives this callback with no conflicting `&mut Args` references.
            /// - The callback must execute at most once in hard IRQ context with interrupts
            ///   disabled, and `args.status` must not be accessed concurrently while it runs.
            unsafe extern "C" fn timer_cb(_t: *mut Timer, _now: i64, args: *mut c_void) {
                // SAFETY: Per `timer_cb`'s first `# Safety` precondition, `args` is non-null,
                // properly aligned for `Args`, and points to an initialized `Args` that outlives
                // this callback with no conflicting `&mut Args` references.
                let args = unsafe { &*args.cast::<Args>() };
                // SAFETY: Per `timer_cb`'s second `# Safety` precondition, this callback executes
                // in hard IRQ context with interrupts disabled, and `arch_curr_cpu_num()` is a
                // valid CPU number (`is_valid_cpu_num`).
                let status = unsafe {
                    GLOBAL_CPU_CONTEXT_EXCHANGE
                        .request_context(arch_curr_cpu_num(), DurationMono::INFINITE)
                        .map(drop)
                };
                // SAFETY: `args.status.get()` is non-null, aligned, and initialized (from `&Args`
                // and `UnsafeCell`), and per `timer_cb`'s second `# Safety` precondition this
                // callback executes at most once with no concurrent access to `args.status`.
                unsafe { *args.status.get() = status };
                args.timer_fired.store(true, Ordering::SeqCst);
            }
            // SAFETY: `t` is stack-pinned and cancelled below (with no concurrent `set_deadline`,
            // `set_oneshot`, or `cancel` calls) before `t` or `args` is dropped. `timer_cb` is a
            // valid FFI callback whose `# Safety` preconditions are satisfied:
            // `core::ptr::from_ref(&args)` is non-null, properly aligned for `Args`, and points to
            // an initialized `Args` (`args`) that outlives `timer_cb` with no `&mut Args` until
            // `t.cancel()` returns; `Timer::set_deadline` invokes `timer_cb` at most once in
            // interrupt context with interrupts disabled; and this thread does not access
            // `args.status` until after `args.timer_fired` is `true` and `t.cancel()` returns.
            unsafe {
                t.as_ref().set_deadline(
                    &Deadline::infinite_past(),
                    timer_cb,
                    core::ptr::from_ref(&args).cast_mut().cast::<c_void>(),
                );
            }

            // Wait for the timer to fire.
            while !args.timer_fired.load(Ordering::SeqCst) {
                libarch::r#yield();
            }
            assert_false!(t.cancel());

            // See that the timer successfully interrupted itself.
            // SAFETY: The timer callback has completed (`timer_fired` is `true` and `t.cancel()`
            // returned), so no concurrent access to `args.status` exists.
            assert_ok!(unsafe { *args.status.get() });
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            kprintln!("test is x86-only; skipping test");
        }
    }
}
