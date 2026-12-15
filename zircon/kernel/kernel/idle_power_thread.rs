// Copyright 2023 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Platform-independent per-CPU idle/power thread and system suspend coordinator.

use core::cell::UnsafeCell;
#[cfg(console_enabled)]
use core::ffi::c_int;
use core::ffi::c_void;
use core::mem::{offset_of, size_of};
use core::pin::Pin;
use core::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};

use debug::{dprintf, kernel_oops};
use kprint::kprintln;
use ksync::LockToken;
use lazy_init::{AtomicCheck, LazyInit, NoCheck};
use pin_init::{PinInit, pin_data, pin_init};
use zr::static_assert;
use zx_status::Status;
use zx_types::{
    ZX_KOID_KERNEL, ZX_TIME_INFINITE, zx_duration_mono_t, zx_instant_boot_t, zx_instant_mono_t,
};
#[cfg(console_enabled)]
use zx_types::{ZX_OK, zx_duration_boot_t};

use crate::arch_rs::{
    InterruptDisableGuard, blocking_disallowed, curr_cpu_num, enter_idle_state,
    flush_state_and_halt, ints_disabled,
};
use crate::kernel::deadline::{Deadline, TimerSlack};
use crate::kernel::mp::{self, AutounsignalMpUnplugEvent, platform_mp_cpu_hotplug};
use crate::kernel::percpu::PerCpu;
use crate::kernel::scheduler::{
    DownHoldPreemptTimerAction, SchedDuration, ScopedCpuIdleState, peek_active_mask,
};
use crate::kernel::thread::{
    AutoPreemptDisabler, Thread, ThreadPtr, current_preemption_state, preempt_is_enabled,
    reschedule, sleep,
};
use crate::kernel::types::{
    BOOT_CPU_ID, INVALID_CPU, cpu_mask_t, cpu_num_t, cpu_num_to_mask, highest_cpu_set,
};
use crate::kernel::wait_queue::Interruptible;
use crate::pdev_power::PowerCpuState;
use crate::platform_rs::power::{
    PlatformAllowDomainPowerDown, platform_get_cpu_state, platform_supports_suspend_cpu,
    platform_supports_suspend_system, platform_suspend_cpu, platform_suspend_system,
};
#[cfg(console_enabled)]
use crate::platform_rs::timer::zx_nsec;
use crate::platform_rs::timer::{
    DurationMono, InstantBoot, InstantMono, current_boot_time, current_mono_time,
    timer_get_mono_ticks_offset, timer_is_monotonic_paused, timer_pause_monotonic,
    timer_unpause_monotonic, zx_min, zx_msec, zx_sec, zx_usec,
};
use crate::suspend_wakeup_timer::{Callback as SuspendWakeupTimerCallback, SuspendWakeupTimer};
use crate::userabi::vdso::VDso;
use crate::wake_vector::{Diagnostics, WakeEvent, WakeResult};

/// Whether run-loop `ktrace` scopes for state transitions and idle periods are enabled.
const ENABLE_RUNLOOP_TRACING: bool = false;

/// How long to sleep between polls when waiting for a CPU to reach some state (e.g. waiting for
/// the platform to report that it is powered off).
const CPU_STATE_POLL_INTERVAL: zx_duration_mono_t = zx_usec(200);

/// How often to log a message while still waiting for a CPU to power off.
const CPU_POWER_OFF_WAIT_LOG_INTERVAL: zx_duration_mono_t = zx_sec(5);

/// Initial value of `SYSTEM_SUSPEND_STATE`: system is active with zero pending wake events.
const SYSTEM_SUSPEND_STATE_ACTIVE: u64 = 0;

/// High bit of `SYSTEM_SUSPEND_STATE` indicating that system suspend is currently active.
const SYSTEM_SUSPEND_STATE_SUSPENDED_BIT: u64 = 1u64 << 63;

/// Bitmask covering the pending wake event counter in `SYSTEM_SUSPEND_STATE`.
const SYSTEM_SUSPEND_STATE_WAKE_EVENT_PENDING_MASK: u64 = SYSTEM_SUSPEND_STATE_SUSPENDED_BIT - 1;

crate::ktrace::declare_interned_string!(STATE_OFFLINE, "offline");
crate::ktrace::declare_interned_string!(STATE_SUSPEND, "suspend");
crate::ktrace::declare_interned_string!(STATE_ACTIVE, "active");
crate::ktrace::declare_interned_string!(STATE_WAKEUP, "wakeup");

/// The current or target high-level operational state of the CPU. The depth and type of
/// idle/suspend states depend on inputs from other subsystems, such as timer and run queues and
/// system power targets.
///
/// TODO(https://fxbug.dev/42086705): Rationalize this state with mp active / online states.
#[repr(u8)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub enum State {
    /// CPU is actively participating in scheduling.
    #[default]
    Active = 0,
    /// Similar to `Active` with respect to scheduling, but signals that a wakeup occurred.
    Wakeup = 1,
    /// CPU is offline and halted.
    Offline = 2,
    /// CPU is in a low-power suspended state.
    Suspend = 3,
}

impl State {
    /// Converts a raw byte into a [`State`].
    ///
    /// Panics if `raw` does not correspond to a valid [`State`] discriminant.
    const fn from_u8(raw: u8) -> Self {
        match raw {
            0 => Self::Active,
            1 => Self::Wakeup,
            2 => Self::Offline,
            3 => Self::Suspend,
            _ => panic!("invalid IdlePowerThread::State value"),
        }
    }

    /// Returns the interned `ktrace` string corresponding to `self`.
    fn as_interned_string(self) -> &'static crate::ktrace::InternedString {
        match self {
            Self::Offline => STATE_OFFLINE,
            Self::Suspend => STATE_SUSPEND,
            Self::Active => STATE_ACTIVE,
            Self::Wakeup => STATE_WAKEUP,
        }
    }

    /// Returns the human-readable string name of `self`.
    const fn as_str(self) -> &'static str {
        match self {
            Self::Offline => "offline",
            Self::Suspend => "suspend",
            Self::Active => "active",
            Self::Wakeup => "wakeup",
        }
    }
}

/// Evaluates to `true` if the snapshotted state indicates the power thread should be scheduled
/// instead of eligible work because it needs to perform a transition or power management function.
/// Provides accessors to the snapshotted state to facilitate efficient asserts in code paths that
/// have preconditions that should be checked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PendingPowerWorkPredicate {
    current: State,
    target: State,
}

impl PendingPowerWorkPredicate {
    /// Creates a predicate from a snapshotted `(current, target)` state pair.
    #[inline]
    pub const fn new(current: State, target: State) -> Self {
        Self { current, target }
    }

    /// Returns `true` if pending power work requires scheduling the idle/power thread.
    #[inline]
    pub const fn is_pending(self) -> bool {
        (!matches!(self.current, State::Active | State::Wakeup))
            || (self.current as u8 != self.target as u8)
    }

    /// Returns the snapshotted current [`State`].
    #[inline]
    pub const fn current(self) -> State {
        self.current
    }

    /// Returns the snapshotted target [`State`].
    #[inline]
    pub const fn target(self) -> State {
        self.target
    }

    /// Returns `true` if the snapshotted state has settled in `state`, i.e. both the current and
    /// the target state are `state`. A state that is moving toward or away from `state` has not.
    #[inline]
    pub const fn is_settled_in(self, state: State) -> bool {
        self.current as u8 == state as u8 && self.target as u8 == state as u8
    }
}

/// The result of a transition request, including the status code of the request and the current
/// state when the request was made.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct TransitionResult {
    /// Status code of the transition request.
    pub status: Result<(), Status>,
    /// Observed state of the CPU when the transition started or completed.
    pub starting_state: State,
}

/// Whether `transition_active_to_offline_locked` must confirm that the CPU has powered off.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum PowerOffConfirmation {
    /// If the platform does not support querying CPU power state, do not wait for confirmation.
    BestEffort,
    /// If the platform does not support querying CPU power state, fail with
    /// `Status::NOT_SUPPORTED` (leaving the CPU `Offline`).
    Required,
}

/// How `suspend_all_active` suspends the system.
#[derive(Copy, Clone)]
enum SuspendMode<'a> {
    /// Transition the active non-boot CPUs to `Suspend`, then suspend the boot CPU with
    /// `platform_suspend_cpu`. See [`IdlePowerThread::transition_all_active_to_suspend`].
    Cpu,
    /// Transition the active non-boot CPUs to `Offline`, then suspend the system from the boot
    /// CPU with `platform_suspend_system`. See [`IdlePowerThread::suspend_system`].
    ///
    /// Carries proof that [`mp::HotplugLock`] is held across the entire operation.
    System(&'a LockToken<'a, mp::HotplugLock>),
}

impl SuspendMode<'_> {
    /// Returns `true` if `self` is [`Self::System`].
    #[inline]
    const fn is_system(self) -> bool {
        matches!(self, Self::System(_))
    }
}

/// Pair of `(current, target)` states stored atomically in [`IdlePowerThread::state`].
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
struct StateMachine {
    /// Current operational state of the CPU.
    current: State,
    /// Requested target state of the CPU.
    target: State,
}

impl StateMachine {
    /// Shorthand expression for `(Active, Active)`.
    const ACTIVE: Self = Self { current: State::Active, target: State::Active };
    /// Shorthand expression for `(Active, Suspend)`.
    const ACTIVE_TO_SUSPEND: Self = Self { current: State::Active, target: State::Suspend };
    /// Shorthand expression for `(Active, Wakeup)`.
    ///
    /// A wake event redirects the boot CPU's `Active`-to-`Suspend` transition to this state. Like
    /// `(Suspend, Wakeup)`, it is completed by the idle/power thread in `run`, which signals
    /// completion so that `suspend_all_active` observes the canceled suspend.
    const ACTIVE_TO_WAKEUP: Self = Self { current: State::Active, target: State::Wakeup };
    /// Shorthand expression for `(Wakeup, Wakeup)`.
    const WAKEUP: Self = Self { current: State::Wakeup, target: State::Wakeup };
    /// Shorthand expression for `(Suspend, Suspend)`.
    const SUSPEND: Self = Self { current: State::Suspend, target: State::Suspend };
    /// Shorthand expression for `(Suspend, Wakeup)`.
    const SUSPEND_TO_WAKEUP: Self = Self { current: State::Suspend, target: State::Wakeup };

    /// Encodes `(current, target)` into a native-endian `u16` matching `struct StateMachine`.
    #[inline]
    const fn to_u16(self) -> u16 {
        u16::from_ne_bytes([self.current as u8, self.target as u8])
    }

    /// Decodes a native-endian `u16` into its `(current, target)` `StateMachine` pair.
    #[inline]
    const fn from_u16(raw: u16) -> Self {
        let [current, target] = raw.to_ne_bytes();
        Self { current: State::from_u8(current), target: State::from_u8(target) }
    }

    /// Returns `true` if `self` has settled in `state`, i.e. both the current and the target
    /// state are `state`. A state that is moving toward or away from `state` has not.
    #[inline]
    const fn is_settled_in(self, state: State) -> bool {
        self.current as u8 == state as u8 && self.target as u8 == state as u8
    }
}

static_assert!(size_of::<StateMachine>() == size_of::<u16>());
static_assert!(offset_of!(StateMachine, current) == 0);
static_assert!(offset_of!(StateMachine, target) == 1);

/// Atomic wrapper around [`StateMachine`] backed by an [`AtomicU16`].
#[repr(transparent)]
struct StateMachineAtomic(AtomicU16);

impl StateMachineAtomic {
    /// Creates a new `StateMachineAtomic` initialized to `val`.
    #[inline]
    const fn new(val: StateMachine) -> Self {
        Self(AtomicU16::new(val.to_u16()))
    }

    /// Atomically loads the current [`StateMachine`] with memory ordering `order`.
    #[inline]
    fn load(&self, order: Ordering) -> StateMachine {
        StateMachine::from_u16(self.0.load(order))
    }

    /// Atomically stores `val` into the [`StateMachine`] with memory ordering `order`.
    #[inline]
    fn store(&self, val: StateMachine, order: Ordering) {
        self.0.store(val.to_u16(), order);
    }

    /// Performs a strong compare-and-exchange updating `expected` on failure.
    #[inline]
    fn compare_exchange_strong(
        &self,
        expected: &mut StateMachine,
        desired: StateMachine,
        success: Ordering,
        failure: Ordering,
    ) -> bool {
        match self.0.compare_exchange(expected.to_u16(), desired.to_u16(), success, failure) {
            Ok(_) => true,
            Err(actual) => {
                *expected = StateMachine::from_u16(actual);
                false
            }
        }
    }
}

/// Guards the `state` of the subset of secondary (non-boot) CPUs that are actively
/// transitioning in and out of suspension. Modifications to this participating secondary set
/// must be performed under this global lock.
///
/// `transition_all_active_to_suspend` and `suspend_system` obtain the global lock when they
/// obtain the participating secondary set and hold it for the remainder of the method to
/// prevent CPUs unexpectedly going offline.
///
/// For example, unplugging a CPU by transitioning it from active to offline must be done under
/// this lock, as otherwise it could modify the participating secondary set. On the other hand,
/// transitioning a secondary CPU from offline to active need not be done under this lock, as
/// `transition_all_active_to_suspend` itself ignores additional active CPUs after its
/// participating set is acquired.
///
/// Note: `suspend_system` also acquires [`mp::HotplugLock`] (before `TransitionLock`) to
/// serialize secondary CPU offline and [`platform_mp_cpu_hotplug`] resume transitions with
/// [`mp::hotplug_cpu_mask`] and [`mp::unplug_cpu_mask`]. Because `platform_suspend_system`
/// requires that all secondary CPUs be powered off, if a secondary CPU is still coming online
/// concurrently with `suspend_system`, `platform_suspend_system` will fail with
/// `Status::BAD_STATE` and the boot CPU will fall back to `platform_suspend_cpu`. Since
/// `mp::hotplug_cpu_mask` holds `HotplugLock` until the CPUs it started have finished starting
/// up, that can only happen to a CPU started at boot, or left over from a hotplug or resume that
/// timed out.
#[ksync::guarded]
struct TransitionLock {
    #[mutex]
    lock: ksync::KMutex<crate::ksync_kernel::TrackedMutex>,
}

static TRANSITION_LOCK: LazyInit<TransitionLock, NoCheck> = LazyInit::uninit();

