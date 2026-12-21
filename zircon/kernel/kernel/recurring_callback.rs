// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use crate::arch_rs::{InterruptDisableGuard, curr_cpu_num, ints_disabled};
use crate::kconcurrent::assert_no_transaction_active;
use crate::kernel::deadline::{Deadline, SlackMode, TimerSlack};
use crate::kernel::mp::INVALID_CPU;
use crate::kernel::thread;
use crate::kernel::timer::{Timer, ZX_CLOCK_MONOTONIC};
use crate::ksync_kernel::{KSpinlock, TrackedSpinlock};
use crate::platform_rs::timer::{DurationMono, DurationUnknown, InstantMono};
use core::ffi::c_void;
use core::pin::Pin;
use core::ptr;
use core::sync::atomic::{AtomicU32, Ordering};
use ksync::{KMutex, guarded};
use pin_init::{PinInit, pin_init};
use zx_types::zx_instant_mono_t;

const DEFAULT_INTERVAL: DurationMono = DurationMono::from_seconds(1);
const DEFAULT_SLACK: TimerSlack =
    TimerSlack::new(DurationUnknown(DurationMono::from_millis(10).into_nanos()), SlackMode::Center);

/// Function pointer type for recurring callbacks.
///
/// Invoked in timer interrupt context with interrupts and preemption disabled. A callback must
/// return with interrupts disabled and no active `ChainLockTransaction` (panicking otherwise), and
/// must not call [`StaticRecurringCallback::toggle`] on its own callback (doing so panics).
///
/// Because disabling a callback spins in [`Timer::cancel`] until any in-flight callback finishes
/// (a wait edge invisible to lockdep), callers of [`StaticRecurringCallback::toggle`] must not
/// hold any lock or conflicting `ChainLockTransaction` that the callback may acquire, and
/// callbacks must not form mutual or cyclic [`StaticRecurringCallback::toggle`] calls across
/// distinct instances (which can AB-BA deadlock when racing with external disables).
pub type CallbackFunc = fn();

/// A recurring callback that fires periodically when toggled on.
#[guarded]
struct RecurringCallback {
    #[mutex]
    lock: KMutex<TrackedSpinlock>,
    // Safety invariant: Whenever `lock` is held and `started` is `false`, `timer` is idle
    // (neither queued in any timer list nor active on any CPU), and no `callback_wrapper`
    // invocation is in flight or can start.
    #[guarded_by(lock)]
    started: bool,
    // Safety invariant: Structurally pinned for the lifetime of `Self` (`Self` is `!Unpin` and
    // can only be constructed via `PinInit`). Never accessed via `&mut Timer` or `Pin<&mut Timer>`
    // after initialization. `Self::callback_wrapper` is the sole callback ever registered on it,
    // and `set_oneshot` / `set_oneshot_or_rearm` are never called on it. External `set_deadline` /
    // `cancel` calls are serialized by `lock`, while `callback_wrapper` re-arms it from within the
    // callback without acquiring `lock`.
    #[pin]
    timer: Timer,
    // Safety invariant: Stores `curr_cpu_num()` throughout `(self.func)()` inside
    // `callback_wrapper` and is cleared back to `INVALID_CPU` (with interrupts disabled) before
    // `callback_wrapper` re-arms `timer` or returns; never stores any other CPU's number. This
    // lets `toggle()` detect and panic on same-CPU re-entrant calls before `Timer::cancel()` can
    // return early and violate `started`'s idle-timer invariant.
    callback_active_cpu: AtomicU32,
    func: CallbackFunc,
    interval: DurationMono,
    slack: TimerSlack,
}

// `StaticRecurringCallback::toggle` returns `&'static RecurringCallback` outliving
// `RecurringCallbackInitLock`, and timer callbacks dereference it on arbitrary CPUs.
const _: () = {
    const fn assert_sync<T: Sync>() {}
    assert_sync::<RecurringCallback>();
};

impl RecurringCallback {
    /// Creates an in-place initializer for a `RecurringCallback` with the given `callback`,
    /// `interval`, and `slack`.
    fn init(
        callback: CallbackFunc,
        interval: DurationMono,
        slack: TimerSlack,
    ) -> impl PinInit<Self, core::convert::Infallible> {
        pin_init!(Self {
            lock <- KSpinlock::init(),
            started: false.into(),
            timer <- Timer::init(ZX_CLOCK_MONOTONIC),
            callback_active_cpu: AtomicU32::new(INVALID_CPU),
            func: callback,
            interval,
            slack,
        })
    }

    /// Timer callback invoked periodically to run `func` and re-arm the timer.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// - This function is invoked as the [`Timer`] callback for `cb.timer` in interrupt context
    ///   with interrupts and preemption disabled, `TimerLock` not held, and no
    ///   `ChainLockTransaction` active.
    /// - `arg` is non-null, properly aligned for [`RecurringCallback`], dereferenceable for
    ///   `size_of::<Self>()` bytes within a single live `'static` allocation, and points to a
    ///   valid, initialized, pinned `'static` [`RecurringCallback`] (`cb`) whose initialization
    ///   happens-before this call and that is never accessed via `&mut RecurringCallback`,
    ///   `Pin<&mut RecurringCallback>`, or raw or subfield writes to non-`UnsafeCell` bytes for
    ///   `'static`.
    ///
    /// If these preconditions hold, this function returns with interrupts disabled, `TimerLock`
    /// unlocked (`TimerLock` is private to `timer`), and no `ChainLockTransaction` active, does
    /// not unwind across the `extern "C"` boundary, and does not dereference `_t`, form
    /// `&mut Timer`, mutate non-`UnsafeCell` bytes of `cb.timer`, or drop or move `cb.timer`.
    unsafe extern "C" fn callback_wrapper(
        _t: *mut Timer,
        now: zx_instant_mono_t,
        arg: *mut c_void,
    ) {
        // SAFETY: By this function's `# Safety` contract, `arg` is non-null, properly aligned for
        // `RecurringCallback`, dereferenceable for `size_of::<Self>()` bytes, and points to a
        // valid, initialized `'static` `Self` whose initialization happens-before this call and
        // that has no `&mut Self`, `Pin<&mut Self>`, or non-`UnsafeCell` raw or subfield writes
        // for `'static`.
        let cb: &'static Self = unsafe { &*arg.cast::<Self>() };

        // Record the CPU currently executing `cb.func` so a re-entrant `toggle()` from within
        // `cb.func` is detected and panics before it can call `Timer::cancel()` on the active
        // callback's own CPU and break `started`'s idle-timer invariant. Relaxed ordering suffices
        // because single-variable coherence guarantees a same-CPU read in `toggle()` observes this
        // store, and only this CPU writes `curr_cpu_num()` and clears it to `INVALID_CPU` before
        // returning.
        cb.callback_active_cpu.store(curr_cpu_num(), Ordering::Relaxed);
        (cb.func)();

        // Enforce `Timer::set_deadline`'s callback obligations before clearing
        // `callback_active_cpu`, re-arming, or returning to the timer tick handler.
        assert!(ints_disabled(), "recurring callback re-enabled interrupts");
        assert_no_transaction_active();
        cb.callback_active_cpu.store(INVALID_CPU, Ordering::Relaxed);

        let deadline = Deadline::new((InstantMono(now) + cb.interval).into(), cb.slack);
        // SAFETY:
        // - `Pin::static_ref(&cb.timer)` is `'static`, pinned, initialized, live, and never
        //   accessed via `&mut Timer` or `Pin<&mut Timer>` (by `cb.timer`'s safety invariant).
        // - `(Self::callback_wrapper, arg)` satisfies `Timer::set_deadline`'s callback contract:
        //   `Timer::set_deadline`'s documented invocation guarantees (interrupt context, interrupts
        //   and preemption disabled, `TimerLock` unlocked, no active `ChainLockTransaction`, and
        //   cross-CPU happens-before publication via `TimerLock`) together with `RecurringCallback:
        //   Sync` (asserted at compile time) and `arg` pointing to `'static` `cb` free of `&mut`
        //   aliases and non-`UnsafeCell` writes (by this function's `# Safety` preconditions)
        //   discharge `Self::callback_wrapper`'s `# Safety` preconditions; in turn,
        //   `Self::callback_wrapper`'s `# Safety` postconditions discharge all four of
        //   `Timer::set_deadline`'s callback obligations (interrupts left disabled, `TimerLock`
        //   unlocked since `TimerLock` is private to `timer` and no `ChainLockTransaction` active,
        //   no unwind across `extern "C"`, and no `&mut Timer`, mutation of non-`UnsafeCell` bytes
        //   of `cb.timer`, drop, or move).
        // - This call executes from within `cb.timer`'s callback, which `Timer::set_deadline`'s
        //   documented contract explicitly permits concurrently with an external `Timer::cancel()`
        //   (suppressing the re-arm if cancellation has already started). No external
        //   `set_deadline()` can run concurrently because `started` remains `true` until external
        //   `Timer::cancel()` completes (per `Timer::cancel`'s `# Safety-usable invariant`), and
        //   `set_oneshot` / `set_oneshot_or_rearm` are never called on `cb.timer` (by `cb.timer`'s
        //   safety invariant).
        unsafe {
            Pin::static_ref(&cb.timer).set_deadline(&deadline, Self::callback_wrapper, arg);
        }

        // Reschedule to give the debuglog a chance to run.
        thread::preempt_set_pending();
    }