impl TransitionLock {
    #[inline]
    fn get() -> &'static Self {
        // SAFETY: `TRANSITION_LOCK` is initialized at `LK_INIT_LEVEL_EARLIEST` in `init_hook`
        // before any caller can access it.
        unsafe { TRANSITION_LOCK.get_unchecked() }
    }
}

/// Provides an interlock between pending wake events and system suspend, preventing suspend entry
/// until there are no pending wake events.
///
/// The low bits count the number of pending (triggered but not yet acknowledged) wake events.
///
/// `SYSTEM_SUSPEND_STATE_SUSPENDED_BIT` is set by `suspend_all_active` when a suspend operation
/// begins. The boot CPU is suspended at most once per suspend operation, so at most one wake event
/// needs to wake it: the first wake event triggered after the bit is set atomically clears the bit
/// and calls `wake_boot_cpu`. Subsequent wake events in the same suspend operation only increment
/// the pending count. If no wake event claims the bit, `suspend_all_active` clears it before
/// resuming the non-boot CPUs. This guarantees that `wake_boot_cpu` cannot be called after the boot
/// CPU has been returned to the `Active` state, even if the wake events that resumed the system are
/// acknowledged and re-triggered while the non-boot CPUs are still resuming.
static SYSTEM_SUSPEND_STATE: AtomicU64 = AtomicU64::new(SYSTEM_SUSPEND_STATE_ACTIVE);

/// When `true`, the boot CPU's idle/power thread suspends with `platform_suspend_system` rather
/// than `platform_suspend_cpu` when it is in the `Suspend` state.
///
/// Set by `suspend_system` (while holding `TransitionLock`) before transitioning the boot CPU to
/// `Suspend`, and cleared by `suspend_system` once that transition has returned (i.e. once the
/// boot CPU has resumed, or the suspend attempt was aborted or timed out). The boot CPU's
/// idle/power thread also clears it if `platform_suspend_system` fails, so that a persistent
/// failure does not prevent it from suspending. Accesses are ordered with respect to the boot
/// CPU's transitions by `state`.
static SYSTEM_SUSPEND_REQUESTED: AtomicBool = AtomicBool::new(false);

/// A timer on the boot timeline used to resume the system at the given boot time if no other wake
/// events occur by then.
static RESUME_TIMER: LazyInit<SuspendWakeupTimer, AtomicCheck> = LazyInit::uninit();

/// A bespoke wake event used by the resume timer handler to wake the system when the resume boot
/// time is reached.
///
/// Initialized in [`init_hook`] at `LK_INIT_LEVEL_EARLIEST` immediately after
/// [`crate::wake_vector::init_global_list_lock`], since registering the wake event acquires the
/// global wake-vector list lock and hooks at the same init level run in an unspecified order.
static RESUME_TIMER_WAKE_EVENT: LazyInit<WakeEvent, NoCheck> = LazyInit::uninit();

/// Returns a reference to the bespoke resume timer [`WakeEvent`].
///
/// # Safety
///
/// `LK_INIT_LEVEL_EARLIEST` (`init_hook`) must have completed so that `RESUME_TIMER_WAKE_EVENT` is
/// initialized.
#[inline]
unsafe fn resume_timer_wake_event() -> &'static WakeEvent {
    // SAFETY: Caller guarantees `RESUME_TIMER_WAKE_EVENT` has been initialized at
    // `LK_INIT_LEVEL_EARLIEST`, and it lives in static storage for the lifetime of the kernel.
    unsafe { RESUME_TIMER_WAKE_EVENT.get_unchecked() }
}

/// Waits until the platform reports (via `platform_get_cpu_state`) that `cpu` is powered off or
/// stopped, or until `timeout_at`.
///
/// Returns `Ok(())` once the platform reports that `cpu` is powered off or stopped,
/// `Err(Status::TIMED_OUT)` if `timeout_at` passes first, or the error returned by
/// `platform_get_cpu_state` (e.g. `Err(Status::NOT_SUPPORTED)` if the platform cannot report CPU
/// power state).
///
/// Logs a message periodically while waiting so that a platform which never reports the CPU
/// powered off does not cause a silent hang (e.g. if `timeout_at` is `ZX_TIME_INFINITE`).
fn wait_for_cpu_power_off(cpu: cpu_num_t, timeout_at: zx_instant_mono_t) -> Result<(), Status> {
    let timeout_at = InstantMono(timeout_at);
    let start = current_mono_time();
    let log_interval = DurationMono(CPU_POWER_OFF_WAIT_LOG_INTERVAL);
    let poll_interval = DurationMono(CPU_STATE_POLL_INTERVAL);
    let mut log_at = start + log_interval;
    loop {
        let state = platform_get_cpu_state(cpu)?;
        if matches!(state, PowerCpuState::Off | PowerCpuState::Stopped) {
            return Ok(());
        }

        let now = current_mono_time();
        if now >= timeout_at {
            core::hint::cold_path();
            return Err(Status::TIMED_OUT);
        }
        if now >= log_at {
            core::hint::cold_path();
            dprintf!(
                INFO,
                "Still waiting for CPU {} to power off after {} ms (state {})\n",
                cpu,
                (now - start).0 / zx_msec(1),
                state as i32,
            );
            log_at = now + log_interval;
        }
        let _ = sleep((now + poll_interval).min(timeout_at));
    }
}

/// Platform-independent per-CPU idle/power thread state.
///
/// Manages the idle, suspend, and offline functions of a CPU. This thread is scheduled whenever
/// there is no eligible work in the run queues of a CPU or a power state management operation is
/// requested for the CPU. The idle/power thread provides the platform-independent run loop for
/// handling these functions and delegates to the platform-specific subsystems for the relevant
/// operations.
#[pin_data]
#[repr(C)]
pub struct IdlePowerThread {
    /// Current and target power state of this CPU (see `TransitionLock`).
    state: StateMachineAtomic,
    /// Completion event signaled when requested transitions finish.
    #[pin]
    complete: AutounsignalMpUnplugEvent,
    /// Underlying kernel [`Thread`] executing [`IdlePowerThread::run`], wrapped in [`zr::Opaque`]
    /// because `construct_first_thread` / `create_idle_thread` constructs it in-place once during
    /// boot before the CPU can ever be observed active, and `revive_idle_power_thread` during CPU
    /// hotplug mutates its interior state in-place under its thread lock.
    #[pin]
    thread: zr::Opaque<Thread>,
    /// CPU ID owning this `IdlePowerThread`, initialized once in `percpu` setup.
    this_cpu: UnsafeCell<cpu_num_t>,
}

// SAFETY: `state` and `complete` are internally synchronized via atomics and spinlocks, `Thread`
// is `Send + Sync`, and `this_cpu` is written once during single-threaded per-CPU initialization
// before secondary CPUs start and only read thereafter.
unsafe impl Send for IdlePowerThread {}
// SAFETY: Shared references only mutate state through atomic operations (`state`), internally
// locked primitives (`complete`), or `Thread`'s synchronized APIs.
unsafe impl Sync for IdlePowerThread {}

impl IdlePowerThread {
    /// Constructs a default `IdlePowerThread` in place.
    ///
    /// Leaves `thread` uninitialized; `construct_first_thread` (boot CPU) and
    /// `create_idle_thread` (secondary CPUs) initialize it in place before the CPU can be observed
    /// active.
    #[inline]
    pub fn init() -> impl PinInit<Self, core::convert::Infallible> {
        pin_init::pin_init!(Self {
            state: StateMachineAtomic::new(StateMachine::ACTIVE),
            complete <- AutounsignalMpUnplugEvent::init_unsignaled(),
            thread: zr::Opaque::uninit(),
            this_cpu: UnsafeCell::new(INVALID_CPU),
        })
    }

    /// Initializes `this_cpu` for this [`IdlePowerThread`] instance during per-CPU construction.
    ///
    /// # Safety
    ///
    /// Must only be called once during per-CPU construction before concurrent access to `self`.
    #[inline]
    pub unsafe fn set_this_cpu(&self, cpu_num: cpu_num_t) {
        // SAFETY: Caller guarantees exclusive access during single-threaded per-CPU construction.
        unsafe { *self.this_cpu.get() = cpu_num };
    }

    /// Returns the CPU number that owns this `IdlePowerThread`.
    #[inline]
    fn cpu_num(&self) -> cpu_num_t {
        // SAFETY: `this_cpu` is written once during `percpu` construction before any
        // `IdlePowerThread` methods run, and is immutable thereafter.
        unsafe { *self.this_cpu.get() }
    }

    /// Performs a compare-and-exchange on `self.state` (see `TransitionLock`).
    #[inline]
    fn compare_exchange_state(&self, expected: &mut StateMachine, desired: StateMachine) -> bool {
        // `AcqRel` on success orders prior state/flag writes (such as
        // `SYSTEM_SUSPEND_REQUESTED`) with the transition; `Acquire` on failure synchronizes
        // with the writer that updated `self.state`.
        self.state.compare_exchange_strong(expected, desired, Ordering::AcqRel, Ordering::Acquire)
    }

    /// Returns a predicate indicating whether the power thread should be scheduled instead of
    /// eligible work because it needs to perform a transition or power management function.
    #[inline]
    pub fn pending_power_work(&self) -> PendingPowerWorkPredicate {
        // `Acquire` synchronizes with state transition requests and completions written to
        // `self.state`.
        let state = self.state.load(Ordering::Acquire);
        PendingPowerWorkPredicate::new(state.current, state.target)
    }

    /// Returns a raw mutable pointer to the underlying [`Thread`] storage.
    #[inline]
    pub fn thread_ptr(&self) -> *mut Thread {
        self.thread.get()
    }

    /// Returns a shared reference to the underlying [`Thread`] instance.
    ///
    /// # Safety
    ///
    /// This CPU's idle [`Thread`] must have been constructed (`construct_first_thread` for the boot
    /// CPU or `create_idle_thread` for secondary CPUs during boot, before the CPU can ever be
    /// observed active).
    #[inline]
    pub unsafe fn thread(&self) -> &Thread {
        // SAFETY: Caller guarantees this CPU's idle `Thread` has been constructed.
        unsafe { &*self.thread.get() }
    }

    /// Returns `true` while a suspend operation is in progress and no wake event has yet claimed
    /// responsibility for waking the boot CPU. See `SYSTEM_SUSPEND_STATE` for details.
    #[inline]
    fn system_suspended() -> bool {
        // `Acquire` pairs with the `Release` updates to `SYSTEM_SUSPEND_STATE` in
        // `suspend_all_active` and the `AcqRel` claim that clears the suspended flag in
        // `trigger_system_wake_event`, ensuring callers observing the suspended flag (or its
        // clearing) also observe all state writes published before suspend entry, teardown, or
        // the claim.
        (SYSTEM_SUSPEND_STATE.load(Ordering::Acquire) & SYSTEM_SUSPEND_STATE_SUSPENDED_BIT) != 0
    }

    /// Returns the number of currently pending system wake events.
    #[inline]
    pub(crate) fn pending_wake_events() -> u64 {
        // Note: wake-event counter decrements in `acknowledge_system_wake_event` use
        // `Ordering::Relaxed`, so `Acquire` here pairs with `Release` updates to the suspend bit in
        // `suspend_all_active` and the `AcqRel` increments in `trigger_system_wake_event`, not
        // wake-event acknowledgements.
        SYSTEM_SUSPEND_STATE.load(Ordering::Acquire) & SYSTEM_SUSPEND_STATE_WAKE_EVENT_PENDING_MASK
    }

    /// Updates the monotonic clock and platform timer according to `current_cpu` and the state
    /// transition that just completed (`from_state` -> `to_state`).
    ///
    /// - If `current_cpu` is the boot CPU and the transition is to `Suspend`, pauses the monotonic
    ///   clock.
    /// - If `current_cpu` is the boot CPU and the transition is from `Suspend` to `Wakeup`, resumes
    ///   the monotonic clock and updates the boot CPU's platform timer.
    /// - If `current_cpu` is the boot CPU and the transition is from `Active` to `Wakeup` (i.e. a
    ///   wake event aborted the `Active`-to-`Suspend` transition), the monotonic clock was never
    ///   paused and nothing needs to be done.
    /// - If `current_cpu` is a secondary CPU and the transition is to `Active`, updates that CPU's
    ///   platform timer.
    ///
    /// The boot CPU is responsible for pausing and resuming the clock since it is the last CPU to
    /// suspend and the first CPU to resume. However, each CPU has its own platform timer that it
    /// must update after the monotonic clock is resumed.
    ///
    /// Operational preconditions:
    ///
    /// - If `current_cpu == BOOT_CPU_ID` and `to_state == State::Suspend`, the monotonic clock
    ///   must not currently be paused and no concurrent `timer_pause_monotonic` or
    ///   `timer_unpause_monotonic` calls may occur.
    /// - If `current_cpu == BOOT_CPU_ID`, `from_state == State::Suspend`, and
    ///   `to_state == State::Wakeup`, the monotonic clock must currently be paused, raw ticks must
    ///   not have regressed since pause, and no concurrent `timer_pause_monotonic` or
    ///   `timer_unpause_monotonic` calls may occur.
    ///
    /// # Safety
    ///
    /// - Interrupts must be disabled (`ints_disabled()`).
    /// - `current_cpu` must be the calling CPU (`curr_cpu_num()`).
    /// - The global `TimerLock` spinlock (`Timer::TimerLock::Get()`) must not be held on the
    ///   calling CPU.
    unsafe fn update_monotonic_clock(current_cpu: cpu_num_t, from_state: State, to_state: State) {
        // Currently, `update_platform_timer`, called below, requires interrupts to be
        // disabled as an optimization. Since this method, `update_monotonic_clock`,
        // happens to be called with interrupts disabled in the main `run` loop, nothing
        // else needs to be done here. Simply assert that interrupts are disabled to
        // ensure that any change to the interrupt disable behavior of the run loop is
        // handled appropriately.
        debug_assert!(ints_disabled());

        if current_cpu == BOOT_CPU_ID {
            if to_state == State::Suspend {
                // If we are suspending the system, the boot CPU has to pause the monotonic clock.
                debug_assert!(from_state == State::Active, "from_state={}", from_state.as_str());
                timer_pause_monotonic();
                return;
            }

            if to_state == State::Wakeup && from_state == State::Suspend {
                // If we are resuming the system, the boot CPU has to resume the monotonic clock.
                // It must also update its platform timer to account for any monotonic timers that
                // are present.
                timer_unpause_monotonic();
                VDso::set_monotonic_ticks_offset(timer_get_mono_ticks_offset());
                // SAFETY: Caller guarantees interrupts are disabled and `TimerLock` is not held
                // on the calling CPU, and `PerCpu::get_current()` returns the calling CPU's
                // `PerCpu`.
                unsafe { PerCpu::get_current().timer_queue.update_platform_timer() };
                return;
            }

            // `Active`-to-`Wakeup`: a wake event aborted the `Active`-to-`Suspend` transition
            // before the boot CPU reached the `Suspend` state, so the monotonic clock was never
            // paused.
            return;
        }

        if to_state == State::Active {
            // If we are resuming the system, the secondary CPUs have to reset their platform
            // timers to account for any monotonic timers that are present.
            // SAFETY: Caller guarantees interrupts are disabled and `TimerLock` is not held on
            // the calling CPU, and `PerCpu::get_current()` returns the calling CPU's `PerCpu`.
            unsafe { PerCpu::get_current().timer_queue.update_platform_timer() };
        }
    }

    /// Called by `mp::unplug_current_cpu` to complete the last steps of taking the CPU offline.
    ///
    /// # Safety
    ///
    /// Must be called in kernel mode (CPL 0 on x86_64) on the unplugging CPU's idle/power thread
    /// with interrupts disabled, an initialized current `Thread`, and no spinlocks or active
    /// `ChainLockTransaction` held, while its target state is [`State::Offline`].
    pub(crate) unsafe fn flush_and_halt(&self) -> ! {
        debug_assert!(ints_disabled());

        // `Acquire` synchronizes with the transition request that set `target` to `Offline`.
        let state = self.state.load(Ordering::Acquire);
        debug_assert!(state.target == State::Offline);
        // `Release` publishes the completed `(Offline, Offline)` state before halting.
        self.state.store(
            StateMachine { current: State::Offline, target: State::Offline },
            Ordering::Release,
        );

        // SAFETY: Caller upholds the kernel-mode/CPL-0, unplugging idle/power thread,
        // interrupt-disabled, initialized current `Thread`, and lock/transaction-free
        // preconditions. `&self` on `!Unpin`, `PinInit`-only `IdlePowerThread` in this diverging
        // call guarantees `core::ptr::from_ref(&*self.complete)` is non-null, properly aligned,
        // initialized, pinned, free of `&mut` aliases, and remains live past
        // `MpUnplugEvent::signal_raw`'s spinlock unlock store.
        unsafe { flush_state_and_halt(core::ptr::from_ref(&*self.complete)) }
    }

    /// Implements the run loop executed by the CPU's idle/power thread.
    ///
    /// # Safety
    ///
    /// Must be invoked exclusively as the entry point of a per-CPU kernel-only idle/power thread.
    pub unsafe fn run(_arg: *mut c_void) -> ! {
        let cpu_num = curr_cpu_num();
        let this_idle_power_thread = &PerCpu::get_current().idle_power_thread;
        let this_scheduler = &PerCpu::get_current().scheduler;

        // The accumulated idle time should always be reset to zero when a CPU comes online. Make
        // sure that CPU hotplug does not leave this member in an inconsistent state with respect
        // to the scheduler bookkeeping when this thread is revived after going offline.
        debug_assert!(this_scheduler.processor_idle_time().raw_value() == 0);

        loop {
            // Disable preemption and interrupts to avoid races between idle power thread requests,
            // handling interrupts, and entering the processor idle state. All pending preemptions
            // are handled at the end of this loop iteration. Pending interrupts may be handled
            // either at the end of this loop iteration or within `enter_idle_state` on
            // architectures that re-enable interrupts there (e.g. x64).
            let _preempt_disabled = AutoPreemptDisabler::new();
            let _interrupt_disable = InterruptDisableGuard::new();

            // `Acquire` synchronizes with transition requests written to `this_idle_power_thread`.
            let mut state = this_idle_power_thread.state.load(Ordering::Acquire);
            let mut state_changed = false;
            let mut transition_success = false;
            if state.target != state.current {
                core::hint::cold_path();
                state_changed = true;
                let trace = crate::ktrace::cpu_begin_scope_cond!(
                    ENABLE_RUNLOOP_TRACING,
                    "kernel:sched",
                    "transition",
                    "from" => state.current.as_interned_string(),
                    "to" => state.target.as_interned_string(),
                );
                dprintf!(
                    INFO,
                    "CPU {}: {} -> {}\n",
                    cpu_num,
                    state.current.as_str(),
                    state.target.as_str(),
                );

                match state.target {
                    State::Active | State::Wakeup | State::Suspend => {
                        // Complete the requested transition, which could be interrupted by a wake
                        // trigger.
                        //
                        // Take care to only update the monotonic clock after we have succeeded in
                        // transitioning to the desired state.
                        let from_state = state.current;
                        let mut expected = state;
                        let desired = StateMachine { current: state.target, target: state.target };
                        transition_success =
                            this_idle_power_thread.compare_exchange_state(&mut expected, desired);
                        if transition_success {
                            debug_assert!(
                                desired.current == desired.target,
                                "current={} target={}",
                                desired.current.as_str(),
                                desired.target.as_str(),
                            );
                            state = desired;
                            // SAFETY: Interrupts are disabled (`InterruptDisableGuard`), `cpu_num`
                            // is the calling CPU, and `TimerLock` is not held on the calling CPU.
                            unsafe {
                                Self::update_monotonic_clock(cpu_num, from_state, desired.current)
                            };
                        } else {
                            core::hint::cold_path();
                            // The only transition that can be interrupted is the boot CPU's
                            // `Active`-to-`Suspend` transition, which a wake event redirects to
                            // `Active`-to-`Wakeup`. Complete the redirected transition here so
                            // that completion is signaled below and `suspend_all_active` observes
                            // the canceled suspend without waiting for its timeout to expire.
                            //
                            // Simply falling through with `state = expected` would signal
                            // completion while the state is still `Active`-to-`Wakeup`, so the
                            // waiter in `transition_from_to` could return `Status::CANCELED` with
                            // `starting_state == State::Active` and trip the
                            // `starting_state == State::Wakeup` assert in `suspend_all_active`.
                            debug_assert!(
                                cpu_num == BOOT_CPU_ID
                                    && expected == StateMachine::ACTIVE_TO_WAKEUP,
                                "cpu={} current={} target={}",
                                cpu_num,
                                expected.current.as_str(),
                                expected.target.as_str(),
                            );
                            if expected == StateMachine::ACTIVE_TO_WAKEUP {
                                let completed = this_idle_power_thread
                                    .compare_exchange_state(&mut expected, StateMachine::WAKEUP);
                                debug_assert!(
                                    completed,
                                    "current={} target={}",
                                    expected.current.as_str(),
                                    expected.target.as_str(),
                                );
                                // SAFETY: Interrupts are disabled (`InterruptDisableGuard`),
                                // `cpu_num` is the calling CPU, and `TimerLock` is not held on the
                                // calling CPU.
                                unsafe {
                                    Self::update_monotonic_clock(
                                        cpu_num,
                                        State::Active,
                                        State::Wakeup,
                                    )
                                };
                                state = StateMachine::WAKEUP;
                            } else {
                                state = expected;
                            }
                        }
                        // Do not signal completion when the boot CPU transitions to `Suspend`. The
                        // boot CPU is suspended last and should not prematurely signal completion
                        // to `suspend_all_active` before actually entering
                        // suspension. If preemption is pending, the boot CPU will abort entering
                        // suspend and loop; delaying the signal allows `wait_deadline` in
                        // `transition_from_to` to observe the canceled state (e.g. `Wakeup`) on
                        // the next transition and return `Status::CANCELED`, or timeout if the
                        // canceled state is not observed.
                        if state.current != State::Suspend || cpu_num != BOOT_CPU_ID {
                            this_idle_power_thread.complete.signal();
                        }
                    }

                    State::Offline => {
                        // Emit the complete event early, since `unplug_current_cpu` will not
                        // return.
                        drop(trace);

                        // Clear any accumulated idle time to ensure consistency with runtime vs.
                        // idle time asserts in the scheduler when the CPU goes back online.
                        this_scheduler.reset_processor_idle_time();

                        // Flush any deferred OPP down-scale owned by this CPU before halting it
                        // so the domain does not remain pinned at a higher OPP once this CPU
                        // stops its timer.
                        // SAFETY: Running on this CPU's idle/power thread with interrupts
                        // disabled and no scheduler queue lock or power-controller lock held.
                        unsafe {
                            this_scheduler
                                .flush_power_level_down_hold(DownHoldPreemptTimerAction::Keep);
                        }

                        // Updating the state and signaling the complete event is handled by
                        // `mp::unplug_current_cpu` when it calls `flush_and_halt`.
                        debug_assert_ne!(cpu_num, BOOT_CPU_ID);
                        // SAFETY: Running on a non-boot unplugging CPU's idle/power thread after
                        // transitioning to `State::Offline`, with interrupts and preemption
                        // disabled, while the CPU is still marked active in the scheduler (before
                        // `MigrateUnpinnedThreads` deactivates it and sets
                        // `arch_set_blocking_disallowed(true)`), not inside an `mp_sync_exec`
                        // callback, and with no spinlocks, `OwnedWaitQueue`s, or active
                        // `ChainLockTransaction` held.
                        unsafe { mp::unplug_current_cpu() };
                    }
                }

                // If the power thread just transitioned to `Active` or `Wakeup`, reschedule to
                // ensure that the run queue is evaluated. Otherwise, this thread may continue to
                // run the idle loop until the next IPI.
                if state.current == State::Active || state.current == State::Wakeup {
                    reschedule();
                }
            }

            let should_suspend_or_idle =
                !state_changed || (transition_success && state.current == State::Suspend);

            if should_suspend_or_idle {
                debug_assert!(ints_disabled());
                debug_assert!(!preempt_is_enabled());

                // Flush any deferred OPP down-scale owned by this CPU, send any pending OPP update
                // request, and reset any stale down-hold preemption timer before checking
                // `preempts_pending()` and entering suspend. Running level-triggered here covers
                // both the initial `Active -> Suspend` edge and any retry after
                // `preempts_pending() != 0`, while staying before the check so nothing after the
                // check can pend a preemption.
                if state.current == State::Suspend {
                    // SAFETY: Running on this CPU's idle/power thread with interrupts disabled and
                    // no scheduler queue lock or power-controller lock held.
                    unsafe {
                        this_scheduler
                            .flush_power_level_down_hold(DownHoldPreemptTimerAction::Reset);
                    }
                }

                // A preempt could become pending between disabling preemption and disabling
                // interrupts above. Handle the preemption instead of attempting to suspend or
                // enter the processor idle state.
                // SAFETY: Interrupts and preemption are disabled on the current CPU, so
                // `current_preemption_state()` points to the current thread's live
                // `PreemptionState`.
                let pending = unsafe { (*current_preemption_state()).preempts_pending() };
                if pending != 0 {
                    core::hint::cold_path();
                    continue;
                }

                // WARNING: Be careful not to do anything that could pend a preemption after the
                // check above.

                if state.current == State::Suspend {
                    core::hint::cold_path();
                    let _trace = crate::ktrace::cpu_begin_scope!("kernel:sched", "suspend");

                    // Make sure our `RESUME_TIMER` has been started if we are the `BOOT_CPU_ID` and
                    // it has a deadline set.
                    if cpu_num == BOOT_CPU_ID {
                        RESUME_TIMER.ensure_started();
                    }

                    // `Relaxed` load suffices because `SYSTEM_SUSPEND_REQUESTED` writes are
                    // ordered before the boot CPU's `state` transition to `Suspend` (`AcqRel`).
                    if cpu_num == BOOT_CPU_ID && SYSTEM_SUSPEND_REQUESTED.load(Ordering::Relaxed) {
                        // `suspend_system` has taken all other CPUs offline. Suspend the whole
                        // system.
                        // SAFETY: Called on the kernel-only boot CPU idle/power thread (no user
                        // `VmAspace` attached) with interrupts and preemption disabled.
                        if let Err(err) = unsafe { platform_suspend_system() } {
                            core::hint::cold_path();
                            // Retrying is unlikely to help (e.g. another CPU was unexpectedly
                            // online). Fall back to `platform_suspend_cpu` for the remainder of
                            // this suspend operation.
                            //
                            // Logging may pend a preemption (see the warning above), but that is
                            // fine here since we will not suspend during this iteration of the
                            // loop.
                            dprintf!(INFO, "platform_suspend_system failed: {}\n", err.into_raw(),);
                            // `Relaxed` store suffices because only the boot CPU idle thread reads
                            // this flag during the current suspend cycle.
                            SYSTEM_SUSPEND_REQUESTED.store(false, Ordering::Relaxed);
                        }
                    } else if platform_supports_suspend_cpu() {
                        // `platform_suspend_cpu` may power down the CPU and its enclosing domain;
                        // publish the deepest index (clamped and scope-demoted by placement).
                        let status = {
                            let _idle_state = ScopedCpuIdleState::enter(cpu_num, u8::MAX);
                            // SAFETY: Called on a kernel-only idle/power thread pinned to this CPU
                            // (no user `VmAspace` attached) with interrupts and preemption
                            // disabled.
                            unsafe { platform_suspend_cpu(PlatformAllowDomainPowerDown::Yes) }
                        };
                        debug_assert!(
                            matches!(
                                status,
                                Ok(()) | Err(Status::ACCESS_DENIED) | Err(Status::INVALID_ARGS)
                            ),
                            "{}",
                            Status::result_into_raw(status),
                        );
                    } else {
                        let _idle_state = ScopedCpuIdleState::enter(cpu_num, 0);
                        // SAFETY: Called on this CPU's idle/power thread with interrupts and
                        // preemption disabled.
                        unsafe { enter_idle_state() };
                    }
                } else {
                    let _trace = crate::ktrace::cpu_begin_scope_cond!(
                        ENABLE_RUNLOOP_TRACING,
                        "kernel:sched",
                        "idle",
                    );

                    let idle_start_time = current_mono_time();
                    {
                        let _idle_state = ScopedCpuIdleState::enter(cpu_num, 0);
                        // SAFETY: Called on this CPU's idle/power thread with interrupts and
                        // preemption disabled.
                        unsafe { enter_idle_state() };
                    }
                    let idle_finish_time = current_mono_time();

                    this_scheduler.add_processor_idle_time(SchedDuration::from_raw(
                        (idle_finish_time - idle_start_time).0,
                    ));
                }

                // END WARNING: Pending preemptions is safe again.
            }
        }
    }