    /// Toggles the recurring callback on or off.
    fn toggle(&'static self) {
        // Prevent re-entrant `toggle()` from inside `self.func`: per `Timer::cancel`'s documented
        // contract, calling `Timer::cancel()` from within its own callback returns `false`
        // immediately without waiting for the callback to finish, which would break `started`'s
        // idle-timer invariant. Check before acquiring `self.lock` so a re-entrant call racing
        // with an external `toggle()` off panics immediately rather than deadlocking on
        // `self.lock`. `InterruptDisableGuard` prevents migration and timer IRQ entry on the
        // current CPU across the check.
        {
            let _irq = InterruptDisableGuard::new();
            assert!(
                self.callback_active_cpu.load(Ordering::Relaxed) != curr_cpu_num(),
                "RecurringCallback::toggle called from within its own callback",
            );
        }

        ksync::lock!(let mut guard = self.lock_lock());

        if !*guard.started() {
            *guard.as_mut().started_mut() = true;
            let deadline = Deadline::after_mono(self.interval, self.slack);
            // SAFETY:
            // - `Pin::static_ref(&self.timer)` is `'static`, pinned, initialized, live, and never
            //   accessed via `&mut Timer` or `Pin<&mut Timer>` (by `self.timer`'s safety
            //   invariant).
            // - `(Self::callback_wrapper, ptr::from_ref(self))` satisfies `Timer::set_deadline`'s
            //   callback contract: `self: &'static Self` directly guarantees `ptr::from_ref(self)`
            //   is non-null, aligned, dereferenceable for `size_of::<Self>()` bytes within a
            //   single `'static` allocation, valid, initialized, pinned (`Self` is `!Unpin` and
            //   initialized in place via `PinInit`), and free of `&mut Self`, `Pin<&mut Self>`,
            //   and non-`UnsafeCell` raw or subfield writes for `'static`. `RecurringCallback:
            //   Sync` (asserted at compile time), and `RecurringCallbackInitLock` plus
            //   `Timer::set_deadline`'s documented `TimerLock` synchronization publish `self`'s
            //   initialization happens-before any callback invocation on any CPU. Together with
            //   `Timer::set_deadline`'s documented invocation guarantees (interrupt context,
            //   interrupts and preemption disabled, `TimerLock` unlocked, no active
            //   `ChainLockTransaction`), this discharges `Self::callback_wrapper`'s `# Safety`
            //   preconditions; in turn, `Self::callback_wrapper`'s `# Safety` postconditions
            //   discharge all four of `Timer::set_deadline`'s callback obligations (interrupts
            //   left disabled, `TimerLock` unlocked since `TimerLock` is private to `timer` and no
            //   `ChainLockTransaction` active, no unwind across `extern "C"`, and no `&mut Timer`,
            //   mutation of non-`UnsafeCell` bytes of `self.timer`, drop, or move).
            // - `self.lock` is held and `started` was `false`, so by `started`'s safety invariant
            //   `self.timer` is idle and no `callback_wrapper` invocation is in flight; `self.lock`
            //   serializes all external `set_deadline`/`cancel` calls, and `set_oneshot` /
            //   `set_oneshot_or_rearm` are never called on `self.timer`.
            unsafe {
                Pin::static_ref(&self.timer).set_deadline(
                    &deadline,
                    Self::callback_wrapper,
                    ptr::from_ref(self).cast_mut().cast(),
                );
            }
        } else {
            // `callback_wrapper` never acquires `self.lock`, so waiting inside `Timer::cancel()`
            // for an in-flight callback on another CPU cannot deadlock on `self.lock` (see
            // `CallbackFunc` and `StaticRecurringCallback::toggle` for external lock and
            // cross-callback ordering rules). Holding `self.lock` across `cancel()` serializes
            // concurrent external `toggle()` calls (excluding concurrent external arming calls),
            // and clearing `started` only after `cancel()` returns preserves `started`'s
            // idle-timer invariant per `Timer::cancel`'s `# Safety-usable invariant` (which
            // guarantees `self.timer` is idle with any in-callback re-arm dequeued or suppressed
            // and Release-Acquire completion of any prior callback).
            self.timer.cancel();
            *guard.as_mut().started_mut() = false;
        }
    }
}