    /// Requests to transition from `Active` to `Offline`.
    ///
    /// After the transition completes, waits until the platform reports (via
    /// `platform_get_cpu_state`) that the CPU is powered off or stopped. If the platform does not
    /// support querying CPU power state, this wait is skipped. If the platform never reports that
    /// the CPU is powered off, this waits until `timeout_at` (i.e. indefinitely, if `timeout_at`
    /// is `ZX_TIME_INFINITE`), logging a message periodically.
    ///
    /// Returns:
    ///
    ///   - `{Status::OK, State::Active}` if the transition was successful.
    ///   - `{Status::OK, State::Offline}` if the state had already settled in `Offline`.
    ///   - `{Status::BAD_STATE, current state}` if the state was neither settled in `Active` nor
    ///     settled in `Offline`, e.g. because the CPU was still coming online
    ///     (`Offline`-to-`Active`).
    ///   - `{Status::TIMED_OUT, State::Active}` if the current state was `Active` and transition
    ///     timeout expired. Note that in this case the request is not withdrawn (once the CPU's
    ///     idle/power thread has begun to take it offline, it cannot be stopped), so the CPU may
    ///     still go `Offline` later.
    ///   - `{Status::TIMED_OUT, starting state}` if the transition completed, but the timeout
    ///     expired before the platform reported that the CPU was powered off. Note that in this
    ///     case, the CPU's state is `Offline`.
    ///   - `{error, starting state}` if the transition completed, but querying the CPU's power
    ///     state failed with `error`. Note that in this case, the CPU's state is `Offline`.
    ///
    /// # Safety
    ///
    /// `self` must be an initialized per-CPU [`IdlePowerThread`] for a non-boot CPU, and the caller
    /// must execute in a normal thread context where blocking is permitted with no spinlocks,
    /// `TransitionLock`, or active `ChainLockTransaction` held.
    pub(crate) unsafe fn transition_active_to_offline(
        &self,
        timeout_at: zx_instant_mono_t,
    ) -> TransitionResult {
        ksync::lock!(let guard = TransitionLock::get().lock_lock());
        // SAFETY: Caller guarantees `self` is an initialized per-CPU `IdlePowerThread` for a
        // non-boot CPU and the calling thread is initialized with blocking permitted and no
        // spinlocks or active `ChainLockTransaction` held.
        unsafe {
            self.transition_active_to_offline_locked(
                timeout_at,
                PowerOffConfirmation::BestEffort,
                guard.token(),
            )
        }
    }

    /// Requests to transition from `Offline` to `Active`.
    ///
    /// Returns:
    ///
    ///   - `{Status::OK, State::Offline}` if the transition was successful.
    ///   - `{Status::OK, State::Active}` if the state had already settled in `Active`.
    ///   - `{Status::BAD_STATE, current state}` if the state was neither settled in `Offline` nor
    ///     settled in `Active`.
    ///   - `{Status::TIMED_OUT, State::Offline}` if the current state was `Offline` and transition
    ///     timeout expired.
    ///
    /// # Safety
    ///
    /// `self` must be an initialized per-CPU [`IdlePowerThread`], the calling CPU's current thread
    /// must be initialized, blocking must be permitted on the current thread, and no spinlocks or
    /// active `ChainLockTransaction` may be held.
    #[inline]
    pub unsafe fn transition_offline_to_active(
        &self,
        timeout_at: zx_instant_mono_t,
    ) -> TransitionResult {
        // SAFETY: Forwarded from caller.
        unsafe { self.transition_from_to(State::Offline, State::Active, timeout_at) }
    }

    /// Transitions this CPU from `Active` to `Offline` while holding `TransitionLock`.
    ///
    /// # Safety
    ///
    /// `self` must be an initialized per-CPU [`IdlePowerThread`] for a non-boot CPU in `'static`
    /// per-CPU storage, the calling CPU's current thread must be initialized, blocking must be
    /// permitted on the current thread, and no spinlocks or active `ChainLockTransaction` may be
    /// held.
    unsafe fn transition_active_to_offline_locked(
        &self,
        timeout_at: zx_instant_mono_t,
        confirmation: PowerOffConfirmation,
        _token: &LockToken<'_, TransitionLockLockClass>,
    ) -> TransitionResult {
        debug_assert_ne!(self.cpu_num(), BOOT_CPU_ID);
        // SAFETY: Forwarded from caller.
        let result = unsafe { self.transition_from_to(State::Active, State::Offline, timeout_at) };
        if result.status.is_err() {
            return result;
        }

        // Wait until the platform reports that the CPU is actually powered off. If the platform
        // does not support querying CPU power state, return immediately (failing if confirmation
        // is required).
        let status = wait_for_cpu_power_off(self.cpu_num(), timeout_at);
        if status.is_ok()
            || (status == Err(Status::NOT_SUPPORTED)
                && confirmation == PowerOffConfirmation::BestEffort)
        {
            return result;
        }
        TransitionResult { status, starting_state: result.starting_state }
    }

    /// Returns the result of a request to transition to `target_state` that could not start
    /// because the state was `observed` instead of the expected state.
    ///
    /// The target state counts as reached only if the state has settled there. A state that is
    /// only moving away from the target state does not count. For example, a CPU that is being
    /// brought online stays `Offline`-to-`Active` until its idle/power thread has made the
    /// transition, although it is already running.
    fn result_without_transition(observed: StateMachine, target_state: State) -> TransitionResult {
        if observed.is_settled_in(target_state) {
            // Indicate that the transition did not occur but the target state is achieved anyway
            // by returning the original state.
            return TransitionResult { status: Ok(()), starting_state: target_state };
        }
        TransitionResult { status: Err(Status::BAD_STATE), starting_state: observed.current }
    }

    /// Requests a state transition from `expected_state` to `target_state` up to `timeout_at`
    /// (see `TransitionLock`).
    ///
    /// # Safety
    ///
    /// `self` must be an initialized per-CPU [`IdlePowerThread`] in `'static` per-CPU storage (so
    /// `self.complete` is an initialized `AutounsignalMpUnplugEvent`), the calling CPU's current
    /// thread must be initialized, blocking must be permitted on the current thread, and no
    /// spinlocks or active `ChainLockTransaction` may be held.
    unsafe fn transition_from_to(
        &self,
        expected_state: State,
        target_state: State,
        timeout_at: zx_instant_mono_t,
    ) -> TransitionResult {
        // Clear any stale completion signals from previous transitions that may have timed out
        // or aborted early. If a stale signal were left pending, `wait_deadline` below would
        // return immediately before the target CPU begins processing the transition, racing with
        // concurrent wake events that modify `state.target` and causing premature cancellation.
        let _ = self.complete.unsignal();
        // Attempt to move from the expected state to the transitional state.
        let mut expected = StateMachine { current: expected_state, target: expected_state };
        let transitional = StateMachine { current: expected_state, target: target_state };
        if !self.compare_exchange_state(&mut expected, transitional) {
            core::hint::cold_path();
            // The move to the transitional state failed. The target state may still have been
            // reached already.
            let result = Self::result_without_transition(expected, target_state);
            if result.status.is_err() {
                // The state is neither the expected state nor settled in the target state.
                dprintf!(
                    INFO,
                    "Failed power state transition, expected(current={}, target={}) \
                     transitional(current={}, target={})\n",
                    expected.current.as_str(),
                    expected.target.as_str(),
                    transitional.current.as_str(),
                    transitional.target.as_str(),
                );
            }
            return result;
        }
        debug_assert!(expected.current == expected_state);

        {
            // Reschedule the CPU for the idle/power thread to expedite handling the transition.
            // Disable interrupts to ensure this thread doesn't migrate to another CPU after
            // sampling the current CPU.
            let _interrupt_disable = InterruptDisableGuard::new();
            let this_cpu = self.cpu_num();
            if this_cpu == curr_cpu_num() {
                reschedule();
            } else {
                mp::reschedule(cpu_num_to_mask(this_cpu), 0);
            }
        }

        // Wait for the transition to the target state to complete or timeout, looping to deal with
        // spurious wakeups.
        loop {
            let status = self.complete.wait_deadline(InstantMono(timeout_at), Interruptible::No);
            if status.is_err() {
                core::hint::cold_path();
                return TransitionResult { status, starting_state: expected_state };
            }
            // `Acquire` synchronizes with the target CPU's state update before `complete.signal()`.
            let state = self.state.load(Ordering::Acquire);

            // If the current or target state changed while waiting, this transition may have been
            // reversed before the current thread could observe the successful transition. This can
            // happen if an interrupt transitions the current CPU from `Suspend` back to `Active`
            // after a successful transition to `Suspend`, but before this thread starts waiting
            // for completion.
            if state.target != target_state {
                core::hint::cold_path();
                return TransitionResult {
                    status: Err(Status::CANCELED),
                    starting_state: state.current,
                };
            }
            if state.current == target_state {
                break;
            }
        }

        // The transition from the expected state to the target state was successful.
        TransitionResult { status: Ok(()), starting_state: expected_state }
    }

    /// Attempts to transition all active CPUs from `Active` to `Suspend` until the specified
    /// resume time. CPUs that are `Offline` before suspend will remain `Offline` after resume
    /// until explicitly transitioned to `Active`.
    ///
    /// Returns the boot-time at which the suspend operation is formally considered to have
    /// started. This value can be used in conjunction with timestamps recorded in wake events to
    /// decide whether a wake vector became signaled before suspend had formally started, or not.
    ///
    /// # Safety
    ///
    /// - Must be called after `LK_INIT_LEVEL_PLATFORM` has completed (`RESUME_TIMER` and
    ///   `RESUME_TIMER_WAKE_EVENT` initialized).
    /// - Must be called from a normal thread context where blocking and CPU affinity changes are
    ///   permitted, with no spinlocks, `TransitionLock`, or active `ChainLockTransaction` held.
    #[inline]
    pub unsafe fn transition_all_active_to_suspend(
        resume_at: zx_instant_boot_t,
    ) -> zx_instant_boot_t {
        // SAFETY: Caller upholds the post-`LK_INIT_LEVEL_PLATFORM`, normal-thread, and lock-free
        // preconditions.
        unsafe { Self::suspend_all_active(resume_at, SuspendMode::Cpu) }
    }

    /// Attempts to suspend the entire system using `platform_suspend_system` until the specified
    /// resume time.
    ///
    /// Similar to [`Self::transition_all_active_to_suspend`], except that rather than
    /// transitioning the active non-boot CPUs to `Suspend`, transitions them to `Offline`
    /// (powering them off). Once the platform has confirmed that every one of them has powered
    /// off, the boot CPU is transitioned to `Suspend` and its idle/power thread suspends the
    /// system with `platform_suspend_system`. If power off cannot be confirmed for every CPU, the
    /// suspend operation is aborted. Upon resume, the non-boot CPUs which were taken offline are
    /// brought back online. (If bringing a CPU back online fails, a `kernel_oops!` is logged and
    /// that CPU remains `Offline` until explicitly transitioned to `Active`. Its timers are
    /// migrated to the boot CPU, but its queued DPCs and pinned threads remain with it until it is
    /// brought back online.) CPUs that are `Offline` before suspend will remain `Offline` after
    /// resume until explicitly transitioned to `Active`.
    ///
    /// If the platform does not support system suspend, or cannot report CPU power state (see
    /// `platform_get_cpu_state`), this behaves like [`Self::transition_all_active_to_suspend`].
    ///
    /// Returns the boot-time at which the suspend operation is formally considered to have
    /// started. This value can be used in conjunction with timestamps recorded in wake events to
    /// decide whether a wake vector became signaled before suspend had formally started, or not.
    ///
    /// # Safety
    ///
    /// - Must be called after `LK_INIT_LEVEL_PLATFORM` has completed (`RESUME_TIMER` and
    ///   `RESUME_TIMER_WAKE_EVENT` initialized).
    /// - Must be called from a normal thread context where blocking and CPU affinity changes are
    ///   permitted, with no spinlocks, [`mp::HotplugLock`], `TransitionLock`, or active
    ///   `ChainLockTransaction` held.
    pub unsafe fn suspend_system(resume_at: zx_instant_boot_t) -> zx_instant_boot_t {
        ksync::lock!(let hotplug_guard = mp::HotplugLock::get().lock());
        // System suspend requires that the platform both support it and be able to confirm that
        // the non-boot CPUs have powered off (see `suspend_all_active`).
        let can_confirm_power_off =
            platform_get_cpu_state(BOOT_CPU_ID) != Err(Status::NOT_SUPPORTED);
        let supports_system = platform_supports_suspend_system();
        // SAFETY: Caller upholds the post-`LK_INIT_LEVEL_PLATFORM`, normal-thread, and lock-free
        // preconditions (`HotplugLock` is acquired above before `TransitionLock`).
        unsafe {
            Self::suspend_all_active(
                resume_at,
                if supports_system && can_confirm_power_off {
                    SuspendMode::System(hotplug_guard.token())
                } else {
                    SuspendMode::Cpu
                },
            )
        }
    }