crate::ksync_kernel::declare_singleton_spinlock!(
    /// Spinlock protecting lazy initialization of `StaticRecurringCallback` instances.
    RecurringCallbackInitLock
);

/// A statically allocated [`RecurringCallback`] that lazily initializes its pinned [`Timer`] on
/// first [`toggle`](Self::toggle).
pub struct StaticRecurringCallback {
    // Safety invariant: Guarded exclusively by the singleton `RecurringCallbackInitLock`. Once
    // initialized in place via `get_or_pin_init`, `cell` is never overwritten, dropped, or mutably
    // borrowed again (no further `&mut RecurringCallback`, `Pin<&mut RecurringCallback>`, or raw
    // or subfield writes to non-`UnsafeCell` bytes occur for `'static`).
    cell: ksync::KOnceCell<RecurringCallback, RecurringCallbackInitLock>,
    func: CallbackFunc,
    interval: DurationMono,
    slack: TimerSlack,
}

impl StaticRecurringCallback {
    /// Creates a new static recurring callback that invokes `func` once per second when toggled on.
    ///
    /// `func` executes in timer interrupt context with interrupts and preemption disabled; see
    /// [`CallbackFunc`] and [`Self::toggle`] for interrupt, transaction, re-entrancy, and lock
    /// ordering requirements.
    pub const fn new(func: CallbackFunc) -> Self {
        Self::new_with_interval(func, DEFAULT_INTERVAL, DEFAULT_SLACK)
    }

    /// Creates a new static recurring callback with an explicit `interval` and `slack`.
    const fn new_with_interval(
        func: CallbackFunc,
        interval: DurationMono,
        slack: TimerSlack,
    ) -> Self {
        assert!(interval.into_nanos() > 0);
        assert!(slack.amount().0 >= 0);
        Self { cell: ksync::KOnceCell::new(), func, interval, slack }
    }

    /// Toggles the recurring callback on or off.
    ///
    /// Because disabling a callback spins in [`Timer::cancel`] until any in-flight callback
    /// finishes (a wait edge invisible to lockdep), callers must not:
    ///
    /// - call `toggle` while holding any lock or conflicting `ChainLockTransaction` that this
    ///   callback's `func` may acquire; or
    /// - form mutual or cyclic `toggle` calls across distinct [`StaticRecurringCallback`]
    ///   callbacks (which can AB-BA deadlock when racing with external disables).
    ///
    /// # Panics
    ///
    /// Panics if called re-entrantly from within this callback's own `func`.
    pub fn toggle(&'static self) {
        let cb: &'static RecurringCallback = {
            ksync::lock!(let mut guard = RecurringCallbackInitLock::get().lock());
            // SAFETY: `guard.token()` belongs to the singleton `RecurringCallbackInitLock` that
            // protects `self.cell`.
            let initialized = unsafe { self.cell.is_initialized(guard.token()) };
            if !initialized {
                // SAFETY: `guard.as_mut().token_mut()` belongs to the singleton
                // `RecurringCallbackInitLock` that protects `self.cell`. `self` has `'static`
                // lifetime, so `self.cell` remains pinned for `'static` as required by `PinInit`.
                // `!initialized` excludes any existing shared reference or timer callback, so the
                // temporary `&mut` returned by `get_or_pin_init` has no shared aliases and is
                // immediately discarded.
                let Ok(_) = unsafe {
                    self.cell.get_or_pin_init(
                        RecurringCallback::init(self.func, self.interval, self.slack),
                        guard.as_mut().token_mut(),
                    )
                };
            }
            // SAFETY: `guard` still holds the singleton `RecurringCallbackInitLock` protecting
            // `self.cell`, and `self.cell` was initialized above (or earlier). `self` is `'static`
            // and `self.cell` is never overwritten, dropped, or mutably borrowed again once
            // initialized (by `self.cell`'s safety invariant), and `RecurringCallback: Sync`
            // (asserted at compile time), so returning `&'static RecurringCallback` outliving
            // `guard` creates no mutable alias or data race.
            unsafe { self.cell.get_unchecked() }.expect("RecurringCallback cell initialized")
        };
        cb.toggle();
    }
}

/// RecurringCallback tests.
#[cfg(ktest)]
#[unittest::suite(name = "recurring_callback")]
mod tests {
    use crate::kernel::mp::{cpu_num_to_mask, get_online_mask};
    use crate::kernel::scheduler::peek_active_mask;
    use crate::kernel::thread::ThreadPtr;
    use crate::kernel::types::{cpu_mask_t, cpu_num_t, remove_cpu_from_mask};
    use crate::platform_rs::timer::current_mono_time;
    use core::cell::Cell;
    use core::marker::PhantomData;
    use core::mem::DropGuard;
    use core::sync::atomic::{AtomicBool, AtomicU64};
    use kprint::kprintln;
    use unittest::{expect_eq, expect_ge, expect_ok, expect_true};

    const TEST_INTERVAL: DurationMono = DurationMono::from_millis(1);
    const TEST_SLACK: TimerSlack = TimerSlack::new(
        DurationUnknown(DurationMono::from_micros(100).into_nanos()),
        SlackMode::Center,
    );
    const CALLBACK_SPIN: DurationMono = DurationMono::from_micros(400);

    static CALLBACK_COUNT: AtomicU64 = AtomicU64::new(0);
    static SPIN_IN_CALLBACK: AtomicBool = AtomicBool::new(false);
    static IN_CALLBACK: AtomicBool = AtomicBool::new(false);
    static TOGGLE_OFF_STARTED: AtomicBool = AtomicBool::new(false);
    static ITER_OVERLAPPED: AtomicBool = AtomicBool::new(false);

    fn test_callback() {
        // Relaxed: standalone test counter; post-disable visibility is synchronized by
        // `Timer::cancel`'s `# Safety-usable invariant` (Release-Acquire completion).
        CALLBACK_COUNT.fetch_add(1, Ordering::Relaxed);
        if SPIN_IN_CALLBACK.load(Ordering::Acquire) {
            IN_CALLBACK.store(true, Ordering::Release);
            // Hold the callback open for a bounded duration (well below `TEST_INTERVAL`) so
            // cross-CPU `toggle()` off reliably overlaps an active callback invocation.
            let spin_until = current_mono_time() + CALLBACK_SPIN;
            while current_mono_time() < spin_until {
                libarch::r#yield();
            }
            if TOGGLE_OFF_STARTED.load(Ordering::Acquire) {
                // Relaxed: read by the test thread only after `Timer::cancel()` returns,
                // synchronized by `Timer::cancel`'s `# Safety-usable invariant`.
                ITER_OVERLAPPED.store(true, Ordering::Relaxed);
            }
            IN_CALLBACK.store(false, Ordering::Release);
        }
    }