    /// Implements [`Self::transition_all_active_to_suspend`] and [`Self::suspend_system`].
    ///
    /// # Safety
    ///
    /// - Must be called after `LK_INIT_LEVEL_PLATFORM` has completed (`RESUME_TIMER` and
    ///   `RESUME_TIMER_WAKE_EVENT` initialized).
    /// - Must be called from a normal thread context where blocking and CPU affinity changes are
    ///   permitted, with no spinlocks, `TransitionLock`, or active `ChainLockTransaction` held
    ///   (when `mode` is [`SuspendMode::System`], [`mp::HotplugLock`] is held as proven by its
    ///   token).
    unsafe fn suspend_all_active(
        resume_at: zx_instant_boot_t,
        mode: SuspendMode<'_>,
    ) -> zx_instant_boot_t {
        // Ensure CPUs in `cpus_active_before_suspend` are not modified during the execution of
        // `suspend_all_active`.
        ksync::lock!(let guard = TransitionLock::get().lock_lock());

        // Ensure that the monotonic clock is running and is returned to the running state no
        // matter how we leave this function. This is a CYA check to ensure we don't inadvertently
        // leave the clock paused.
        debug_assert!(!timer_is_monotonic_paused());
        let _ensure_mono_not_paused = zr::defer(|| {
            debug_assert!(!timer_is_monotonic_paused());
        });

        let suspend_start_time = current_boot_time().0;
        if resume_at < suspend_start_time {
            core::hint::cold_path();
            // SAFETY: `suspend_all_active` runs long after `LK_INIT_LEVEL_EARLIEST` (`init_hook`),
            // so `RESUME_TIMER_WAKE_EVENT` has been initialized via `WakeEvent::initialize` and is
            // never destroyed.
            unsafe { resume_timer_wake_event().strobe(current_boot_time().0) };
            return suspend_start_time;
        }

        // SAFETY: `BOOT_CPU_ID` is `0`, and `PerCpu::processor_count()` is initialized to a
        // non-zero count during early boot before `suspend_all_active` can be called.
        let boot_idle_power_thread = &unsafe { PerCpu::get(BOOT_CPU_ID) }.idle_power_thread;

        // Safety net: return the boot CPU to `Active` if a previous suspend operation left it in
        // the `Wakeup` state, so that a stale wakeup cannot abort this suspend operation.
        //
        // This should never be necessary: `wake_boot_cpu` runs at most once per suspend operation
        // (see `SYSTEM_SUSPEND_STATE`), and the previous suspend operation returned the boot CPU
        // to `Active` after waiting for it to complete. If it does happen, report it, since it
        // indicates a bug in the interlock, but recover rather than failing every subsequent
        // suspend operation.
        //
        // This must happen before the suspended flag is set below: no wake event can call
        // `wake_boot_cpu` while the flag is clear, and the `Release` that sets the flag publishes
        // this reset to the wake event that claims it.
        {
            let mut expected = StateMachine::WAKEUP;
            if boot_idle_power_thread.compare_exchange_state(&mut expected, StateMachine::ACTIVE) {
                core::hint::cold_path();
                kernel_oops!("Boot CPU was left in the wakeup state by a previous suspend.\n");
            } else {
                debug_assert!(
                    expected == StateMachine::ACTIVE,
                    "current={} target={}",
                    expected.current.as_str(),
                    expected.target.as_str(),
                );
            }
        }

        // Conditionally set the global suspended flag so that other subsystems can act
        // appropriately during suspend. If there are pending wake events, abort the suspend.
        //
        // The flag is cleared by the first wake event triggered after this point, or below before
        // resuming the non-boot CPUs if no wake event was triggered. See `SYSTEM_SUSPEND_STATE` for
        // details.
        {
            // `Release` on success publishes all prior state writes before setting
            // `SYSTEM_SUSPEND_STATE_SUSPENDED_BIT`, pairing with `Acquire` loads in
            // `system_suspended()` and `pending_wake_events()` and the `AcqRel` claim in
            // `trigger_system_wake_event`. `Relaxed` suffices on failure because suspend is
            // aborted immediately.
            if let Err(expected) = SYSTEM_SUSPEND_STATE.compare_exchange(
                SYSTEM_SUSPEND_STATE_ACTIVE,
                SYSTEM_SUSPEND_STATE_SUSPENDED_BIT,
                Ordering::Release,
                Ordering::Relaxed,
            ) {
                core::hint::cold_path();
                debug_assert!(
                    (expected & SYSTEM_SUSPEND_STATE_SUSPENDED_BIT)
                        != SYSTEM_SUSPEND_STATE_SUSPENDED_BIT
                );
                let pending_wake_events = expected & SYSTEM_SUSPEND_STATE_WAKE_EVENT_PENDING_MASK;
                dprintf!(
                    INFO,
                    "Aborting suspend due to {} pending wake events\n",
                    pending_wake_events,
                );

                // TODO(https://fxbug.dev/348668110): Revisit this logging. Still needed?
                kprintln!("begin dump of pending wake events");
                WakeEvent::dump(&mut debug::dprintf::KernelConsoleWriter, suspend_start_time);
                kprintln!("end dump of pending wake events");

                return suspend_start_time;
            }
        }

        // Move to the boot CPU which will be suspended last.
        // SAFETY: Called from normal thread context with no spinlocks held.
        let previous_affinity =
            unsafe { ThreadPtr::current().set_cpu_affinity(cpu_num_to_mask(BOOT_CPU_ID)) };
        let _restore_affinity = zr::defer(move || {
            // SAFETY: Called on unwind from normal thread context with no spinlocks held.
            let _ = unsafe { ThreadPtr::current().set_cpu_affinity(previous_affinity) };
        });
        debug_assert!(curr_cpu_num() == BOOT_CPU_ID);

        // TODO(eieio): Consider temporarily pinning the `debuglog` notifier thread to the boot CPU
        // to give it a chance to notify readers during the non-boot CPU suspend sequence. This is
        // not needed for correctness, since the `debuglog` critical sections are protected by a
        // spinlock, which prevents the local CPU from being suspended while held. However, given
        // that readers might also get suspended on non-boot CPUs, this may not have much effect on
        // timeliness of log output.

        // Keep track of which non-boot CPUs to resume.
        let cpus_active_before_suspend = peek_active_mask() & !cpu_num_to_mask(BOOT_CPU_ID);
        dprintf!(INFO, "Active non-boot CPUs before suspend: {:#x}\n", cpus_active_before_suspend);

        // Suspend all of the active CPUs besides the boot CPU. For a system suspend, take them
        // offline instead, since `platform_suspend_system` requires that they be powered off.
        dprintf!(
            INFO,
            "{} non-boot CPUs...\n",
            if mode.is_system() { "Taking offline" } else { "Suspending" },
        );

        // TODO(https://fxbug.dev/592002834): If the boot CPU's transition to `Suspend` times out,
        // it may still be transitioning when the suspended flag is cleared below, tripping the
        // `debug_assert!`s there and potentially suspending the boot CPU with no way to wake it.
        // Either remove this timeout and require forward progress, or make the timeout branches
        // robust and test them.
        let suspend_timeout_at = Deadline::after_mono(DurationMono(zx_min(1)), TimerSlack::none());
        let mut cpus_to_suspend = cpus_active_before_suspend;
        let mut cpus_to_resume: cpu_mask_t = 0;
        while cpus_to_suspend != 0 {
            // Stop suspending non-boot CPUs if a wake event has already been triggered. The wake
            // event is moving the boot CPU towards the `Wakeup` state, so attempting to suspend it
            // below would fail anyway.
            if !Self::system_suspended() {
                core::hint::cold_path();
                dprintf!(INFO, "Wake event triggered while suspending non-boot CPUs.\n");
                break;
            }

            let cpu_id = highest_cpu_set(cpus_to_suspend);
            // SAFETY: `cpus_to_suspend` is a subset of `peek_active_mask()`, whose set bits only
            // ever name CPUs `< PerCpu::processor_count()`, and `cpus_to_suspend != 0`.
            let idle_power_thread = &unsafe { PerCpu::get(cpu_id) }.idle_power_thread;
            // For a system suspend, it is critical that each CPU has finished powering off (i.e.
            // completed PSCI CPU_OFF) before the boot CPU calls `platform_suspend_system`, so
            // require confirmation from the platform. If it cannot be confirmed, abort.
            let active_to_suspend_result = if mode.is_system() {
                // SAFETY: `idle_power_thread` is an initialized `'static` per-CPU
                // `IdlePowerThread` for non-boot CPU `cpu_id`, and `suspend_system`'s caller
                // guarantees normal thread context with blocking permitted and no spinlocks or
                // active `ChainLockTransaction` held.
                unsafe {
                    idle_power_thread.transition_active_to_offline_locked(
                        suspend_timeout_at.when().0,
                        PowerOffConfirmation::Required,
                        guard.token(),
                    )
                }
            } else {
                // SAFETY: `idle_power_thread` is an initialized `'static` per-CPU
                // `IdlePowerThread`, and `suspend_system`'s caller guarantees normal thread
                // context with blocking permitted and no spinlocks or active
                // `ChainLockTransaction` held.
                unsafe {
                    idle_power_thread.transition_from_to(
                        State::Active,
                        State::Suspend,
                        suspend_timeout_at.when().0,
                    )
                }
            };
            if let Err(err) = active_to_suspend_result.status {
                core::hint::cold_path();
                // Taking a CPU offline may fail after it has gone offline (e.g. if it was not
                // reported to be powered off before the timeout), or the request may still be
                // pending (if the transition itself timed out), in which case the CPU may yet go
                // offline. Either way, try to bring it back online (see below).
                if mode.is_system() {
                    // `Acquire` synchronizes with state updates on `cpu_id`.
                    let state = idle_power_thread.state.load(Ordering::Acquire);
                    // Its target is `Offline` if it has gone offline or may still go there. A CPU
                    // that is `Offline`-to-`Active` is coming online instead.
                    if state.target == State::Offline {
                        cpus_to_resume |= cpu_num_to_mask(cpu_id);
                    }
                }
                kernel_oops!(
                    "Failed to transition CPU {} to {:s}: {}\n",
                    cpu_id,
                    if mode.is_system() { "offline" } else { "suspend" },
                    err.into_raw(),
                );
                break;
            }

            cpus_to_suspend &= !cpu_num_to_mask(cpu_id);
            cpus_to_resume |= cpu_num_to_mask(cpu_id);
        }

        if cpus_to_suspend != 0 {
            dprintf!(INFO, "Aborting suspend and resuming non-boot CPUs...\n");

            // The boot CPU suspend path below, which dumps the wake events, is skipped, so dump
            // them here to help triage the aborted suspend (e.g. when a wake event triggered while
            // suspending the non-boot CPUs).
            dprintf!(INFO, "Wake events triggered during suspend:\n");
            WakeEvent::dump(&mut debug::dprintf::KernelConsoleWriter, suspend_start_time);
        } else {
            dprintf!(
                INFO,
                "Done {} non-boot CPUs.\n",
                if mode.is_system() { "taking offline" } else { "suspending" },
            );

            // Set the resume timer before suspending the boot CPU.
            if resume_at != ZX_TIME_INFINITE {
                dprintf!(INFO, "Setting boot CPU to resume at time {}\n", resume_at);
                RESUME_TIMER.set_resume_deadline(InstantBoot(resume_at));
            } else {
                // TODO(eieio): Check that at least one wake source is configured if no resume time
                // is set. Maybe this check needs require at least one wake source if the resume
                // time is too far in the future?
                dprintf!(
                    INFO,
                    "No kernel resume timeout set. System will only resume by wake vector.\n",
                );
            }

            // For a system suspend, have the boot CPU's idle/power thread suspend the system
            // rather than just the boot CPU. See `run`.
            if mode.is_system() {
                // `Relaxed` suffices because `transition_from_to` below performs an `AcqRel`
                // RMW on `boot_idle_power_thread.state`.
                SYSTEM_SUSPEND_REQUESTED.store(true, Ordering::Relaxed);
            }

            dprintf!(
                INFO,
                "Attempting to suspend {}...\n",
                if mode.is_system() { "system from boot CPU" } else { "boot CPU" },
            );

            // SAFETY: `boot_idle_power_thread` is an initialized `'static` per-CPU
            // `IdlePowerThread`, and `suspend_system`'s caller guarantees normal thread context
            // with blocking permitted and no spinlocks or active `ChainLockTransaction` held.
            let active_to_suspend_result = unsafe {
                boot_idle_power_thread.transition_from_to(
                    State::Active,
                    State::Suspend,
                    suspend_timeout_at.when().0,
                )
            };

            // Cancel the resume timer in case it wasn't the reason for the wakeup.
            RESUME_TIMER.cancel_timer();

            // `Relaxed` suffices because `boot_idle_power_thread.transition_from_to` has already
            // returned and `TransitionLock` serializes subsequent suspend cycles.
            SYSTEM_SUSPEND_REQUESTED.store(false, Ordering::Relaxed);

            match active_to_suspend_result.status {
                Err(Status::TIMED_OUT) => {
                    dprintf!(INFO, "Timed out waiting for boot CPU to suspend!\n");
                }

                Err(Status::CANCELED) => {
                    dprintf!(INFO, "Boot CPU resumed.\n");
                    debug_assert!(
                        active_to_suspend_result.starting_state == State::Wakeup,
                        "starting_state={}",
                        active_to_suspend_result.starting_state.as_str(),
                    );
                }

                Err(Status::BAD_STATE) => {
                    dprintf!(INFO, "Boot CPU suspend aborted.\n");
                    debug_assert!(
                        active_to_suspend_result.starting_state == State::Wakeup,
                        "starting_state={}",
                        active_to_suspend_result.starting_state.as_str(),
                    );
                }

                other => {
                    debug_assert!(
                        false,
                        "Unexpected result from boot CPU suspend: status={} starting_state={}",
                        Status::result_into_raw(other),
                        active_to_suspend_result.starting_state.as_str(),
                    );
                }
            }

            dprintf!(INFO, "Wake events triggered after/during suspend:\n");
            WakeEvent::dump(&mut debug::dprintf::KernelConsoleWriter, suspend_start_time);
        }

        // Clear the global suspended flag, unless a wake event already claimed it, and return the
        // boot CPU to the `Active` state.
        //
        // This must happen BEFORE resuming the non-boot CPUs: once the flag is clear, no wake event
        // can call `wake_boot_cpu` for the remainder of this suspend operation. Otherwise, a wake
        // event that is acknowledged and re-triggered while the non-boot CPUs are resuming would
        // move the boot CPU from `Active` back to `Wakeup` after it was reset below, leaving it
        // stuck in `Wakeup` after this function returns and causing the next suspend operation to
        // fail.
        {
            // `Release` ensures all suspend teardown stores complete before clearing
            // `SYSTEM_SUSPEND_STATE_SUSPENDED_BIT`, pairing with `Acquire` loads in
            // `system_suspended()` and `pending_wake_events()`. `Acquire` synchronizes with the
            // claim in `trigger_system_wake_event` if a wake event cleared the flag first.
            let previous_suspend_state = SYSTEM_SUSPEND_STATE
                .fetch_and(!SYSTEM_SUSPEND_STATE_SUSPENDED_BIT, Ordering::AcqRel);
            let wake_event_triggered =
                (previous_suspend_state & SYSTEM_SUSPEND_STATE_SUSPENDED_BIT) == 0;

            if wake_event_triggered {
                // Exactly one wake event claimed the flag and called (or is about to call)
                // `wake_boot_cpu`, which moves the boot CPU towards the `Wakeup` state. The wake
                // event may have been triggered on a non-boot CPU that is still active (e.g. when
                // the non-boot CPU suspend loop was aborted), in which case `wake_boot_cpu` may
                // still be in progress, and a redirected transition (`Active`-to-`Wakeup` or
                // `Suspend`-to-`Wakeup`) may not have been completed by the boot CPU's idle/power
                // thread yet. Wait for the boot CPU to reach `Wakeup` and return it to `Active`.
                // `wake_boot_cpu` runs with interrupts disabled and does not block, and the
                // idle/power thread takes precedence over this thread when it has pending power
                // work, so this wait is brief.
                loop {
                    let mut expected = StateMachine::WAKEUP;
                    if boot_idle_power_thread
                        .compare_exchange_state(&mut expected, StateMachine::ACTIVE)
                    {
                        break;
                    }
                    match expected {
                        // `wake_boot_cpu` has not moved the boot CPU towards `Wakeup` yet.
                        StateMachine::ACTIVE
                        | StateMachine::ACTIVE_TO_SUSPEND
                        | StateMachine::SUSPEND
                        // The idle/power thread has not completed the transition to `Wakeup` yet.
                        | StateMachine::ACTIVE_TO_WAKEUP
                        | StateMachine::SUSPEND_TO_WAKEUP => libarch::r#yield(),
                        _ => {
                            debug_assert!(
                                false,
                                "current={} target={}",
                                expected.current.as_str(),
                                expected.target.as_str(),
                            );
                            break;
                        }
                    }
                }
            } else {
                // No wake event claimed the flag, so `wake_boot_cpu` was not called during this
                // suspend operation and the boot CPU should still be `Active`.
                // `Acquire` synchronizes with state updates on the boot CPU.
                let boot_state = boot_idle_power_thread.state.load(Ordering::Acquire);
                debug_assert!(
                    boot_state == StateMachine::ACTIVE,
                    "current={} target={}",
                    boot_state.current.as_str(),
                    boot_state.target.as_str(),
                );
            }
        }

        // Resume all non-boot CPUs that were successfully suspended (or taken offline).
        dprintf!(INFO, "Resuming non-boot CPUs...\n");

        let resume_timeout_at = Deadline::after_mono(DurationMono(zx_min(1)), TimerSlack::none());
        if let SuspendMode::System(hotplug_token) = mode {
            // The CPUs were taken offline via their idle/power threads rather than unplugged (see
            // `suspend_system`), so their `TimerQueue`s, `DpcRunner`s, and pinned threads stayed
            // with them. If a CPU cannot be brought back online, migrate its timers to this CPU
            // (the boot CPU) so that they are not stranded. This is only safe once the CPU is
            // `Offline` (no longer processing tasks) and will not be restarted. Its queued DPCs
            // and pinned threads cannot be migrated (its `DpcRunner` was not shut down), so they
            // remain with it until it is brought back online.
            let migrate_timers_off = |cpu_id: cpu_num_t| {
                // SAFETY: Every caller below passes a `cpu_id` extracted from `cpus_to_resume` or
                // `cpus_started`, both of which are subsets of `peek_active_mask()`, so
                // `(cpu_id as usize) < PerCpu::processor_count()`.
                let cpu = unsafe { PerCpu::get(cpu_id) };
                // `Acquire` synchronizes with `flush_and_halt`'s `Release` store of `Offline`.
                let state = cpu.idle_power_thread.state.load(Ordering::Acquire);
                if !state.is_settled_in(State::Offline) {
                    // The CPU may still be processing tasks (including if it is coming back
                    // online: `Offline`-to-`Active`), so its timers cannot be migrated.
                    kernel_oops!("CPU {} is not offline.  Not migrating its timers.\n", cpu_id);
                    return;
                }
                // SAFETY: The current thread is pinned to the boot CPU (`get_current()`), and we
                // verified above that `cpu_id` has settled in the `Offline` state and will not be
                // restarted.
                unsafe { PerCpu::get_current().timer_queue.transition_off_cpu(&cpu.timer_queue) };
            };

            // Start all of the CPUs first, and then wait for all of them, so that their bring-up
            // overlaps.
            let mut cpus_started: cpu_mask_t = 0;
            while cpus_to_resume != 0 {
                let cpu_id = highest_cpu_set(cpus_to_resume);
                cpus_to_resume &= !cpu_num_to_mask(cpu_id);

                // If taking the CPU offline was aborted before the platform confirmed that it had
                // powered off, it may still be powering off. Starting it before then would fail
                // (e.g. PSCI CPU_ON would return ALREADY_ON), so wait. Normally, the CPU has long
                // since powered off.
                //
                // If the CPU has not yet gone offline at all (its transition to `Offline` timed
                // out and is still pending), it is still processing tasks, so `migrate_timers_off`
                // will leave its timers alone.
                if let Err(err) = wait_for_cpu_power_off(cpu_id, resume_timeout_at.when().0) {
                    kernel_oops!(
                        "CPU {} did not power off: {}.  Leaving it offline.\n",
                        cpu_id,
                        err.into_raw(),
                    );
                    migrate_timers_off(cpu_id);
                    continue;
                }

                // SAFETY: `hotplug_token` proves `HotplugLock` is held, `cpu_id` was confirmed
                // powered off above by `wait_for_cpu_power_off`, and system suspend only runs
                // after boot has completed `platform_early_init` and `platform_init`.
                if let Err(err) = unsafe { platform_mp_cpu_hotplug(cpu_id, hotplug_token) } {
                    kernel_oops!(
                        "Failed to hotplug CPU {}: {}.  Leaving it offline.\n",
                        cpu_id,
                        err.into_raw(),
                    );
                    migrate_timers_off(cpu_id);
                    continue;
                }
                cpus_started |= cpu_num_to_mask(cpu_id);
            }

            // Wait for the started CPUs to finish starting up, exactly as `mp::hotplug_cpu_mask`
            // does, but only until the resume timeout. Until a CPU has finished starting up, it
            // cannot be unplugged.
            let mut cpus_not_started = mp::wait_for_cpus_started(
                cpus_started,
                InstantMono(resume_timeout_at.when().0),
                hotplug_token,
            );
            while cpus_not_started != 0 {
                core::hint::cold_path();
                let cpu_id = highest_cpu_set(cpus_not_started);
                cpus_not_started &= !cpu_num_to_mask(cpu_id);

                // If the platform reports that the CPU is (still) powered off, it never started,
                // so it is safe to migrate its timers. Otherwise, it may yet come online.
                let cpu_state = platform_get_cpu_state(cpu_id);
                let powered_off =
                    matches!(cpu_state, Ok(PowerCpuState::Off) | Ok(PowerCpuState::Stopped));
                kernel_oops!(
                    "Timed out waiting for CPU {} to finish starting up (powered off: {})\n",
                    cpu_id,
                    powered_off as i32,
                );
                if powered_off {
                    migrate_timers_off(cpu_id);
                }
            }
        } else {
            while cpus_to_resume != 0 {
                let cpu_id = highest_cpu_set(cpus_to_resume);
                // SAFETY: `cpus_to_resume` is a subset of `peek_active_mask()`, whose set bits are
                // `< PerCpu::processor_count()`, and `cpus_to_resume != 0`; `suspend_system`'s
                // caller guarantees normal thread context with blocking permitted and no spinlocks
                // or active `ChainLockTransaction` held.
                let suspend_to_active_result = unsafe {
                    PerCpu::get(cpu_id).idle_power_thread.transition_from_to(
                        State::Suspend,
                        State::Active,
                        resume_timeout_at.when().0,
                    )
                };
                if let Err(err) = suspend_to_active_result.status {
                    kernel_oops!(
                        "Failed to transition CPU {} to active: {}\n",
                        cpu_id,
                        err.into_raw(),
                    );
                    break;
                }

                cpus_to_resume &= !cpu_num_to_mask(cpu_id);
            }
            debug_assert!(cpus_to_resume == 0);
        }

        dprintf!(INFO, "Done resuming non-boot CPUs.\n");
        suspend_start_time
    }

    /// Transitions the boot CPU from `StateMachine::SUSPEND` to `StateMachine::SUSPEND_TO_WAKEUP`,
    /// from `StateMachine::ACTIVE_TO_SUSPEND` to `StateMachine::ACTIVE_TO_WAKEUP`, or from
    /// `StateMachine::ACTIVE` to `StateMachine::WAKEUP`.
    ///
    /// # Safety
    ///
    /// The calling CPU's current `Thread` pointer must be initialized, interrupts, preemption, and
    /// blocking (`blocking_disallowed()`) must all be disabled on the calling CPU, and the caller
    /// must have claimed (cleared) `SYSTEM_SUSPEND_STATE_SUSPENDED_BIT` in
    /// `trigger_system_wake_event`, so that this is called at most once per suspend operation.
    unsafe fn wake_boot_cpu() -> WakeResult {
        debug_assert!(ints_disabled());
        debug_assert!(!preempt_is_enabled());
        debug_assert!(blocking_disallowed());

        // Poke the boot CPU when preemption is re-enabled to ensure it responds to the potential
        // state change.
        // SAFETY: Caller guarantees the current `Thread` is initialized and interrupts,
        // preemption, and blocking are disabled on the current CPU, so
        // `current_preemption_state()` points to the current thread's live `PreemptionState` and
        // `preempt_set_pending` preconditions hold.
        unsafe { (*current_preemption_state()).preempt_set_pending(cpu_num_to_mask(BOOT_CPU_ID)) };

        // SAFETY: `BOOT_CPU_ID` is `0`, and `PerCpu::processor_count()` is initialized to a
        // non-zero count during early boot before `wake_boot_cpu` can be called.
        let boot_idle_power_thread = &unsafe { PerCpu::get(BOOT_CPU_ID) }.idle_power_thread;

        // Transition the boot CPU towards the `Wakeup` state. This method may be running on the
        // boot CPU and interrupting the context of the idle/power thread, or running on a non-boot
        // CPU concurrently with the boot CPU's idle/power thread and `suspend_all_active`. Retry
        // until the transition succeeds, since the state may advance concurrently (e.g. from
        // `Active` to `Active`-to-`Suspend`, or from `Active`-to-`Suspend` to `Suspend`) between
        // the load and the compare-exchange.
        // `Acquire` synchronizes with state updates on the boot CPU.
        let mut expected = boot_idle_power_thread.state.load(Ordering::Acquire);
        loop {
            let (desired, result) = match expected {
                // The boot CPU is suspended. Request the idle/power thread to complete the wake
                // up.
                StateMachine::SUSPEND => (StateMachine::SUSPEND_TO_WAKEUP, WakeResult::Resumed),
                // The boot CPU is transitioning from `Active` to `Suspend`. Redirect the transition
                // to `Wakeup` so that the idle/power thread completes it and signals
                // `suspend_all_active`, rather than entering suspend and missing this wake up.
                StateMachine::ACTIVE_TO_SUSPEND => {
                    (StateMachine::ACTIVE_TO_WAKEUP, WakeResult::SuspendAborted)
                }
                // The boot CPU has not started transitioning to `Suspend` yet. Set the state to
                // `Wakeup` to prevent the `Active`-to-`Suspend` transition, which would cause this
                // wake up to be missed.
                StateMachine::ACTIVE => (StateMachine::WAKEUP, WakeResult::SuspendAborted),
                // The system suspend state interlock guarantees that `wake_boot_cpu` is called at
                // most once per suspend operation, so the boot CPU should never already be waking
                // up or awake here.
                _ => {
                    core::hint::cold_path();
                    debug_assert!(
                        false,
                        "current={} target={}",
                        expected.current.as_str(),
                        expected.target.as_str(),
                    );
                    return WakeResult::Resumed;
                }
            };
            if boot_idle_power_thread.compare_exchange_state(&mut expected, desired) {
                return result;
            }
        }
    }

    /// Triggers a system wake event, waking the boot CPU if this is the first wake event triggered
    /// since a suspend operation began.
    ///
    /// # Safety
    ///
    /// The calling CPU's current `Thread` pointer must be initialized, and interrupts, preemption,
    /// and blocking (`blocking_disallowed()`) must all be disabled on the calling CPU.
    #[inline]
    pub unsafe fn trigger_system_wake_event() -> WakeResult {
        debug_assert!(ints_disabled());
        debug_assert!(!preempt_is_enabled());
        debug_assert!(blocking_disallowed());

        // Atomically increment the pending wake event count and claim the suspended flag, if it is
        // set. Clearing the flag in the same atomic operation guarantees that exactly one wake
        // event per suspend operation wakes the boot CPU. See `SYSTEM_SUSPEND_STATE` for details.
        //
        // `Acquire` on success synchronizes with the `Release` that set the suspended flag in
        // `suspend_all_active`, so that `wake_boot_cpu` observes the boot CPU state written before
        // the flag was set. `Release` on success pairs with the `AcqRel` clear in
        // `suspend_all_active`, which waits for the claiming wake event to wake the boot CPU.
        let mut previous = SYSTEM_SUSPEND_STATE.load(Ordering::Relaxed);
        loop {
            let previous_pending_wake_events =
                previous & SYSTEM_SUSPEND_STATE_WAKE_EVENT_PENDING_MASK;
            debug_assert!(
                previous_pending_wake_events != SYSTEM_SUSPEND_STATE_WAKE_EVENT_PENDING_MASK,
                "Pending wake event count overflow!",
            );
            let desired = previous_pending_wake_events + 1;
            match SYSTEM_SUSPEND_STATE.compare_exchange_weak(
                previous,
                desired,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => previous = actual,
            }
        }

        // Wake the boot CPU if this wake event claimed the suspended flag.
        let claimed_suspended_flag = (previous & SYSTEM_SUSPEND_STATE_SUSPENDED_BIT) != 0;
        if claimed_suspended_flag {
            core::hint::cold_path();
            // SAFETY: Caller guarantees the current `Thread` is initialized and interrupts,
            // preemption, and blocking are disabled on the calling CPU, and this wake event
            // claimed the suspended flag above.
            return unsafe { Self::wake_boot_cpu() };
        }
        WakeResult::Active
    }