    static TEST_CALLBACK: StaticRecurringCallback =
        StaticRecurringCallback::new_with_interval(test_callback, TEST_INTERVAL, TEST_SLACK);

    /// Returns two distinct online, scheduler-active CPUs if at least two exist, or `None`.
    fn two_active_cpus() -> Option<(cpu_num_t, cpu_num_t)> {
        let mut mask = get_online_mask() & peek_active_mask();
        if mask.count_ones() < 2 {
            return None;
        }
        let cpu_a = remove_cpu_from_mask(&mut mask);
        let cpu_b = remove_cpu_from_mask(&mut mask);
        Some((cpu_a, cpu_b))
    }

    /// Pins the current thread to `cpu` and returns its [`ThreadPtr`] alongside a `!Send + !Sync`
    /// guard that restores the previous affinity on drop.
    ///
    /// # Panics
    ///
    /// Panics if `cpu` is not online and scheduler-active when setting affinity, or if the
    /// previously saved affinity mask is no longer satisfiable when the returned guard drops.
    ///
    /// # Safety
    ///
    /// The caller must ensure that this function is called after `LK_INIT_LEVEL_THREADING` on a
    /// live thread, with no thread lock, scheduler queue lock, or `ChainLockTransaction` active
    /// on the current CPU on entry or when the returned guard drops on this same thread.
    ///
    /// If these preconditions hold, the returned [`ThreadPtr`] points to the calling thread and
    /// remains valid only while this thread lives.
    unsafe fn pin_current_to_cpu(cpu: cpu_num_t) -> (ThreadPtr, DropGuard<(), impl FnOnce(())>) {
        // SAFETY: Caller guarantees post-threading context (`LK_INIT_LEVEL_THREADING`).
        let current = unsafe { ThreadPtr::current() };
        // SAFETY: `current` points to the live calling thread, and caller guarantees no thread
        // lock, scheduler queue lock, or `ChainLockTransaction` is active on the current CPU.
        let previous_affinity: cpu_mask_t =
            unsafe { current.set_cpu_affinity(cpu_num_to_mask(cpu)) };
        let not_send_sync: PhantomData<*mut ()> = PhantomData;
        let guard = DropGuard::new((), move |()| {
            let _not_send_sync = not_send_sync;
            // SAFETY: Capturing `not_send_sync: PhantomData<*mut ()>` makes the returned
            // `DropGuard` `!Send + !Sync`, so drop executes on the same live calling thread
            // (`current`), and the caller's `# Safety` contract guarantees no thread lock,
            // scheduler queue lock, or `ChainLockTransaction` is active on the current CPU on
            // drop.
            let _ = unsafe { current.set_cpu_affinity(previous_affinity) };
        });
        (current, guard)
    }