    /// Acknowledges a pending system wake event.
    #[inline]
    pub fn acknowledge_system_wake_event() {
        // `Relaxed` suffices because the caller already synchronized with the wake event source.
        let previous = SYSTEM_SUSPEND_STATE.fetch_sub(1, Ordering::Relaxed);
        let previous_pending_wake_events = previous & SYSTEM_SUSPEND_STATE_WAKE_EVENT_PENDING_MASK;
        debug_assert!(previous_pending_wake_events != 0, "Pending wake event count underflow!");
    }

    /// Callback invoked at hard-IRQ time on the boot CPU when the resume timer fires.
    fn resume_from_timer_irq(now: InstantBoot, resume_at: InstantBoot) {
        // Verify this handler is running in the correct context.
        debug_assert!(curr_cpu_num() == BOOT_CPU_ID);

        // SAFETY: `RESUME_TIMER` is only initialized at `LK_INIT_LEVEL_PLATFORM` and armed by
        // `suspend_all_active`, both after `LK_INIT_LEVEL_EARLIEST` (`init_hook`) has initialized
        // `RESUME_TIMER_WAKE_EVENT` via `WakeEvent::initialize`, and it is never destroyed.
        let wake_result = unsafe { resume_timer_wake_event().strobe(now.0) };
        let message_prefix = if wake_result == WakeResult::SuspendAborted {
            "Wakeup before suspend completed. Aborting suspend"
        } else {
            "Resuming boot CPU"
        };

        let resume_delta = (now - resume_at).0;
        dprintf!(
            INFO,
            "{} at time {}, {}ns after target resume time.\n",
            message_prefix,
            now.0,
            resume_delta,
        );
    }
}

/// Initializes the global resume timer wake event at `LK_INIT_LEVEL_EARLIEST` and the
/// `SuspendWakeupTimer` instance at `LK_INIT_LEVEL_PLATFORM`.
fn init_hook(level: init::LkInitLevel) {
    if level == init::LK_INIT_LEVEL_EARLIEST {
        // Construct the global wake event list lock, which registering the resume timer wake event
        // acquires. It is constructed here, rather than by its own init hook, as hooks at the same
        // level run in an unspecified order.
        // SAFETY: Called once during single-threaded boot at `LK_INIT_LEVEL_EARLIEST`, before any
        // `WakeEvent` is initialized.
        unsafe { crate::wake_vector::init_global_list_lock() };

        // SAFETY: Called once during single-threaded boot at `LK_INIT_LEVEL_EARLIEST`, before
        // `TRANSITION_LOCK` is first acquired at `LK_INIT_LEVEL_PLATFORM`.
        let Ok(()) = unsafe {
            Pin::static_ref(&TRANSITION_LOCK).init_pin(pin_init!(TransitionLock {
                lock <- ksync::KMutex::init(),
            }))
        };

        // Initialize and register the resume timer wake event.
        let mut diagnostics = Diagnostics::new(ZX_KOID_KERNEL);
        diagnostics.set_extra("suspend timeout");
        // SAFETY: Called once during single-threaded boot at `LK_INIT_LEVEL_EARLIEST` after
        // `init_global_list_lock()`. `RESUME_TIMER_WAKE_EVENT` is not yet initialized, lives in
        // `'static` storage, and is never dropped.
        unsafe {
            let Ok(()) = Pin::static_ref(&RESUME_TIMER_WAKE_EVENT).init_pin(WakeEvent::init());
            Pin::static_ref(RESUME_TIMER_WAKE_EVENT.get_unchecked()).initialize(&diagnostics);
        }
    } else if level == init::LK_INIT_LEVEL_PLATFORM {
        // Create the `SuspendWakeupTimer` after platform drivers have been initialized. This gives
        // systems which use special timer HW to exit suspend a chance to detect and initialize
        // their hardware before we start to use it.
        ksync::lock!(let _guard = TransitionLock::get().lock_lock());
        // SAFETY: Called once at `LK_INIT_LEVEL_PLATFORM` while holding `TransitionLock` before
        // any suspend operation can start; `suspend_all_active` subsequently transitions the boot
        // CPU's `IdlePowerThread::state` with `AcqRel` before the boot CPU's
        // `IdlePowerThread::run` observes `State::Suspend` (`Acquire`) and accesses
        // `RESUME_TIMER`.
        let Ok(()) = unsafe {
            Pin::static_ref(&RESUME_TIMER).init_pin(SuspendWakeupTimer::init(
                SuspendWakeupTimerCallback::new(IdlePowerThread::resume_from_timer_irq),
            ))
        };
    }
}

init::lk_init_hook!(idle_power_thread_earliest, init_hook, init::LK_INIT_LEVEL_EARLIEST);
init::lk_init_hook!(idle_power_thread_platform, init_hook, init::LK_INIT_LEVEL_PLATFORM);

/// Kernel console command handler for `suspend`.
///
/// # Safety
///
/// `argv` must point to a valid array of at least `argc` [`crate::console::CmdArgs`] elements,
/// where `argc >= 1` and each element's `arg_str` is a valid null-terminated C string.
#[cfg(console_enabled)]
unsafe extern "C" fn cmd_suspend(
    argc: c_int,
    argv: *const crate::console::CmdArgs,
    _flags: u32,
) -> c_int {
    // SAFETY: The caller guarantees `argc >= 1` and `argv` points to at least `argc` initialized
    // `CmdArgs` elements.
    let argv = unsafe { core::slice::from_raw_parts(argv, argc as usize) };
    let usage = || -> c_int {
        kprintln!("usage:");
        kprintln!("{:s} enter <resume delay> <m|s|ms|us|ns> [cpu|system]", argv[0].as_str());
        kprintln!("{:s} wake-events", argv[0].as_str());
        Status::INTERNAL.into_raw()
    };

    if argc < 2 {
        return usage();
    }

    if argv[1].as_str() == "enter" {
        if !(4..=5).contains(&argc) {
            return usage();
        }

        let mut suspend_system = false;
        if argc == 5 {
            if argv[4].as_str() == "system" {
                suspend_system = true;
            } else if argv[4].as_str() != "cpu" {
                kprintln!("Invalid mode: {:s}", argv[4].as_str());
                return usage();
            }
        }

        let mut delay: zx_duration_boot_t = argv[2].arg_int;
        let units = argv[3].as_str();
        if units == "m" {
            delay = zx_min(delay);
        } else if units == "s" {
            delay = zx_sec(delay);
        } else if units == "ms" {
            delay = zx_msec(delay);
        } else if units == "us" {
            delay = zx_usec(delay);
        } else if units == "ns" {
            delay = zx_nsec(delay);
        } else {
            kprintln!("Invalid units: {:s}", units);
            return usage();
        }

        let resume_at = current_boot_time().0.saturating_add(delay);
        if suspend_system {
            // SAFETY: `CMD_SUSPEND` is registered with `CMD_AVAIL_NORMAL`, so `cmd_suspend` runs
            // in normal thread context after `LK_INIT_LEVEL_PLATFORM` with no locks held.
            unsafe { IdlePowerThread::suspend_system(resume_at) };
        } else {
            // SAFETY: `CMD_SUSPEND` is registered with `CMD_AVAIL_NORMAL`, so `cmd_suspend` runs
            // in normal thread context after `LK_INIT_LEVEL_PLATFORM` with no locks held.
            unsafe { IdlePowerThread::transition_all_active_to_suspend(resume_at) };
        }
        return ZX_OK;
    }

    if argv[1].as_str() == "wake-events" {
        if argc != 2 {
            return usage();
        }

        kprintln!("Wake events:");
        WakeEvent::dump(&mut debug::dprintf::KernelConsoleWriter, 0);
        return ZX_OK;
    }

    kprintln!("unknown command");
    usage()
}

#[cfg(console_enabled)]
crate::console::static_command!(
    CMD_SUSPEND,
    c"suspend".as_ptr(),
    c"processor suspend commands".as_ptr(),
    cmd_suspend,
    crate::console::CMD_AVAIL_NORMAL
);

/// Unit tests for [`IdlePowerThread`] system suspend and resume behavior.
#[cfg(ktest)]
#[unittest::suite(name = "idle_power_thread_rust")]
mod tests {
    use crate::arch_rs::set_blocking_disallowed;
    use crate::kernel::thread::{DEFAULT_PRIORITY, create_with_priority, sleep_relative};
    use core::ffi::CStr;
    use phys_handoff::{Handoff, Optional};
    #[cfg(target_arch = "aarch64")]
    use unittest::expect_ne;
    use unittest::{
        assert_eq, assert_true, expect_eq, expect_false, expect_ge, expect_le, expect_ok,
        expect_true, unwrap_ok, unwrap_some,
    };
    use zx_types::ZX_TIME_INFINITE_PAST;

    /// Whether physboot identified the board as Iris via `ZBI_TYPE_PLATFORM_ID`.
    ///
    /// The physboot hand-off is torn down before kernel unit tests run, so the answer is latched
    /// by `latch_is_iris_platform` at `LK_INIT_LEVEL_EARLIEST`. `Relaxed` accesses are sufficient:
    /// the flag is written once on the boot CPU before secondary CPUs start and guards no other
    /// state.
    static IS_IRIS_PLATFORM: AtomicBool = AtomicBool::new(false);

    /// Latches [`IS_IRIS_PLATFORM`] from physboot's `ZBI_TYPE_PLATFORM_ID` hand-off item.
    fn latch_is_iris_platform(_level: init::LkInitLevel) {
        // SAFETY: `LK_INIT_LEVEL_EARLIEST` hooks run once on the boot CPU before any secondary CPU
        // starts, after `post_handoff_bootstrap` sets `gPhysHandoff` and before `end_handoff`
        // clears it, and the reference is not held past this function.
        let handoff = unsafe { Handoff::get() };
        let is_iris = matches!(
            &handoff.platform_id,
            Optional::Some(id)
                if CStr::from_bytes_until_nul(&id.board_name).is_ok_and(|name| name == c"iris")
        );
        IS_IRIS_PLATFORM.store(is_iris, Ordering::Relaxed);
    }

    init::lk_init_hook!(
        idle_power_thread_test_platform_id,
        latch_is_iris_platform,
        init::LK_INIT_LEVEL_EARLIEST
    );

    /// Verifies that `IdlePowerThread::suspend_system` serializes against `mp::HotplugLock`.
    #[test]
    fn suspend_system_serializes_with_hotplug_lock() {
        struct WorkerState {
            entered: AtomicBool,
            completed: AtomicBool,
            suspend_start: AtomicU64,
        }

        extern "C" fn worker_entry(arg: *mut c_void) -> c_int {
            // SAFETY: `arg` points to `state` on the stack of
            // `suspend_system_serializes_with_hotplug_lock`, which joins this thread before
            // `state` goes out of scope.
            let state = unsafe { &*(arg as *const WorkerState) };
            // `Release` pairs with `Acquire` in the test thread's wait loop.
            state.entered.store(true, Ordering::Release);
            // SAFETY: Runs on a normal kernel thread after `LK_INIT_LEVEL_PLATFORM` with no locks
            // held.
            let start = unsafe { IdlePowerThread::suspend_system(ZX_TIME_INFINITE_PAST) };
            // `Relaxed` suffices because `completed.store(..., Release)` below publishes `start`.
            state.suspend_start.store(start as u64, Ordering::Relaxed);
            // `Release` pairs with `Acquire` loads of `completed` (and `worker.join`) on the test
            // thread.
            state.completed.store(true, Ordering::Release);
            0
        }

        let had_unreported = WakeEvent::has_pending_wake_events();
        let _cleanup = zr::defer(|| {
            if !had_unreported {
                WakeEvent::discard_wake_event_report();
            }
        });

        let before = current_boot_time().0;
        let state = WorkerState {
            entered: AtomicBool::new(false),
            completed: AtomicBool::new(false),
            suspend_start: AtomicU64::new(0),
        };
        let state_ref = &state;

        let worker = {
            ksync::lock!(let _hotplug_guard = mp::HotplugLock::get().lock());

            // SAFETY: `worker_entry` and `state_ref` are valid, and `worker` is joined below
            // before `state` goes out of scope.
            let worker = unwrap_ok!(unsafe {
                create_with_priority(
                    c"suspend_hotplug_lock".as_ptr(),
                    worker_entry,
                    (&raw const *state_ref).cast_mut().cast::<c_void>(),
                    DEFAULT_PRIORITY,
                )
            });
            // SAFETY: `worker` was just created and has not been resumed or joined yet.
            unsafe { worker.resume() };

            while !state_ref.entered.load(Ordering::Acquire) {
                let _ = sleep_relative(DurationMono(zx_usec(200)));
            }
            // Give the worker thread time to reach `HotplugLock::lock()` and verify it cannot
            // complete `suspend_system` while `_hotplug_guard` is held.
            let _ = sleep_relative(DurationMono(zx_msec(10)));
            expect_false!(state_ref.completed.load(Ordering::Acquire));
            worker
        };

        // SAFETY: `worker` was created above and has not been joined yet.
        let ret = unwrap_ok!(unsafe { worker.join(InstantMono::INFINITE) });
        expect_eq!(ret, 0);
        expect_true!(state_ref.completed.load(Ordering::Acquire));
        let suspend_start = state_ref.suspend_start.load(Ordering::Relaxed) as zx_instant_boot_t;
        expect_ge!(suspend_start, before);
        expect_le!(suspend_start, current_boot_time().0);
    }

    /// Verifies that `SuspendMode::System` restores all active CPUs after system suspend/resume.
    #[test]
    fn suspend_all_active_system_mode_restores_cpus() {
        // Exercises the `System` mode of `suspend_all_active` (used by `suspend_system`)
        // regardless of whether the platform supports `platform_suspend_system`. The non-boot CPUs
        // are taken offline (waiting for the platform to confirm that they have powered off), the
        // boot CPU suspends the system (or, if system suspend is not supported, falls back to
        // suspending just itself) until the resume timer fires, and then the non-boot CPUs are
        // brought back online. Verifies that every CPU which was online and active beforehand is
        // online and active again afterwards.
        #[cfg(target_arch = "riscv64")]
        {
            // TODO(https://fxbug.dev/42086046): Re-enable when RISC-V supports CPU hotplug.
            kprintln!("skipping test, hotplug only supported on x64 and arm64");
        }

        #[cfg(not(target_arch = "riscv64"))]
        {
            if IS_IRIS_PLATFORM.load(Ordering::Relaxed) {
                // Entering `PSCI64_SYSTEM_SUSPEND` in a standalone ZBI test on Iris without
                // userspace powering down `LPB_STATE_AMBIENT_SUSPEND_OFF_BITS` causes CPM firmware
                // panic `0xc00c` (https://fxbug.dev/585556915).
                kprintln!(
                    "skipping test on Iris without userspace suspend coordination \
                     (https://fxbug.dev/585556915)"
                );
                return true;
            }

            // System mode requires that the platform be able to confirm that CPUs have powered
            // off.
            if platform_get_cpu_state(BOOT_CPU_ID) == Err(Status::NOT_SUPPORTED) {
                kprintln!("platform_get_cpu_state is not supported, skipping test");
                return true;
            }

            let online_before = mp::get_online_mask();
            let active_before = peek_active_mask();

            {
                ksync::lock!(let hotplug_guard = mp::HotplugLock::get().lock());
                // SAFETY: Kernel unit tests run in normal thread context after
                // `LK_INIT_LEVEL_PLATFORM` with no other locks held.
                unsafe {
                    IdlePowerThread::suspend_all_active(
                        current_boot_time().0.saturating_add(zx_msec(100)),
                        SuspendMode::System(hotplug_guard.token()),
                    );
                }
            }

            // `suspend_all_active` waits for each CPU that it brought back online to finish
            // starting up, so they must all be ready again as soon as it returns.
            let mut ready_after: cpu_mask_t = 0;
            for cpu in 0..(PerCpu::processor_count() as cpu_num_t) {
                if mp::is_cpu_ready(cpu) {
                    ready_after |= cpu_num_to_mask(cpu);
                }
            }
            expect_eq!(active_before, ready_after & active_before);

            // A CPU is only ready once it is online and active, so the online and scheduler active
            // masks are back as well.
            expect_eq!(online_before, mp::get_online_mask());
            expect_eq!(active_before, peek_active_mask());

            #[cfg(target_arch = "aarch64")]
            {
                // Some state the kernel sets at boot is lost when a CPU powers down, so make sure
                // the resume path restored it on every CPU that may have powered down. Run on each
                // CPU and check:
                // - PSTATE.PAN is set (when FEAT_PAN is implemented). It is not saved and restored
                //   per-thread, so if a CPU had resumed with PAN clear, the threads it switches to
                //   would observe it clear as well.
                // - The OS lock is clear. A cold reset sets it, and while set it disables
                //   breakpoint, watchpoint and software step exceptions.
                // - The PMU is set up as at boot (when FEAT_PMUv3 is implemented), so that the
                //   cycle counter counts and EL0 may read it.
                // SAFETY: Called from normal thread context with no spinlocks held.
                let previous_affinity = unsafe { ThreadPtr::current().get_cpu_affinity() };
                let _restore = zr::defer(move || {
                    // SAFETY: Restores the original CPU affinity on unwind.
                    let _ = unsafe { ThreadPtr::current().set_cpu_affinity(previous_affinity) };
                });
                for cpu in 0..(PerCpu::processor_count() as cpu_num_t) {
                    if (active_before & cpu_num_to_mask(cpu)) == 0 {
                        continue;
                    }
                    // SAFETY: Pins the test thread to `cpu` with no spinlocks held.
                    let _ = unsafe { ThreadPtr::current().set_cpu_affinity(cpu_num_to_mask(cpu)) };
                    if crate::arch_rs::arm64::arm64_mmu_features_pan() {
                        // SAFETY: `arm64_mmu_features_pan()` confirmed `FEAT_PAN` is supported on
                        // every online CPU, and kernel code executes at EL1 or higher
                        // (`CurrentEL.EL >= 1`).
                        let pan = unsafe { crate::arch_rs::arm64::arm64_read_pan() };
                        if pan == 0 {
                            kprintln!("PSTATE.PAN is clear on CPU {}", cpu);
                        }
                        expect_ne!(0u64, pan);
                    }
                    let os_lock = libarch::arm64::OSLSR_EL1.read().oslk();
                    if os_lock {
                        kprintln!("The OS lock is set on CPU {}", cpu);
                    }
                    expect_false!(os_lock);
                    let (boot, now) = (
                        crate::arch_rs::arm64::Arm64PmuSetup::expected(),
                        crate::arch_rs::arm64::Arm64PmuSetup::current(),
                    );
                    if now != boot {
                        dprintf!(ALWAYS, "PMU on CPU {}: {:?}, at boot {:?}\n", cpu, now, boot);
                    }
                    expect_true!(now == boot);
                }
            }
        }
    }

    /// Verifies that waking the boot CPU mid `Active`-to-`Suspend` signals completion.
    #[test]
    fn wake_during_boot_cpu_active_to_suspend_signals_completion() {
        // Covers the `wake_boot_cpu` half of the fix for https://fxbug.dev/591094062.
        //
        // Verifies that a wake event that arrives after `transition_from_to` has requested the
        // boot CPU's `Active`-to-`Suspend` transition, but before the boot CPU's idle/power thread
        // has observed the request, causes the idle/power thread to signal completion.
        //
        // `wake_boot_cpu` used to move the boot CPU directly from `(Active, Suspend)` to the
        // stable `(Wakeup, Wakeup)` state. The idle/power thread then saw no transition to
        // complete, so it never signaled `complete`, and `suspend_all_active` blocked in
        // `transition_from_to` until its 1 minute suspend timeout expired. `wake_boot_cpu` now
        // redirects the transition to `(Active, Wakeup)`, which the idle/power thread completes and
        // signals.
        //
        // The race is reproduced deterministically on the boot CPU: with interrupts and preemption
        // disabled, the test performs the first half of `transition_from_to` (clearing `complete`
        // and requesting the `Active`-to-`Suspend` transition) and then calls `wake_boot_cpu`, so
        // the idle/power thread cannot run until after the wake event.
        //
        // TODO(https://fxbug.dev/591094062): Cover the other half of the fix: the branch in `run`
        // that completes `(Active, Wakeup)` when the idle/power thread's compare-exchange from
        // `(Active, Suspend)` loses to a wake event. Because interrupts and preemption are disabled
        // on the boot CPU here, the idle/power thread only ever observes `(Active, Wakeup)` and
        // takes the direct path. That branch is only reachable from a wake event on a non-boot CPU
        // racing the idle/power thread's load and compare-exchange.

        // How long to wait for the idle/power thread to complete the redirected transition. Well
        // below the 1 minute suspend timeout, but long enough to tolerate slow emulators.
        const COMPLETION_TIMEOUT: DurationMono = DurationMono(zx_sec(10));

        // Hold `TransitionLock` so that no suspend operation runs concurrently. This guarantees
        // that nothing else transitions the boot CPU, and that `SYSTEM_SUSPEND_STATE_SUSPENDED_BIT`
        // is clear, so no wake event can claim it and call `wake_boot_cpu` concurrently with the
        // call below.
        ksync::lock!(let _guard = TransitionLock::get().lock_lock());

        // Run on the boot CPU, so that disabling interrupts and preemption below keeps the boot
        // CPU's idle/power thread from observing the requested transition before the wake event.
        // SAFETY: Called from normal thread context with no spinlocks held.
        let previous_affinity =
            unsafe { ThreadPtr::current().set_cpu_affinity(cpu_num_to_mask(BOOT_CPU_ID)) };
        let _restore_affinity = zr::defer(move || {
            // SAFETY: Runs when `_restore_affinity` is dropped, in normal thread context with no
            // spinlocks held (`TransitionLock` is a mutex).
            let _ = unsafe { ThreadPtr::current().set_cpu_affinity(previous_affinity) };
        });
        assert_eq!(BOOT_CPU_ID, curr_cpu_num());

        // SAFETY: `BOOT_CPU_ID` is `0`, and `PerCpu::processor_count()` is initialized to a
        // non-zero count during early boot before kernel unit tests run.
        let boot_idle_power_thread = &unsafe { PerCpu::get(BOOT_CPU_ID) }.idle_power_thread;

        let print_state = |label: &str, state: StateMachine| {
            kprintln!(
                "{:s}: current={:s} target={:s}",
                label,
                state.current.as_str(),
                state.target.as_str()
            );
        };

        // `Acquire` synchronizes with state updates on the boot CPU.
        let initial_state = boot_idle_power_thread.state.load(Ordering::Acquire);
        if initial_state != StateMachine::ACTIVE {
            print_state("Unexpected initial boot CPU state", initial_state);
        }
        assert_true!(initial_state == StateMachine::ACTIVE);

        let (wake_result, state_after_wake) = {
            let _preempt_disabled = AutoPreemptDisabler::new();
            let _interrupt_disable = InterruptDisableGuard::new();

            // `wake_boot_cpu` requires blocking to be disallowed, like the wake event trigger path
            // (see `WakeEvent::trigger_locked`).
            let was_blocking_disallowed = blocking_disallowed();
            set_blocking_disallowed(true);
            let _restore_blocking_disallowed =
                zr::defer(move || set_blocking_disallowed(was_blocking_disallowed));

            // Perform the first half of `transition_from_to(State::Active, State::Suspend, ..)`:
            // clear any stale completion signal and request the transition.
            let _ = boot_idle_power_thread.complete.unsignal();
            let mut expected = StateMachine::ACTIVE;
            if boot_idle_power_thread
                .compare_exchange_state(&mut expected, StateMachine::ACTIVE_TO_SUSPEND)
            {
                // SAFETY: The current `Thread` is initialized, and interrupts, preemption, and
                // blocking are disabled on the calling CPU. The test does not claim
                // `SYSTEM_SUSPEND_STATE_SUSPENDED_BIT`, but holding `TransitionLock` keeps the bit
                // clear, so no wake event can claim it and call `wake_boot_cpu` concurrently or
                // later, which is the guarantee the claim provides.
                let wake_result = unsafe { IdlePowerThread::wake_boot_cpu() };

                // `Acquire` synchronizes with state updates on the boot CPU.
                let state_after_wake = boot_idle_power_thread.state.load(Ordering::Acquire);
                if state_after_wake == StateMachine::ACTIVE_TO_SUSPEND {
                    // Withdraw the request so that a regression fails the test instead of
                    // suspending the boot CPU with no resume timer or wake event set up once
                    // preemption is re-enabled. The check of `state_after_wake` below still
                    // reports the failure.
                    let mut expected = StateMachine::ACTIVE_TO_SUSPEND;
                    let _ = boot_idle_power_thread
                        .compare_exchange_state(&mut expected, StateMachine::ACTIVE);
                }
                (Some(wake_result), state_after_wake)
            } else {
                (None, expected)
            }
            // Blocking is allowed again and interrupts and preemption are re-enabled here, letting
            // the boot CPU's idle/power thread run (`wake_boot_cpu` pended a preemption on the
            // boot CPU).
        };

        // Return the boot CPU to `Active` however the test exits, as `suspend_all_active` does
        // after a canceled suspend, so that a failure does not break later suspend tests. If the
        // idle/power thread has not completed the redirected transition yet (e.g. the wait below
        // timed out), give it a chance to do so first.
        let _restore_boot_cpu_state = zr::defer(move || {
            let restore_deadline = Deadline::after_mono(COMPLETION_TIMEOUT, TimerSlack::none());
            loop {
                let mut expected = StateMachine::WAKEUP;
                if boot_idle_power_thread
                    .compare_exchange_state(&mut expected, StateMachine::ACTIVE)
                    || expected == StateMachine::ACTIVE
                {
                    break;
                }
                if expected != StateMachine::ACTIVE_TO_WAKEUP
                    || current_mono_time().0 >= restore_deadline.when().0
                {
                    print_state("Failed to restore boot CPU to Active", expected);
                    break;
                }
                let _ = sleep_relative(DurationMono(zx_msec(1)));
            }
        });

        if wake_result.is_none() {
            print_state("Failed to request Active-to-Suspend", state_after_wake);
        }
        let wake_result = unwrap_some!(wake_result);

        // The wake event aborted the boot CPU's suspend, and the transition was redirected to
        // `Wakeup` rather than completed by `wake_boot_cpu` itself.
        expect_eq!(WakeResult::SuspendAborted, wake_result);
        if state_after_wake != StateMachine::ACTIVE_TO_WAKEUP {
            print_state("Unexpected boot CPU state after wake", state_after_wake);
        }
        expect_true!(state_after_wake == StateMachine::ACTIVE_TO_WAKEUP);

        // Wait for the idle/power thread to complete the redirected transition and signal
        // completion, as `transition_from_to` does.
        let deadline = Deadline::after_mono(COMPLETION_TIMEOUT, TimerSlack::none());
        let wait_status = boot_idle_power_thread
            .complete
            .wait_deadline(InstantMono(deadline.when().0), Interruptible::No);
        expect_ok!(wait_status, "idle/power thread did not signal completion");

        // After completion is signaled, `transition_from_to` observes `target != Suspend` and
        // returns `Status::CANCELED` with `starting_state` set to the current state, which
        // `suspend_all_active` asserts is `State::Wakeup`.
        // `Acquire` synchronizes with the idle/power thread's state update before signaling.
        let completed_state = boot_idle_power_thread.state.load(Ordering::Acquire);
        if completed_state != StateMachine::WAKEUP {
            print_state("Unexpected boot CPU state after completion", completed_state);
        }
        expect_true!(completed_state == StateMachine::WAKEUP);
    }

    /// Verifies that a transition that could not start counts only a settled target as reached.
    #[test]
    fn result_without_transition_needs_settled_target() {
        let result = |current, target, target_state| {
            IdlePowerThread::result_without_transition(
                StateMachine { current, target },
                target_state,
            )
        };
        let bad_state =
            |starting_state| TransitionResult { status: Err(Status::BAD_STATE), starting_state };
        let reached = |starting_state| TransitionResult { status: Ok(()), starting_state };

        // A CPU that is coming online is not offline yet, so `transition_active_to_offline` fails.
        expect_true!(
            result(State::Offline, State::Active, State::Offline) == bad_state(State::Offline),
            "Offline-to-Active counted as Offline"
        );
        // A CPU that is going offline is not active anymore, so `transition_offline_to_active`
        // fails.
        expect_true!(
            result(State::Active, State::Offline, State::Active) == bad_state(State::Active),
            "Active-to-Offline counted as Active"
        );
        // A CPU that has settled in the target state is already there.
        expect_true!(
            result(State::Offline, State::Offline, State::Offline) == reached(State::Offline),
            "settled Offline not counted as Offline"
        );
        expect_true!(
            result(State::Active, State::Active, State::Active) == reached(State::Active),
            "settled Active not counted as Active"
        );
    }
}