    /// Verifies cross-CPU toggle-off does not deadlock and quiesces periodic callbacks.
    #[test]
    fn toggle_off_races_with_callback_test() {
        const ITERATIONS: usize = 64;
        const CALLBACK_WAIT_TIMEOUT: DurationMono = DurationMono::from_millis(500);
        const PERIODIC_TIMEOUT: DurationMono = DurationMono::from_millis(500);
        const QUIESCENCE_SLEEP: DurationMono = DurationMono::from_millis(50);

        let armed = Cell::new(false);
        let _disarm = DropGuard::new((), |()| {
            SPIN_IN_CALLBACK.store(false, Ordering::Release);
            if armed.get() {
                TEST_CALLBACK.toggle();
                armed.set(false);
            }
        });
        let toggle_on = || {
            TEST_CALLBACK.toggle();
            armed.set(true);
        };
        let toggle_off = || {
            TEST_CALLBACK.toggle();
            armed.set(false);
        };

        if let Some((cpu_a, cpu_b)) = two_active_cpus() {
            // SAFETY: Kernel unit tests run on a live thread after `LK_INIT_LEVEL_THREADING`,
            // and no thread lock, scheduler queue lock, or `ChainLockTransaction` is active on
            // the current CPU here or when `_pin` drops.
            let (current, _pin) = unsafe { pin_current_to_cpu(cpu_a) };
            let mut overlaps: u32 = 0;

            SPIN_IN_CALLBACK.store(true, Ordering::Release);
            for i in 0..ITERATIONS {
                IN_CALLBACK.store(false, Ordering::Relaxed);
                TOGGLE_OFF_STARTED.store(false, Ordering::Relaxed);
                ITER_OVERLAPPED.store(false, Ordering::Relaxed);

                if i > 0 {
                    // SAFETY: By `pin_current_to_cpu`'s postcondition, `current` points to the
                    // live calling thread (which is still running this test), and no thread lock,
                    // scheduler queue lock, or `ChainLockTransaction` is active on the current
                    // CPU.
                    let _ = unsafe { current.set_cpu_affinity(cpu_num_to_mask(cpu_a)) };
                }

                // Arm the timer on `cpu_a` and migrate to `cpu_b` with interrupts disabled so the
                // timer cannot fire on `cpu_a` before this thread has moved to `cpu_b`.
                let migrated_cpu = {
                    let _block_interrupts = InterruptDisableGuard::new();
                    toggle_on();
                    // SAFETY: By `pin_current_to_cpu`'s postcondition, `current` points to the
                    // live calling thread (which is still running this test), and no thread lock,
                    // scheduler queue lock, or `ChainLockTransaction` is active on the current
                    // CPU.
                    let _ = unsafe { current.set_cpu_affinity(cpu_num_to_mask(cpu_b)) };
                    curr_cpu_num()
                };
                expect_eq!(migrated_cpu, cpu_b);

                // Wait with interrupts enabled for the callback to enter on `cpu_a`.
                let wait_deadline = current_mono_time() + CALLBACK_WAIT_TIMEOUT;
                let mut saw_in_callback = false;
                while current_mono_time() < wait_deadline {
                    if IN_CALLBACK.load(Ordering::Acquire) {
                        saw_in_callback = true;
                        break;
                    }
                    libarch::r#yield();
                }
                expect_true!(saw_in_callback);

                // Even iterations race immediately inside `test_callback`; odd iterations stagger
                // across the callback spin to also hit the callback exit / re-arm boundary.
                if saw_in_callback && (i % 2 == 1) {
                    let stagger = DurationMono::from_micros((((i / 2) % 16) * 25) as i64);
                    let spin_until = current_mono_time() + stagger;
                    while current_mono_time() < spin_until {
                        libarch::r#yield();
                    }
                }

                TOGGLE_OFF_STARTED.store(true, Ordering::Release);
                toggle_off();
                if ITER_OVERLAPPED.load(Ordering::Relaxed) {
                    overlaps += 1;
                }
            }
            SPIN_IN_CALLBACK.store(false, Ordering::Release);
            expect_ge!(overlaps, 1);
        } else {
            kprintln!("skipping cross-CPU toggle-off race sweep, fewer than 2 active CPUs");
        }

        // Verify periodic re-arming fires multiple times while enabled.
        let count_before = CALLBACK_COUNT.load(Ordering::Relaxed);
        toggle_on();
        let deadline = current_mono_time() + PERIODIC_TIMEOUT;
        while CALLBACK_COUNT.load(Ordering::Relaxed).wrapping_sub(count_before) < 2
            && current_mono_time() < deadline
        {
            expect_ok!(thread::sleep_relative(DurationMono::from_millis(1)));
        }
        toggle_off();
        let count_after_stop = CALLBACK_COUNT.load(Ordering::Relaxed);
        expect_ge!(count_after_stop.wrapping_sub(count_before), 2);

        // Verify quiescence: no stray callback fires after `toggle_off()` returns.
        expect_ok!(thread::sleep_relative(QUIESCENCE_SLEEP));
        expect_eq!(CALLBACK_COUNT.load(Ordering::Relaxed), count_after_stop);
    }
}
