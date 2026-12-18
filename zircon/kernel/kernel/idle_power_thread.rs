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
use core::sync::atomic::{AtomicBool, AtomicI64, AtomicU16, AtomicU64, Ordering};

use boot_options::BootOptions;
use debug::{dprintf, kernel_oops};
use kprint::kprintln;
use ksync::LockToken;
use lazy_init::{AtomicCheck, LazyInit, NoCheck};
use pin_init::{PinInit, pin_data, pin_init};
use zr::static_assert;
use zx_status::Status;
use zx_types::{
    ZX_KOID_KERNEL, ZX_TIME_INFINITE, ZX_TIME_INFINITE_PAST, zx_duration_mono_t, zx_instant_boot_t,
    zx_instant_mono_t,
};
#[cfg(console_enabled)]
use zx_types::{ZX_OK, zx_duration_boot_t};

use crate::arch_rs::{
    InterruptDisableGuard, blocking_disallowed, curr_cpu_num, enter_idle_state,
    flush_state_and_halt, ints_disabled,
};
use crate::counters::define_kcounter;
use crate::kernel::align::CpuAligned;
use crate::kernel::deadline::{Deadline, TimerSlack};
use crate::kernel::mp::{
    self, AutounsignalMpUnplugEvent, MpIpiTarget, SMP_MAX_CPUS, platform_mp_cpu_hotplug,
};
use crate::kernel::percpu::PerCpu;
use crate::kernel::scheduler::{
    DownHoldPreemptTimerAction, SchedDuration, Scheduler, ScopedCpuIdleState, peek_active_mask,
};
use crate::kernel::thread::{
    AutoPreemptDisabler, Thread, ThreadPtr, current_preemption_state, preempt_is_enabled,
    preempts_pending, reschedule, sleep,
};
use crate::kernel::timer::NextTimerDeadline;
use crate::kernel::types::{
    BOOT_CPU_ID, INVALID_CPU, cpu_mask_t, cpu_num_t, cpu_num_to_mask, highest_cpu_set,
    is_valid_cpu_num,
};
use crate::kernel::wait_queue::Interruptible;
use crate::ksync_kernel::{KSpinlock, NoIrqSavePolicy, TrackedSpinlock};
use crate::pdev_power::PowerCpuState;
use crate::platform_rs::power::{
    CpuIdleError, CpuIdleOutcome, PlatformAllowDomainPowerDown, PreparedCpuIdle,
    platform_arm_idle_wakeup_timer, platform_disarm_idle_wakeup_timer, platform_enter_cpu_idle,
    platform_get_cpu_state, platform_init_idle_wakeup_timer, platform_is_idle_state_supported,
    platform_prepare_cpu_idle, platform_supports_cpu_idle, platform_supports_suspend_cpu,
    platform_supports_suspend_system, platform_suspend_cpu, platform_suspend_system,
};
#[cfg(console_enabled)]
use crate::platform_rs::timer::zx_nsec;
use crate::platform_rs::timer::{
    DurationMono, InstantBoot, InstantMono, current_boot_time, current_mono_time,
    timer_get_mono_ticks_offset, timer_is_monotonic_paused, timer_pause_monotonic,
    timer_unpause_monotonic, zx_min, zx_msec, zx_sec, zx_usec,
};
use crate::power_management::{
    ControlInterface, IdleAttemptOutcome, IdlePowerState, IdleWakeupPredictor, TimerStopSupport,
    resolve_idle_wakeup,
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
crate::ktrace::declare_interned_string!(CPU_IDLE_OUTCOME_ENTERED, "entered");
crate::ktrace::declare_interned_string!(CPU_IDLE_OUTCOME_FALLBACK, "fallback");
crate::ktrace::declare_interned_string!(CPU_IDLE_OUTCOME_ABORTED, "aborted");

#[inline]
fn emit_cpu_idle_ktrace(
    primary_state_index: u8,
    entered_state_index: Option<u8>,
    outcome: &'static crate::ktrace::InternedString,
    denied: bool,
) {
    crate::ktrace::cpu_instant!(
        "kernel:power",
        "cpu_idle",
        "primary" => u32::from(primary_state_index),
        "entered" => u32::from(entered_state_index.unwrap_or(0)),
        "outcome" => outcome,
        "denied" => denied,
    );
}

// Number of runtime idle periods that entered a per-CPU deep idle state (e.g. C2).
define_kcounter!(COUNTER_CPU_IDLE_CPU_ENTRIES, "power.cpu_idle.cpu_entries", Sum);
// Number of runtime idle periods that entered a coordinated multi-CPU domain idle state (e.g.
// cluster C3).
define_kcounter!(COUNTER_CPU_IDLE_DOMAIN_ENTRIES, "power.cpu_idle.domain_entries", Sum);
// Number of runtime deep idle attempts in which the platform or firmware rejected at least one
// requested state, whether the CPU then entered a shallower candidate (domain or per-CPU) or fell
// back to baseline architectural idle.
define_kcounter!(COUNTER_CPU_IDLE_DENIED_FALLBACKS, "power.cpu_idle.denied_fallbacks", Sum);
// Number of times a CPU registered a deadline with the always-on wakeup broadcast before entering
// a `LOCAL_TIMER_STOPS` idle state.
define_kcounter!(
    COUNTER_WAKEUP_BROADCAST_REGISTRATIONS,
    "power.cpu_idle.wakeup_broadcast_registrations",
    Sum
);
// Number of times the always-on hardware wakeup timer was reprogrammed (from earlier-deadline
// registration or IRQ re-arm).
define_kcounter!(
    COUNTER_WAKEUP_BROADCAST_HW_REARMS,
    "power.cpu_idle.wakeup_broadcast_hw_rearms",
    Sum
);
// Number of secondary CPUs sent a broadcast wakeup IPI (on deadline expiry or re-arm failure).
define_kcounter!(
    COUNTER_WAKEUP_BROADCAST_WOKEN_CPUS,
    "power.cpu_idle.wakeup_broadcast_woken_cpus",
    Sum
);

/// Hardware backend for an always-on oneshot wakeup timer used by [`IdleWakeupBroadcast`].
trait HardwareWakeupTimer {
    /// Programs hardware to fire at `deadline` relative to `now` (`ZX_CLOCK_BOOT`), replacing any
    /// previously armed comparator deadline and clearing any latched interrupt state before
    /// enabling the new deadline. Returns the effective armed boot instant (`<= deadline`, clamped
    /// to hardware range) or `None` if no wakeup timer hardware is available.
    fn arm_deadline(
        &self,
        now: zx_instant_boot_t,
        deadline: zx_instant_boot_t,
    ) -> Option<zx_instant_boot_t>;

    /// Disarms hardware and clears any latched comparator interrupt state.
    fn disarm(&self);
}

struct PlatformWakeupTimer;

impl HardwareWakeupTimer for PlatformWakeupTimer {
    #[inline]
    fn arm_deadline(
        &self,
        now: zx_instant_boot_t,
        deadline: zx_instant_boot_t,
    ) -> Option<zx_instant_boot_t> {
        platform_arm_idle_wakeup_timer(InstantBoot(now), InstantBoot(deadline)).map(|armed| armed.0)
    }

    #[inline]
    fn disarm(&self) {
        platform_disarm_idle_wakeup_timer();
    }
}

/// Outcome of [`IdleWakeupBroadcast::register_deadline_with_now`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum WakeupRegistration {
    /// Hardware wakeup timer covers `deadline` (via an already-armed earlier deadline or after
    /// reprogramming hardware directly).
    Armed,
    /// `deadline <= now`; caller should abort entering a `LOCAL_TIMER_STOPS` idle state.
    AlreadyDue,
    /// No hardware wakeup timer was available when arming was required.
    Unavailable,
}

struct BroadcastState<const N: usize, H> {
    deadlines: [zx_instant_boot_t; N],
    active_mask: cpu_mask_t,
    armed_deadline: zx_instant_boot_t,
    hw: H,
}

impl<const N: usize, H: HardwareWakeupTimer> BroadcastState<N, H> {
    /// Clears `idx`'s slot and `bit` in `active_mask`, disarming hardware and resetting `hint`
    /// immediately when no active sleepers remain.
    ///
    /// Intentionally lazy while other sleepers remain (`active_mask != 0`): avoiding an MMIO
    /// reprogram (and any re-arm-failure IPI path) on the waking CPU's critical dispatch path
    /// keeps wakeup latency low and `clear_deadline` infallible, at the cost of leaving hardware
    /// and `armed_deadline_hint` at a departed earliest sleeper's deadline until it fires once
    /// spuriously on `BOOT_CPU_ID` to advance to the remaining sleeper.
    // TODO(https://fxbug.dev/594475776): Revisit forward re-arming on earliest-sleeper early exits
    // once idle lockup heartbeats are suppressed if hardware traces show frequent spurious
    // broadcast IRQs or conservative `BOOT_CPU_ID` horizon clamping.
    #[inline]
    fn clear_slot_and_disarm_if_empty(&mut self, idx: usize, bit: cpu_mask_t, hint: &AtomicI64) {
        self.deadlines[idx] = ZX_TIME_INFINITE;
        self.active_mask &= !bit;
        if self.active_mask == 0 && self.armed_deadline < ZX_TIME_INFINITE {
            self.hw.disarm();
            self.armed_deadline = ZX_TIME_INFINITE;
            hint.store(ZX_TIME_INFINITE, Ordering::Relaxed);
        }
    }
}

/// Timer broadcast multiplexer backed by a single always-on hardware oneshot wakeup timer.
///
/// Every CPU (including `BOOT_CPU_ID`) registers its armed local timer comparator deadline
/// converted to `ZX_CLOCK_BOOT` before entering a `LOCAL_TIMER_STOPS` deep idle state under a
/// dedicated spinlock (`hw_lock`, lock ordering: `hw_lock` -> hardware driver `irq_lock`; never
/// acquires `TimerLock`, `QueueLock`, or sends IPIs while held):
///
/// - Registration: records the CPU's deadline and `active_mask` bit; reprograms hardware directly
///   only when `deadline < armed_deadline`, updating the lock-free `Relaxed` `armed_deadline_hint`
///   used as a heuristic for boot-CPU/domain horizon clamping.
/// - Clearance: on wakeup (or CPU offline), clears the CPU's slot and `active_mask` bit and
///   immediately disarms hardware and resets `armed_deadline_hint` when `active_mask` reaches `0`,
///   avoiding stale-hint clamping on `BOOT_CPU_ID` and spurious wakeups during active work or
///   system suspend.
/// - On wakeup IRQ (pinned to `BOOT_CPU_ID`), `handle_irq_with_now` resets `armed_deadline`,
///   samples `now` under `hw_lock`, scans only `active_mask`, clears expired slots (`<= now`) into
///   `wake_mask`, re-arms hardware directly for the earliest remaining future deadline (or disarms
///   hardware when no future sleeper remains or re-arming fails, fail-safely waking all remaining
///   active CPUs on re-arm failure), updates `armed_deadline_hint` once with the resulting
///   `armed_deadline`, and returns `(wake_mask, rearmed)` for IPI delivery outside `hw_lock`.
///
/// Slots are registered at each CPU's armed local comparator deadline converted to `ZX_CLOCK_BOOT`
/// (not reduced by exit latency, avoiding an early wakeup followed by a second idle cycle; may
/// precede the earliest queued timer when the comparator is stale). Consequently, a secondary CPU
/// waking from a `LOCAL_TIMER_STOPS` state observes up to one boot-CPU idle exit latency, IRQ/IPI
/// delivery, and its own idle exit latency before its local timer runs.
#[ksync::guarded]
struct IdleWakeupBroadcast<const N: usize, H> {
    /// Updated under `hw_lock` and read lock-free (`Relaxed`) as a heuristic for boot-CPU and
    /// multi-CPU domain horizon clamping. Cache-line aligned so lock-free readers do not contend
    /// with `hw_lock` acquisitions on other CPUs.
    armed_deadline_hint: CpuAligned<AtomicI64>,

    #[mutex]
    hw_lock: ksync::KMutex<TrackedSpinlock>,

    #[guarded_by(hw_lock)]
    state: BroadcastState<N, H>,
}

impl<const N: usize, H: HardwareWakeupTimer> IdleWakeupBroadcast<N, H> {
    /// Compile-time mask of valid slot bits (`0..N.min(cpu_mask_t::BITS as usize)`) so
    /// `handle_irq_with_now` iterates only in-bounds `deadlines` indices without a runtime CPU
    /// count load.
    const VALID_MASK: cpu_mask_t = if N == 0 {
        0
    } else if N >= cpu_mask_t::BITS as usize {
        cpu_mask_t::MAX
    } else {
        (1u32 << N) - 1
    };

    fn pin_init(hw: H) -> impl PinInit<Self> {
        pin_init!(Self {
            armed_deadline_hint: CpuAligned::new(AtomicI64::new(ZX_TIME_INFINITE)),
            hw_lock <- KSpinlock::init(),
            state: ksync::KCell::new(BroadcastState {
                deadlines: [ZX_TIME_INFINITE; N],
                active_mask: 0,
                armed_deadline: ZX_TIME_INFINITE,
                hw,
            }),
        })
    }

    /// Registers `deadline` for `cpu_num` (`< N`), returning `(outcome, hw_rearmed)`.
    ///
    /// Uses `now_boot` for the initial due check and invokes `now_fn` only when reprogramming
    /// hardware is needed. Kept out-of-line so spinlock frames do not bloat `IdlePowerThread::run`.
    #[inline(never)]
    fn register_deadline_with_now(
        &self,
        cpu_num: cpu_num_t,
        deadline: zx_instant_boot_t,
        now_boot: zx_instant_boot_t,
        now_fn: impl FnOnce() -> zx_instant_boot_t,
    ) -> (WakeupRegistration, bool) {
        debug_assert!(ints_disabled());
        let idx = cpu_num as usize;
        if idx >= N || idx >= cpu_mask_t::BITS as usize {
            core::hint::cold_path();
            return (WakeupRegistration::Unavailable, false);
        }
        let bit: cpu_mask_t = 1u32 << idx;

        ksync::lock!(let mut guard = self.lock_hw_lock_policy::<NoIrqSavePolicy>());
        'locked: {
            let state = guard.state_mut();
            if deadline == ZX_TIME_INFINITE {
                state.clear_slot_and_disarm_if_empty(idx, bit, self.armed_deadline_hint.get());
                break 'locked (WakeupRegistration::Armed, false);
            }

            if deadline <= now_boot {
                core::hint::cold_path();
                state.clear_slot_and_disarm_if_empty(idx, bit, self.armed_deadline_hint.get());
                break 'locked (WakeupRegistration::AlreadyDue, false);
            }

            if deadline >= state.armed_deadline {
                state.deadlines[idx] = deadline;
                state.active_mask |= bit;
                break 'locked (WakeupRegistration::Armed, false);
            }

            let now = now_fn();
            if deadline <= now {
                core::hint::cold_path();
                state.clear_slot_and_disarm_if_empty(idx, bit, self.armed_deadline_hint.get());
                break 'locked (WakeupRegistration::AlreadyDue, false);
            }

            let Some(armed) = state.hw.arm_deadline(now, deadline) else {
                core::hint::cold_path();
                state.clear_slot_and_disarm_if_empty(idx, bit, self.armed_deadline_hint.get());
                break 'locked (WakeupRegistration::Unavailable, false);
            };

            state.deadlines[idx] = deadline;
            state.active_mask |= bit;
            state.armed_deadline = armed;
            self.armed_deadline_hint.get().store(armed, Ordering::Relaxed);
            (WakeupRegistration::Armed, true)
        }
    }

    /// Lock-free heuristic read of the currently armed hardware wakeup deadline
    /// (`ZX_TIME_INFINITE` if none).
    #[inline]
    fn armed_deadline_hint(&self) -> zx_instant_boot_t {
        self.armed_deadline_hint.get().load(Ordering::Relaxed)
    }

    /// Returns `true` if the broadcast hardware is currently armed while `BOOT_CPU_ID` is the only
    /// online CPU (or `BOOT_CPU_ID` itself still holds an active slot).
    ///
    /// Fast-paths when `armed_deadline_hint == ZX_TIME_INFINITE`; on the cold non-infinite path,
    /// synchronizes under `hw_lock` so a concurrent secondary-CPU hotplug + idle entry (which
    /// `platform_suspend_system()` handles via `Err(Status::BAD_STATE)`) never triggers a spurious
    /// assertion failure.
    #[cfg(debug_assertions)]
    fn is_armed_for_only_boot_cpu(&self, online_mask_fn: impl FnOnce() -> cpu_mask_t) -> bool {
        debug_assert!(ints_disabled());
        if self.armed_deadline_hint() == ZX_TIME_INFINITE {
            return false;
        }
        ksync::lock!(let guard = self.lock_hw_lock_policy::<NoIrqSavePolicy>());
        let state = guard.state();
        if state.armed_deadline == ZX_TIME_INFINITE {
            return false;
        }
        let boot_mask = cpu_num_to_mask(BOOT_CPU_ID);
        (state.active_mask & boot_mask) != 0 || online_mask_fn() == boot_mask
    }

    /// Clears `cpu_num`'s broadcast slot on wakeup or CPU offline, disarming hardware and clearing
    /// `armed_deadline_hint` immediately when no active sleepers remain. Kept out-of-line so
    /// spinlock frames do not bloat `IdlePowerThread::run`.
    #[inline(never)]
    fn clear_deadline(&self, cpu_num: cpu_num_t) {
        debug_assert!(ints_disabled());
        let idx = cpu_num as usize;
        if idx >= N || idx >= cpu_mask_t::BITS as usize {
            return;
        }
        let bit: cpu_mask_t = 1u32 << idx;
        ksync::lock!(let mut guard = self.lock_hw_lock_policy::<NoIrqSavePolicy>());
        guard.state_mut().clear_slot_and_disarm_if_empty(idx, bit, self.armed_deadline_hint.get());
    }

    /// Services a hardware wakeup timer interrupt: resets `armed_deadline`, samples `now_fn`
    /// inside `hw_lock`, clears expired slots (`<= now`) from `active_mask`, re-arms hardware
    /// directly for the earliest remaining future deadline (deferring `hw.disarm()` to the
    /// non-rearmed paths so re-arming IRQs avoid an extra hardware disarm while still canceling
    /// any concurrent arm when no sleeper remains or re-arming fails), updates
    /// `armed_deadline_hint` once with the resulting `armed_deadline`, and returns `(wake_mask,
    /// hw_rearmed)`. If re-arming fails, every remaining registered slot is cleared and added to
    /// `wake_mask` so no CPU stays in a `LOCAL_TIMER_STOPS` state without a wakeup.
    fn handle_irq_with_now(
        &self,
        now_fn: impl FnOnce() -> zx_instant_boot_t,
    ) -> (cpu_mask_t, bool) {
        debug_assert!(ints_disabled());

        ksync::lock!(let mut guard = self.lock_hw_lock_policy::<NoIrqSavePolicy>());
        let state = guard.state_mut();
        state.armed_deadline = ZX_TIME_INFINITE;
        let now = now_fn();

        let mut wake_mask: cpu_mask_t = 0;
        let mut earliest_future = ZX_TIME_INFINITE;
        let mut remaining = state.active_mask & Self::VALID_MASK;
        while remaining != 0 {
            let cpu = remaining.trailing_zeros();
            let bit = 1u32 << cpu;
            remaining &= !bit;
            let deadline = state.deadlines[cpu as usize];
            if deadline <= now {
                state.deadlines[cpu as usize] = ZX_TIME_INFINITE;
                state.active_mask &= !bit;
                wake_mask |= bit;
            } else if deadline < earliest_future {
                earliest_future = deadline;
            }
        }

        let mut rearmed = false;
        if earliest_future < ZX_TIME_INFINITE {
            if let Some(armed) = state.hw.arm_deadline(now, earliest_future) {
                state.armed_deadline = armed;
                rearmed = true;
            } else {
                core::hint::cold_path();
                // Fail-safe against an unavailable wakeup timer backend: disarm hardware (in case
                // a concurrent registration armed it between driver IRQ ack and `hw_lock`) and
                // wake every remaining registered CPU so none remain stranded in a
                // `LOCAL_TIMER_STOPS` idle state.
                state.hw.disarm();
                let mut stranded = state.active_mask & Self::VALID_MASK;
                while stranded != 0 {
                    let cpu = stranded.trailing_zeros();
                    let bit = 1u32 << cpu;
                    stranded &= !bit;
                    state.deadlines[cpu as usize] = ZX_TIME_INFINITE;
                    state.active_mask &= !bit;
                    wake_mask |= bit;
                }
            }
        } else {
            // Defer hardware disarm to the non-rearmed path: re-arming calls above replace the
            // comparator directly, while disarming here cancels any concurrent arm that raced
            // between driver IRQ ack and acquiring `hw_lock`.
            state.hw.disarm();
        }
        self.armed_deadline_hint.get().store(state.armed_deadline, Ordering::Relaxed);
        (wake_mask, rearmed)
    }

    #[cfg(ktest)]
    fn slot_deadline_for_test(&self, cpu_num: cpu_num_t) -> zx_instant_boot_t {
        debug_assert!(ints_disabled());
        ksync::lock!(let guard = self.lock_hw_lock_policy::<NoIrqSavePolicy>());
        guard.state().deadlines[cpu_num as usize]
    }

    #[cfg(ktest)]
    fn active_mask_for_test(&self) -> cpu_mask_t {
        debug_assert!(ints_disabled());
        ksync::lock!(let guard = self.lock_hw_lock_policy::<NoIrqSavePolicy>());
        guard.state().active_mask
    }
}

type PlatformIdleWakeupBroadcast = IdleWakeupBroadcast<SMP_MAX_CPUS, PlatformWakeupTimer>;

crate::kernel::align::cpu_align_exclusive! {
    /// Initialized once at `LK_INIT_LEVEL_PLATFORM` strictly before registering
    /// [`idle_wakeup_timer_irq_handler`] and storing `HAS_IDLE_WAKEUP_TIMER = true` (`Release`).
    /// Every reader accesses it via [`idle_wakeup_broadcast`] (`Acquire`) or inside the registered
    /// IRQ handler. Isolated in `.data.cpu_align_exclusive` so hot `hw_lock` acquisitions do not
    /// false-share with read-mostly boot statics (`HAS_IDLE_WAKEUP_TIMER` and
    /// `GOVERNED_IDLE_ENABLED`).
    static IDLE_WAKEUP_BROADCAST: LazyInit<PlatformIdleWakeupBroadcast, NoCheck> =
        LazyInit::uninit();
}

/// Published `Release` in `init_hook` at `LK_INIT_LEVEL_PLATFORM` once `IDLE_WAKEUP_BROADCAST`
/// and the platform's always-on idle wakeup timer IRQ handler are active.
static HAS_IDLE_WAKEUP_TIMER: AtomicBool = AtomicBool::new(false);

/// Returns a safe reference to the initialized [`IDLE_WAKEUP_BROADCAST`] if an always-on idle
/// wakeup timer was enabled at boot, or `None` otherwise.
#[inline]
fn idle_wakeup_broadcast() -> Option<&'static PlatformIdleWakeupBroadcast> {
    if HAS_IDLE_WAKEUP_TIMER.load(Ordering::Acquire) {
        // SAFETY: `HAS_IDLE_WAKEUP_TIMER` `Acquire` synchronizes with `init_hook`'s `Release`
        // store after initializing `IDLE_WAKEUP_BROADCAST`.
        Some(unsafe { IDLE_WAKEUP_BROADCAST.get().get_unchecked() })
    } else {
        None
    }
}

/// Returns the online secondary-CPU IPI target mask for an expired broadcast wakeup mask,
/// excluding `BOOT_CPU_ID` (which already services the wakeup timer IRQ) and any CPU that raced
/// offline after `hw_lock` was released.
#[inline]
const fn broadcast_ipi_mask(expired_mask: cpu_mask_t, online_mask: cpu_mask_t) -> cpu_mask_t {
    expired_mask & online_mask & !cpu_num_to_mask(BOOT_CPU_ID)
}

/// Control-flow decision after registering a CPU's deadline with [`IdleWakeupBroadcast`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BroadcastEntryAction {
    EnterDeepIdle,
    ShallowIdle,
    ReturnEarly { clear_deadline: bool },
}

/// Maps a wakeup broadcast registration outcome and pending preemption check to the next action in
/// [`IdlePowerThread::enter_governed_idle`].
#[inline]
const fn broadcast_entry_action(
    registration: WakeupRegistration,
    preempts_pending: bool,
) -> BroadcastEntryAction {
    match registration {
        WakeupRegistration::Armed if preempts_pending => {
            BroadcastEntryAction::ReturnEarly { clear_deadline: true }
        }
        WakeupRegistration::Armed => BroadcastEntryAction::EnterDeepIdle,
        WakeupRegistration::AlreadyDue => {
            BroadcastEntryAction::ReturnEarly { clear_deadline: false }
        }
        WakeupRegistration::Unavailable => BroadcastEntryAction::ShallowIdle,
    }
}

/// Clamps `BOOT_CPU_ID`'s local timer horizon by the broadcast's already-armed hardware deadline
/// so `BOOT_CPU_ID` neither enters a deeper state than an upcoming peer wakeup allows nor
/// misclassifies a peer's broadcast IRQ as an early non-timer wakeup.
#[inline]
fn clamp_horizon_with_broadcast_hint(
    local_remaining_ns: zx_duration_mono_t,
    now_boot: zx_instant_boot_t,
    armed_deadline_hint: zx_instant_boot_t,
) -> zx_duration_mono_t {
    if armed_deadline_hint == ZX_TIME_INFINITE {
        return local_remaining_ns;
    }
    let hint_remaining_ns = armed_deadline_hint.saturating_sub(now_boot).max(0);
    local_remaining_ns.min(hint_remaining_ns)
}

/// Computes `(selection_horizon_ns, planned_wakeup_boot)` for `cpu_num`, clamping `BOOT_CPU_ID`'s
/// local timer horizon and published planned wakeup deadline by any already-armed broadcast
/// deadline (loaded lazily so secondary CPUs and non-broadcast configurations avoid extra atomic
/// loads).
#[inline]
fn idle_horizon_and_planned_wakeup<H>(
    cpu_num: cpu_num_t,
    timer_stop_support: TimerStopSupport,
    local_remaining_ns: zx_duration_mono_t,
    local_boot_deadline: zx_instant_boot_t,
    now_boot: zx_instant_boot_t,
    load_armed_hint: H,
) -> (zx_duration_mono_t, zx_instant_boot_t)
where
    H: FnOnce() -> zx_instant_boot_t,
{
    if cpu_num == BOOT_CPU_ID && timer_stop_support == TimerStopSupport::AlwaysOnWakeupTimer {
        let armed_hint = load_armed_hint();
        if armed_hint < ZX_TIME_INFINITE {
            return (
                clamp_horizon_with_broadcast_hint(local_remaining_ns, now_boot, armed_hint),
                local_boot_deadline.min(armed_hint),
            );
        }
    }
    (local_remaining_ns, local_boot_deadline)
}

fn idle_wakeup_timer_irq_handler() {
    debug_assert!(ints_disabled());
    debug_assert_eq!(curr_cpu_num(), BOOT_CPU_ID);
    // SAFETY: `IDLE_WAKEUP_BROADCAST` is initialized in `init_hook` before registering this IRQ
    // handler with `platform_init_idle_wakeup_timer`.
    let broadcast = unsafe { IDLE_WAKEUP_BROADCAST.get().get_unchecked() };
    let (expired_mask, rearmed) = broadcast.handle_irq_with_now(|| current_boot_time().0);
    if rearmed {
        COUNTER_WAKEUP_BROADCAST_HW_REARMS.add(1);
    }
    // The wakeup timer IRQ is pinned to `BOOT_CPU_ID`, so `BOOT_CPU_ID` is already awake running
    // this IRQ handler; send cross-CPU wake IPIs only to online secondary CPUs outside `hw_lock`.
    let ipi_mask = broadcast_ipi_mask(expired_mask, mp::get_online_mask());
    if ipi_mask != 0 {
        COUNTER_WAKEUP_BROADCAST_WOKEN_CPUS.add(i64::from(ipi_mask.count_ones()));
        mp::interrupt(MpIpiTarget::Mask, ipi_mask);
    }
}

/// Maps a [`platform_enter_cpu_idle`] result to the idle governor's [`IdleAttemptOutcome`].
#[inline]
const fn attempt_outcome_from_cpu_idle_result(
    result: &Result<CpuIdleOutcome, CpuIdleError>,
) -> IdleAttemptOutcome {
    match *result {
        Ok(CpuIdleOutcome { candidate_pos, domain_last_cpu, denied_by_platform }) => {
            IdleAttemptOutcome::Entered { candidate_pos, domain_last_cpu, denied_by_platform }
        }
        Err(err) => IdleAttemptOutcome::ShallowFallback { denied_by_platform: err.is_denied() },
    }
}

struct IdlePredictorTable([CpuAligned<UnsafeCell<IdleWakeupPredictor>>; SMP_MAX_CPUS]);

// SAFETY: Slot `i` is mutated exclusively on CPU `i` with interrupts disabled, preventing
// concurrent cross-CPU or interrupt-handler access.
unsafe impl Sync for IdlePredictorTable {}

impl IdlePredictorTable {
    const fn new() -> Self {
        Self([const { CpuAligned::new(UnsafeCell::new(IdleWakeupPredictor::new())) }; SMP_MAX_CPUS])
    }

    /// Invokes `f` with a shared reference to `cpu_num`'s [`IdleWakeupPredictor`].
    ///
    /// # Safety
    ///
    /// Must be called on `cpu_num` (`curr_cpu_num() == cpu_num`) with interrupts disabled,
    /// `(cpu_num as usize) < SMP_MAX_CPUS`, and no mutable reference to slot `cpu_num` live.
    #[inline]
    unsafe fn with_current_cpu<R>(
        &self,
        cpu_num: cpu_num_t,
        f: impl FnOnce(&IdleWakeupPredictor) -> R,
    ) -> R {
        debug_assert!(ints_disabled());
        debug_assert_eq!(curr_cpu_num(), cpu_num);
        // SAFETY: Guaranteed by caller contract above; reference does not escape `f`.
        f(unsafe { &*self.0[cpu_num as usize].get().get() })
    }

    /// Invokes `f` with an exclusive reference to `cpu_num`'s [`IdleWakeupPredictor`].
    ///
    /// # Safety
    ///
    /// Must be called on `cpu_num` (`curr_cpu_num() == cpu_num`) with interrupts disabled,
    /// `(cpu_num as usize) < SMP_MAX_CPUS`, and no aliasing reference to slot `cpu_num` live.
    #[inline]
    unsafe fn with_current_cpu_mut<R>(
        &self,
        cpu_num: cpu_num_t,
        f: impl FnOnce(&mut IdleWakeupPredictor) -> R,
    ) -> R {
        debug_assert!(ints_disabled());
        debug_assert_eq!(curr_cpu_num(), cpu_num);
        // SAFETY: Guaranteed by caller contract above; exclusive reference does not escape `f`.
        f(unsafe { &mut *self.0[cpu_num as usize].get().get() })
    }
}

static IDLE_PREDICTORS: IdlePredictorTable = IdlePredictorTable::new();

/// Whether governed runtime CPU idle is enabled for idle threads. Set once on the boot CPU at
/// `LK_INIT_LEVEL_SMP_READY` (after `LK_INIT_LEVEL_SMP_WAIT` / `mp_all_cpu_startup_sync` has
/// completed) when `kernel.power.cpu-idle` is enabled and [`platform_supports_cpu_idle`] is true,
/// preserving `mp.rs`'s invariant that no CPU enters deep idle or suspend before all CPUs check in.
static GOVERNED_IDLE_ENABLED: AtomicBool = AtomicBool::new(false);

/// Sentinel stored in [`IDLE_NEXT_WAKEUP_BOOT_NS`] when a CPU is active (not inside a deep CPU
/// idle attempt). Clamps to `0` remaining sleep so a peer that wakes between platform coordination
/// sampling and peer-deadline lookup looks busy rather than unconstrained, reserving
/// `ZX_TIME_INFINITE` strictly for "idle, no timer pending".
const IDLE_WAKEUP_ACTIVE_SENTINEL: zx_instant_boot_t = ZX_TIME_INFINITE_PAST;

/// Per-CPU planned boot-clock wakeup deadline while residing in a governed deep CPU idle state
/// (`IDLE_WAKEUP_ACTIVE_SENTINEL` when active, `ZX_TIME_INFINITE` when idle with no timer
/// pending).
///
/// Published (`Release`) immediately before [`platform_enter_cpu_idle`] (which synchronizes
/// per-CPU idle visibility with its platform coordination state before querying peer deadlines)
/// and restored to [`IDLE_WAKEUP_ACTIVE_SENTINEL`] (`Release`) on return via
/// [`ScopedIdleWakeupDeadline`]. Because [`platform_enter_cpu_idle`] queries peer deadlines only
/// after synchronizing peer idle visibility, the last core entering a multi-CPU domain observes
/// every online idle peer's published deadline without touching peer timer state.
static IDLE_NEXT_WAKEUP_BOOT_NS: [CpuAligned<AtomicI64>; SMP_MAX_CPUS] =
    [const { CpuAligned::new(AtomicI64::new(IDLE_WAKEUP_ACTIVE_SENTINEL)) }; SMP_MAX_CPUS];

/// RAII guard publishing a CPU's planned boot-clock wakeup deadline across a deep CPU idle attempt.
struct ScopedIdleWakeupDeadline {
    cpu_idx: usize,
}

impl ScopedIdleWakeupDeadline {
    #[inline]
    fn enter(cpu_num: cpu_num_t, deadline_boot: zx_instant_boot_t) -> Self {
        let cpu_idx = cpu_num as usize;
        if cpu_idx < SMP_MAX_CPUS {
            IDLE_NEXT_WAKEUP_BOOT_NS[cpu_idx].get().store(deadline_boot, Ordering::Release);
        }
        Self { cpu_idx }
    }
}

impl Drop for ScopedIdleWakeupDeadline {
    #[inline]
    fn drop(&mut self) {
        if self.cpu_idx < SMP_MAX_CPUS {
            IDLE_NEXT_WAKEUP_BOOT_NS[self.cpu_idx]
                .get()
                .store(IDLE_WAKEUP_ACTIVE_SENTINEL, Ordering::Release);
        }
    }
}

#[inline]
fn load_idle_wakeup_deadline_boot(cpu_idx: usize) -> zx_instant_boot_t {
    if cpu_idx < SMP_MAX_CPUS {
        IDLE_NEXT_WAKEUP_BOOT_NS[cpu_idx].get().load(Ordering::Acquire)
    } else {
        ZX_TIME_INFINITE
    }
}

/// Computes the earliest remaining sleep duration (in nanoseconds) until the next planned wakeup
/// among online peer CPUs in `scope_mask & online_mask` (excluding `cpu_num`), returning
/// `ZX_TIME_INFINITE` when every online peer in `scope_mask` is idle with no pending timer.
///
/// Offline CPUs are excluded via `online_mask` so their [`IDLE_WAKEUP_ACTIVE_SENTINEL`] slots do
/// not block domain entry, while an online peer that wakes and drops [`ScopedIdleWakeupDeadline`]
/// concurrently clamps to `0` remaining rather than looking unconstrained.
fn earliest_domain_peer_remaining_ns<F>(
    scope_mask: u64,
    online_mask: u64,
    cpu_num: cpu_num_t,
    now_boot: zx_instant_boot_t,
    mut load_peer_deadline_boot: F,
) -> zx_duration_mono_t
where
    F: FnMut(usize) -> zx_instant_boot_t,
{
    let cpu_bit = if cpu_num < u64::BITS { 1u64 << cpu_num } else { 0 };
    let mut peers = scope_mask & online_mask & !cpu_bit;
    let mut earliest = ZX_TIME_INFINITE;
    while peers != 0 {
        let peer_idx = peers.trailing_zeros() as usize;
        peers &= peers - 1;
        if peer_idx >= SMP_MAX_CPUS {
            break;
        }
        let deadline = load_peer_deadline_boot(peer_idx);
        if deadline < ZX_TIME_INFINITE {
            let remaining = deadline.saturating_sub(now_boot).max(0);
            earliest = earliest.min(remaining);
        }
    }
    earliest
}

/// Safe handle to an active always-on wakeup broadcast timer, exposed by value as
/// `Option<Self::Broadcast>` by [`CpuIdleBackend::wakeup_broadcast`] so availability is encoded in
/// the type system while allowing [`CpuIdleBackend`] methods to take `&mut self`.
trait WakeupBroadcast {
    /// Returns the currently armed broadcast wakeup timer deadline hint (`ZX_CLOCK_BOOT`, or
    /// `ZX_TIME_INFINITE` if disarmed).
    fn armed_deadline_hint(&self) -> zx_instant_boot_t;

    /// Registers `cpu_num`'s `LOCAL_TIMER_STOPS` wakeup `deadline` (`ZX_CLOCK_BOOT`) relative to
    /// `now_boot` (with interrupts disabled), returning `(registration, rearmed_hw)`.
    fn register_deadline(
        &self,
        cpu_num: cpu_num_t,
        deadline: zx_instant_boot_t,
        now_boot: zx_instant_boot_t,
    ) -> (WakeupRegistration, bool);

    /// Clears `cpu_num`'s broadcast wakeup slot after exiting (or aborting) a `LOCAL_TIMER_STOPS`
    /// idle entry (with interrupts disabled), disarming hardware if no active sleepers remain.
    fn clear_deadline(&self, cpu_num: cpu_num_t);
}

impl<T: WakeupBroadcast + ?Sized> WakeupBroadcast for &T {
    #[inline(always)]
    fn armed_deadline_hint(&self) -> zx_instant_boot_t {
        (**self).armed_deadline_hint()
    }

    #[inline(always)]
    fn register_deadline(
        &self,
        cpu_num: cpu_num_t,
        deadline: zx_instant_boot_t,
        now_boot: zx_instant_boot_t,
    ) -> (WakeupRegistration, bool) {
        (**self).register_deadline(cpu_num, deadline, now_boot)
    }

    #[inline(always)]
    fn clear_deadline(&self, cpu_num: cpu_num_t) {
        (**self).clear_deadline(cpu_num);
    }
}

impl WakeupBroadcast for PlatformIdleWakeupBroadcast {
    #[inline(always)]
    fn armed_deadline_hint(&self) -> zx_instant_boot_t {
        IdleWakeupBroadcast::armed_deadline_hint(self)
    }

    #[inline(always)]
    fn register_deadline(
        &self,
        cpu_num: cpu_num_t,
        deadline: zx_instant_boot_t,
        now_boot: zx_instant_boot_t,
    ) -> (WakeupRegistration, bool) {
        self.register_deadline_with_now(cpu_num, deadline, now_boot, || current_boot_time().0)
    }

    #[inline(always)]
    fn clear_deadline(&self, cpu_num: cpu_num_t) {
        IdleWakeupBroadcast::clear_deadline(self, cpu_num);
    }
}

/// Platform entry seam for [`IdlePowerThread::enter_governed_idle_with`], monomorphized to
/// [`PlatformCpuIdleBackend`] in production and injectable in kernel unit tests without invoking
/// platform idle hooks or blocking in architectural idle.
trait CpuIdleBackend {
    type Prepared;
    type Broadcast: WakeupBroadcast + Copy;

    /// Returns whether `(interface, control_argument)` is supported by this backend; for
    /// [`PlatformCpuIdleBackend`], matches [`platform_is_idle_state_supported`].
    fn is_state_supported(&self, interface: ControlInterface, control_argument: u64) -> bool;

    /// Returns a safe handle to this backend's always-on wakeup broadcast timer when
    /// `LOCAL_TIMER_STOPS` states are supported, or `None` otherwise; for
    /// [`PlatformCpuIdleBackend`], matches [`idle_wakeup_broadcast`].
    fn wakeup_broadcast(&self) -> Option<Self::Broadcast>;

    /// Returns this CPU's next timer deadline without taking `TimerLock`; for
    /// [`PlatformCpuIdleBackend`], matches [`crate::kernel::timer::TimerQueue::peek_next_deadline`].
    ///
    /// # Safety
    ///
    /// Must be called on the owning CPU with interrupts disabled.
    unsafe fn peek_next_deadline(&self) -> NextTimerDeadline;

    /// Returns whether any prepared candidate state stops the local architectural timer.
    fn prepared_local_timer_stops(prepared: &Self::Prepared) -> bool;

    /// # Safety
    ///
    /// Must be called after `LK_INIT_LEVEL_THREADING` on the owning CPU with interrupts and
    /// preemption disabled; for [`PlatformCpuIdleBackend`], matches [`platform_prepare_cpu_idle`].
    unsafe fn prepare(
        &mut self,
        candidates: &[IdlePowerState],
    ) -> Result<Option<Self::Prepared>, Status>;

    /// # Safety
    ///
    /// Must be called on the same CPU that created `prepared` with interrupts and preemption
    /// disabled, `idle_state` entered for that CPU, and, when
    /// [`Self::prepared_local_timer_stops`] is `true`, the calling CPU's armed local comparator
    /// deadline (if finite) registered with the always-on wakeup broadcast timer for the entire
    /// call; for [`PlatformCpuIdleBackend`], matches [`platform_enter_cpu_idle`].
    unsafe fn enter(
        &mut self,
        prepared: Self::Prepared,
        idle_state: &ScopedCpuIdleState,
        domain_peer_remaining: impl FnMut(u64) -> DurationMono,
    ) -> Result<CpuIdleOutcome, CpuIdleError>;

    /// # Safety
    ///
    /// Must be called on the owning CPU with interrupts and preemption disabled; for
    /// [`PlatformCpuIdleBackend`], matches [`enter_idle_state`] (must run on the CPU's
    /// kernel-only idle/power thread).
    unsafe fn enter_shallow_idle(&mut self);
}

struct PlatformCpuIdleBackend;

impl CpuIdleBackend for PlatformCpuIdleBackend {
    type Prepared = PreparedCpuIdle;
    type Broadcast = &'static PlatformIdleWakeupBroadcast;

    #[inline(always)]
    fn is_state_supported(&self, interface: ControlInterface, control_argument: u64) -> bool {
        platform_is_idle_state_supported(interface, control_argument)
    }

    #[inline(always)]
    fn wakeup_broadcast(&self) -> Option<Self::Broadcast> {
        idle_wakeup_broadcast()
    }

    #[inline(always)]
    unsafe fn peek_next_deadline(&self) -> NextTimerDeadline {
        // SAFETY: Forwarded from caller (running on owning CPU with interrupts disabled).
        unsafe { PerCpu::get_current().timer_queue.peek_next_deadline() }
    }

    #[inline(always)]
    fn prepared_local_timer_stops(prepared: &Self::Prepared) -> bool {
        prepared.local_timer_stops()
    }

    #[inline(always)]
    unsafe fn prepare(
        &mut self,
        candidates: &[IdlePowerState],
    ) -> Result<Option<Self::Prepared>, Status> {
        // SAFETY: Forwarded from caller.
        unsafe { platform_prepare_cpu_idle(candidates) }
    }

    #[inline(always)]
    unsafe fn enter(
        &mut self,
        prepared: Self::Prepared,
        idle_state: &ScopedCpuIdleState,
        domain_peer_remaining: impl FnMut(u64) -> DurationMono,
    ) -> Result<CpuIdleOutcome, CpuIdleError> {
        // SAFETY: Forwarded from caller (including always-on wakeup broadcast registration when
        // `prepared.local_timer_stops()` is `true`).
        unsafe { platform_enter_cpu_idle(prepared, idle_state, domain_peer_remaining) }
    }

    #[inline(always)]
    unsafe fn enter_shallow_idle(&mut self) {
        // SAFETY: Forwarded from caller.
        unsafe { enter_idle_state() };
    }
}

/// Clamps a multi-CPU domain's earliest remaining peer sleep (`peer_ns`) against the always-on
/// wakeup broadcast timer's armed deadline hint when `cpu_num` is a secondary CPU entering a
/// domain containing `BOOT_CPU_ID` under [`TimerStopSupport::AlwaysOnWakeupTimer`].
///
/// Because the always-on wakeup timer IRQ is pinned to `BOOT_CPU_ID`, any domain containing
/// `BOOT_CPU_ID` will wake when the armed broadcast timer fires even if another cluster armed it
/// after `BOOT_CPU_ID` entered idle.
#[inline]
fn clamp_domain_peer_ns_with_broadcast<F>(
    peer_ns: zx_duration_mono_t,
    scope_mask: u64,
    cpu_num: cpu_num_t,
    now_boot: zx_instant_boot_t,
    timer_stop_support: TimerStopSupport,
    load_armed_hint: F,
) -> zx_duration_mono_t
where
    F: FnOnce() -> zx_instant_boot_t,
{
    if cpu_num != BOOT_CPU_ID
        && timer_stop_support == TimerStopSupport::AlwaysOnWakeupTimer
        && (scope_mask & (1u64 << BOOT_CPU_ID)) != 0
    {
        clamp_horizon_with_broadcast_hint(peer_ns, now_boot, load_armed_hint())
    } else {
        peer_ns
    }
}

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
                        debug_assert!(is_valid_cpu_num(cpu_num));
                        // SAFETY: Interrupts are disabled on `cpu_num` (`< SMP_MAX_CPUS`).
                        unsafe {
                            IDLE_PREDICTORS
                                .with_current_cpu_mut(cpu_num, |predictor| predictor.reset());
                        }
                        if let Some(broadcast) = idle_wakeup_broadcast() {
                            broadcast.clear_deadline(cpu_num);
                        }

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

                    // Start `RESUME_TIMER` if set. `IdleWakeupBroadcast::clear_deadline` eagerly
                    // disarms hardware as soon as the last active sleeper exits idle or goes
                    // offline, so no stale comparator remains armed entering whole-system suspend.
                    if cpu_num == BOOT_CPU_ID {
                        #[cfg(debug_assertions)]
                        if SYSTEM_SUSPEND_REQUESTED.load(Ordering::Relaxed)
                            && let Some(broadcast) = idle_wakeup_broadcast()
                        {
                            debug_assert!(
                                !broadcast.is_armed_for_only_boot_cpu(mp::get_online_mask)
                            );
                        }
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

                    if GOVERNED_IDLE_ENABLED.load(Ordering::Acquire) && !Self::system_suspended() {
                        // SAFETY: Called on `cpu_num`'s kernel-only idle/power thread with
                        // interrupts and preemption disabled and zero pending preemptions.
                        unsafe { Self::enter_governed_idle(cpu_num, this_scheduler) };
                    } else {
                        // SAFETY: Called on `cpu_num`'s kernel-only idle/power thread with
                        // interrupts and preemption disabled.
                        let _ = unsafe { Self::enter_baseline_idle(cpu_num, this_scheduler) };
                    }
                }

                // END WARNING: Pending preemptions is safe again.
            }
        }
    }

    /// Enters baseline architectural idle (state `0`) via `enter_idle`, accounts the elapsed
    /// duration to `this_scheduler`, and returns the slept duration in nanoseconds.
    #[inline(always)]
    fn enter_baseline_idle_with(
        cpu_num: cpu_num_t,
        this_scheduler: &Scheduler,
        enter_idle: impl FnOnce(),
    ) -> zx_duration_mono_t {
        let idle_start_time = current_mono_time();
        {
            let _idle_state = ScopedCpuIdleState::enter(cpu_num, 0);
            enter_idle();
        }
        let actual_sleep_ns = (current_mono_time() - idle_start_time).0;
        this_scheduler.add_processor_idle_time(SchedDuration::from_raw(actual_sleep_ns));
        actual_sleep_ns
    }

    /// Enters baseline architectural idle (state `0`), accounts the elapsed duration to
    /// `this_scheduler`, and returns the slept duration in nanoseconds.
    ///
    /// # Safety
    ///
    /// Must be called on `cpu_num`'s kernel-only idle/power thread (`is_valid_cpu_num(cpu_num)`)
    /// with interrupts and preemption disabled.
    unsafe fn enter_baseline_idle(
        cpu_num: cpu_num_t,
        this_scheduler: &Scheduler,
    ) -> zx_duration_mono_t {
        Self::enter_baseline_idle_with(cpu_num, this_scheduler, || {
            // SAFETY: Preconditions match `enter_idle_state`.
            unsafe { enter_idle_state() };
        })
    }

    /// Executes baseline architectural idle via `backend` and updates `cpu_num`'s early-wakeup
    /// predictor against the next scheduled timer.
    ///
    /// # Safety
    ///
    /// Must be called on `cpu_num` (`is_valid_cpu_num(cpu_num)`) with interrupts and preemption
    /// disabled and no locks held, satisfying `backend.enter_shallow_idle`'s contract (for
    /// [`PlatformCpuIdleBackend`], on `cpu_num`'s kernel-only idle/power thread). Test callers not
    /// running on the idle/power thread must reset `cpu_num`'s idle accounting and predictor
    /// before re-enabling interrupts.
    unsafe fn enter_shallow_idle_with<B: CpuIdleBackend>(
        cpu_num: cpu_num_t,
        this_scheduler: &Scheduler,
        next_timer_ns: zx_duration_mono_t,
        backend: &mut B,
    ) {
        if preempts_pending() != 0 {
            return;
        }
        let actual_sleep_ns = Self::enter_baseline_idle_with(cpu_num, this_scheduler, || {
            // SAFETY: Preconditions match `backend.enter_shallow_idle`.
            unsafe { backend.enter_shallow_idle() };
        });
        // SAFETY: `is_valid_cpu_num(cpu_num)`, running on `cpu_num` with interrupts disabled.
        unsafe {
            IDLE_PREDICTORS.with_current_cpu_mut(cpu_num, |predictor| {
                predictor.record_wakeup(next_timer_ns, actual_sleep_ns, 0);
            });
        }
    }

    /// Selects and enters either baseline architectural idle or a residency-eligible platform deep
    /// idle state from `this_scheduler`'s energy model.
    ///
    /// # Safety
    ///
    /// Must be called after `LK_INIT_LEVEL_THREADING` on `cpu_num`'s kernel-only idle/power
    /// thread (`is_valid_cpu_num(cpu_num)`) with interrupts and preemption disabled and no locks
    /// held.
    unsafe fn enter_governed_idle(cpu_num: cpu_num_t, this_scheduler: &Scheduler) {
        // SAFETY: Preconditions match `enter_governed_idle_with`.
        unsafe {
            Self::enter_governed_idle_with(cpu_num, this_scheduler, &mut PlatformCpuIdleBackend);
        }
    }

    /// Implementation of [`Self::enter_governed_idle`] parameterized over `backend`.
    ///
    /// # Safety
    ///
    /// Must be called after `LK_INIT_LEVEL_THREADING` on `cpu_num` (`is_valid_cpu_num(cpu_num)`)
    /// with interrupts and preemption disabled and no locks held; when `backend` is
    /// [`PlatformCpuIdleBackend`], the caller must also be running on `cpu_num`'s kernel-only
    /// idle/power thread. Test callers not running on the idle/power thread must reset `cpu_num`'s
    /// idle accounting and predictor before re-enabling interrupts.
    #[inline(always)]
    unsafe fn enter_governed_idle_with<B: CpuIdleBackend>(
        cpu_num: cpu_num_t,
        this_scheduler: &Scheduler,
        backend: &mut B,
    ) {
        debug_assert!(ints_disabled());
        debug_assert!(!preempt_is_enabled());
        debug_assert!(is_valid_cpu_num(cpu_num));

        let broadcast = backend.wakeup_broadcast();
        let timer_stop_support = if broadcast.is_some() {
            TimerStopSupport::AlwaysOnWakeupTimer
        } else {
            TimerStopSupport::Unsupported
        };
        // Lock-free fast path: skip `queue_lock_` when no domain is registered or no deep idle
        // state is selectable on this CPU under `timer_stop_support`.
        if !this_scheduler.has_selectable_deep_idle_state(timer_stop_support) {
            let _ = Self::enter_baseline_idle_with(cpu_num, this_scheduler, || {
                // SAFETY: Preconditions match `backend.enter_shallow_idle`.
                unsafe { backend.enter_shallow_idle() };
            });
            return;
        }

        // Lock-free read of this CPU's armed hardware timer comparator (`next_timer_deadline`)
        // without taking `TimerLock`. The comparator may be earlier than the earliest queued timer
        // (it is only raised lazily); for `LOCAL_TIMER_STOPS` states this same value is registered
        // with the wakeup broadcast backend, so a stale-early comparator costs a broadcast IPI
        // wakeup.
        // SAFETY: Running on the owning CPU with interrupts disabled.
        let next_deadline = unsafe { backend.peek_next_deadline() };

        // `BOOT_CPU_ID` services the broadcast wakeup timer IRQ for all CPUs; clamp its selection
        // and predictor horizons (and published planned wakeup deadline) by any already-armed
        // broadcast deadline (lock-free `Relaxed` heuristic load) so peer wakeups neither break
        // residency break-even nor pollute `BOOT_CPU_ID`'s predictor.
        let (selection_horizon_ns, planned_wakeup_boot) = idle_horizon_and_planned_wakeup(
            cpu_num,
            timer_stop_support,
            next_deadline.remaining_ns,
            next_deadline.boot_deadline.0,
            next_deadline.now_boot.0,
            || broadcast.map_or(ZX_TIME_INFINITE, |b| b.armed_deadline_hint()),
        );

        // SAFETY: `is_valid_cpu_num(cpu_num)`, running on `cpu_num` with interrupts disabled,
        // `this_scheduler`'s `queue_lock_` not held, and no aliasing predictor reference.
        let selected = unsafe {
            IDLE_PREDICTORS.with_current_cpu(cpu_num, |predictor| {
                this_scheduler.select_idle_power_state(
                    timer_stop_support,
                    selection_horizon_ns,
                    predictor,
                    |interface, control_argument| {
                        backend.is_state_supported(interface, control_argument)
                    },
                )
            })
        };

        let Some(selected) = selected else {
            // SAFETY: Preconditions match `enter_shallow_idle_with`.
            unsafe {
                Self::enter_shallow_idle_with(
                    cpu_num,
                    this_scheduler,
                    selection_horizon_ns,
                    backend,
                );
            }
            return;
        };

        if preempts_pending() != 0 {
            return;
        }

        // SAFETY: Running after `LK_INIT_LEVEL_THREADING` on `cpu_num` with interrupts and
        // preemption disabled.
        let prepared = match unsafe { backend.prepare(selected.states.as_slice()) } {
            Ok(Some(prepared)) => prepared,
            Ok(None) | Err(_) => {
                // SAFETY: Preconditions match `enter_shallow_idle_with`.
                unsafe {
                    Self::enter_shallow_idle_with(
                        cpu_num,
                        this_scheduler,
                        selection_horizon_ns,
                        backend,
                    );
                }
                return;
            }
        };

        let active_broadcast = if B::prepared_local_timer_stops(&prepared) {
            let Some(broadcast) = broadcast else {
                core::hint::cold_path();
                // SAFETY: Preconditions match `enter_shallow_idle_with`.
                unsafe {
                    Self::enter_shallow_idle_with(
                        cpu_num,
                        this_scheduler,
                        selection_horizon_ns,
                        backend,
                    );
                }
                return;
            };
            if next_deadline.boot_deadline.0 == ZX_TIME_INFINITE {
                // No local timer is armed on this CPU, so stopping the local timer cannot miss a
                // wakeup; skip broadcast registration and clearance to avoid two `hw_lock`
                // acquisitions on timerless deep idle.
                None
            } else {
                let (registration, rearmed) = broadcast.register_deadline(
                    cpu_num,
                    next_deadline.boot_deadline.0,
                    next_deadline.now_boot.0,
                );
                if registration == WakeupRegistration::Armed {
                    COUNTER_WAKEUP_BROADCAST_REGISTRATIONS.add(1);
                }
                if rearmed {
                    COUNTER_WAKEUP_BROADCAST_HW_REARMS.add(1);
                }
                let has_pending_preempt =
                    registration == WakeupRegistration::Armed && preempts_pending() != 0;
                match broadcast_entry_action(registration, has_pending_preempt) {
                    BroadcastEntryAction::EnterDeepIdle => Some(broadcast),
                    BroadcastEntryAction::ReturnEarly { clear_deadline } => {
                        core::hint::cold_path();
                        if clear_deadline {
                            broadcast.clear_deadline(cpu_num);
                        }
                        return;
                    }
                    BroadcastEntryAction::ShallowIdle => {
                        core::hint::cold_path();
                        // SAFETY: Preconditions match `enter_shallow_idle_with`.
                        unsafe {
                            Self::enter_shallow_idle_with(
                                cpu_num,
                                this_scheduler,
                                selection_horizon_ns,
                                backend,
                            );
                        }
                        return;
                    }
                }
            }
        } else {
            None
        };

        let idle_start_time = current_mono_time();
        let idle_result = {
            let _wakeup_deadline = ScopedIdleWakeupDeadline::enter(cpu_num, planned_wakeup_boot);
            let idle_state = ScopedCpuIdleState::enter(cpu_num, 0);
            let peer_remaining = move |scope_mask| {
                let now = current_boot_time().0;
                let peer_ns = earliest_domain_peer_remaining_ns(
                    scope_mask,
                    u64::from(mp::get_online_mask()),
                    cpu_num,
                    now,
                    load_idle_wakeup_deadline_boot,
                );
                DurationMono::from_nanos(clamp_domain_peer_ns_with_broadcast(
                    peer_ns,
                    scope_mask,
                    cpu_num,
                    now,
                    timer_stop_support,
                    || broadcast.map_or(ZX_TIME_INFINITE, |b| b.armed_deadline_hint()),
                ))
            };
            // SAFETY: Running after `LK_INIT_LEVEL_THREADING` on `cpu_num` with interrupts and
            // preemption disabled, no locks held (`TimerLock`, `DLog`/`DputcSpinLock`, or
            // scheduler/`WaitQueue` chain locks), and `idle_state` entered for `cpu_num` (and on
            // `cpu_num`'s kernel-only idle/power thread when `backend` is
            // `PlatformCpuIdleBackend`). Provided the registered platform energy model flags every
            // timer-stopping state with `IdleStateFlags::LOCAL_TIMER_STOPS`, either the local
            // architectural timer remains active, no local timer is armed, or the wakeup broadcast
            // backend was armed above (and `platform_prepare_psci_idle` promotes
            // `StateType`-compatible OSI candidates under an active wakeup timer).
            unsafe { backend.enter(prepared, &idle_state, peer_remaining) }
        };
        if let Some(broadcast) = active_broadcast {
            broadcast.clear_deadline(cpu_num);
        }

        if idle_result.is_err() {
            if preempts_pending() != 0 {
                // Intentionally skip idle-time accounting and predictor updates here: platform
                // idle entry returned an error without entering idle, and preemption is already
                // pending so we return directly to the runnable thread without biasing the
                // predictor.
                let denied = idle_result.is_err_and(CpuIdleError::is_denied);
                if denied {
                    COUNTER_CPU_IDLE_DENIED_FALLBACKS.add(1);
                }
                emit_cpu_idle_ktrace(
                    selected.states.primary().state_index(),
                    None,
                    CPU_IDLE_OUTCOME_ABORTED,
                    denied,
                );
                return;
            }
            let _idle_state = ScopedCpuIdleState::enter(cpu_num, 0);
            // SAFETY: Running on `cpu_num` with interrupts and preemption disabled; fall back to
            // baseline architectural idle so rejected deep idle entries never busy-spin.
            unsafe { backend.enter_shallow_idle() };
        }
        let actual_sleep_ns = (current_mono_time() - idle_start_time).0;
        let attempt_outcome = attempt_outcome_from_cpu_idle_result(&idle_result);

        // Lockup heartbeat timers stay armed across runtime deep idle (see
        // https://fxbug.dev/594475776), so the deep-idle and all-timers horizons are identical.
        let resolution = resolve_idle_wakeup(
            attempt_outcome,
            &selected.states,
            selection_horizon_ns,
            selection_horizon_ns,
        );
        if resolution.count_cpu_entry {
            COUNTER_CPU_IDLE_CPU_ENTRIES.add(1);
        }
        if resolution.count_domain_entry {
            COUNTER_CPU_IDLE_DOMAIN_ENTRIES.add(1);
        }
        if resolution.count_denied_fallback {
            COUNTER_CPU_IDLE_DENIED_FALLBACKS.add(1);
        }
        let outcome = if resolution.entered_state_index.is_some() {
            CPU_IDLE_OUTCOME_ENTERED
        } else {
            CPU_IDLE_OUTCOME_FALLBACK
        };
        emit_cpu_idle_ktrace(
            selected.states.primary().state_index(),
            resolution.entered_state_index,
            outcome,
            resolution.count_denied_fallback,
        );

        let entered_power_nw = resolution
            .entered_state_index
            .and_then(|state_index| selected.power_nw_for_state(state_index));
        this_scheduler
            .complete_deep_idle(entered_power_nw, SchedDuration::from_raw(actual_sleep_ns));
        // SAFETY: `is_valid_cpu_num(cpu_num)`, running on `cpu_num` with interrupts disabled.
        unsafe {
            IDLE_PREDICTORS.with_current_cpu_mut(cpu_num, |predictor| {
                predictor.record_wakeup(
                    resolution.planned_timer_ns,
                    actual_sleep_ns,
                    resolution.exit_latency_ns,
                );
            });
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

/// Initializes the global resume timer wake event at `LK_INIT_LEVEL_EARLIEST`, the
/// `SuspendWakeupTimer` instance and idle wakeup broadcast timer at `LK_INIT_LEVEL_PLATFORM`, and
/// governed CPU idle enablement at `LK_INIT_LEVEL_SMP_READY`.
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
        if BootOptions::get().power_cpu_idle && platform_supports_cpu_idle() {
            // Initialize the idle wakeup broadcast multiplexer after `platform_driver_handoff_late`
            // (e.g. `sst_timer_init`) has completed, BEFORE unmasking the wakeup timer IRQ.
            // SAFETY: Called once at `LK_INIT_LEVEL_PLATFORM` before any caller can observe
            // `HAS_IDLE_WAKEUP_TIMER == true`.
            let Ok(()) = unsafe {
                Pin::static_ref(IDLE_WAKEUP_BROADCAST.get())
                    .init_pin(IdleWakeupBroadcast::pin_init(PlatformWakeupTimer))
            };
            match platform_init_idle_wakeup_timer(idle_wakeup_timer_irq_handler) {
                Ok(()) => {
                    HAS_IDLE_WAKEUP_TIMER.store(true, Ordering::Release);
                    dprintf!(INFO, "IdlePowerThread: always-on idle wakeup timer enabled\n");
                }
                Err(Status::NOT_SUPPORTED) => {}
                Err(err) => {
                    dprintf!(
                        CRITICAL,
                        "IdlePowerThread: failed to initialize idle wakeup timer: {}\n",
                        err.into_raw()
                    );
                }
            }
        }
    } else if level == init::LK_INIT_LEVEL_SMP_READY {
        // Defer governed CPU idle until after `LK_INIT_LEVEL_SMP_WAIT`
        // (`mp_all_cpu_startup_sync`), preserving `mp.rs`'s invariant that no CPU enters deep idle
        // or suspend before all CPUs have checked in.
        if BootOptions::get().power_cpu_idle && platform_supports_cpu_idle() {
            GOVERNED_IDLE_ENABLED.store(true, Ordering::Release);
        }
    }
}

init::lk_init_hook!(idle_power_thread_earliest, init_hook, init::LK_INIT_LEVEL_EARLIEST);
init::lk_init_hook!(idle_power_thread_platform, init_hook, init::LK_INIT_LEVEL_PLATFORM);
init::lk_init_hook!(idle_power_thread_smp_ready, init_hook, init::LK_INIT_LEVEL_SMP_READY);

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
    use crate::power_management::{
        ActivePowerLevelConfig, EnergyModel, IdlePowerModel, IdlePowerStateConfig, IdleStateFlags,
        MAX_IDLE_SELECTION_CANDIDATES, PowerDomain, PowerDomainConfig, PowerDomainSet,
    };
    use core::ffi::CStr;
    use core::sync::atomic::AtomicU32;
    use phys_handoff::Handoff;
    use pin_init::stack_pin_init;
    use stdbind::Optional;
    #[cfg(target_arch = "aarch64")]
    use unittest::expect_ne;
    use unittest::{
        assert_eq, assert_true, expect_eq, expect_false, expect_ge, expect_le, expect_ok,
        expect_true, unwrap_ok, unwrap_some,
    };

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

    /// Verifies `attempt_outcome_from_cpu_idle_result` maps denials and soft aborts.
    #[test]
    fn cpu_idle_result_maps_to_idle_attempt_outcome() {
        let cases: [(&str, Result<CpuIdleOutcome, CpuIdleError>, IdleAttemptOutcome); 7] = [
            (
                "primary non-last CPU",
                Ok(CpuIdleOutcome {
                    candidate_pos: 0,
                    domain_last_cpu: false,
                    denied_by_platform: false,
                }),
                IdleAttemptOutcome::Entered {
                    candidate_pos: 0,
                    domain_last_cpu: false,
                    denied_by_platform: false,
                },
            ),
            (
                "primary domain last CPU",
                Ok(CpuIdleOutcome {
                    candidate_pos: 0,
                    domain_last_cpu: true,
                    denied_by_platform: false,
                }),
                IdleAttemptOutcome::Entered {
                    candidate_pos: 0,
                    domain_last_cpu: true,
                    denied_by_platform: false,
                },
            ),
            (
                "precheck cascade to intermediate domain",
                Ok(CpuIdleOutcome {
                    candidate_pos: 1,
                    domain_last_cpu: true,
                    denied_by_platform: false,
                }),
                IdleAttemptOutcome::Entered {
                    candidate_pos: 1,
                    domain_last_cpu: true,
                    denied_by_platform: false,
                },
            ),
            (
                "platform-denied cascade to per-CPU fallback",
                Ok(CpuIdleOutcome {
                    candidate_pos: 2,
                    domain_last_cpu: false,
                    denied_by_platform: true,
                }),
                IdleAttemptOutcome::Entered {
                    candidate_pos: 2,
                    domain_last_cpu: false,
                    denied_by_platform: true,
                },
            ),
            (
                "Denied shallow fallback",
                Err(CpuIdleError::Denied),
                IdleAttemptOutcome::ShallowFallback { denied_by_platform: true },
            ),
            (
                "Canceled soft abort",
                Err(CpuIdleError::Canceled),
                IdleAttemptOutcome::ShallowFallback { denied_by_platform: false },
            ),
            (
                "Platform NOT_SUPPORTED soft abort",
                Err(CpuIdleError::Platform(Status::NOT_SUPPORTED)),
                IdleAttemptOutcome::ShallowFallback { denied_by_platform: false },
            ),
        ];

        for (name, input, expected) in cases {
            expect_true!(attempt_outcome_from_cpu_idle_result(&input) == expected, name);
        }
    }

    /// Verifies `earliest_domain_peer_remaining_ns` and `ScopedIdleWakeupDeadline` lifecycle.
    #[test]
    fn earliest_domain_peer_remaining_ns_and_guard() {
        let now_boot: zx_instant_boot_t = 100_000_000;
        let mut deadlines = [ZX_TIME_INFINITE; SMP_MAX_CPUS];

        // All online peers idle with no pending timer (`ZX_TIME_INFINITE`) yields
        // `ZX_TIME_INFINITE`.
        expect_eq!(
            earliest_domain_peer_remaining_ns(0xff, 0xff, 1, now_boot, |i| deadlines[i]),
            ZX_TIME_INFINITE
        );

        // Calling CPU's own active/finite deadline is ignored; only online peer CPUs in
        // `scope_mask` apply.
        deadlines[1] = IDLE_WAKEUP_ACTIVE_SENTINEL;
        expect_eq!(
            earliest_domain_peer_remaining_ns(0x03, 0x03, 1, now_boot, |i| deadlines[i]),
            ZX_TIME_INFINITE
        );

        // An online peer whose slot holds `IDLE_WAKEUP_ACTIVE_SENTINEL` (e.g. just woke and
        // dropped its guard between platform coordination sampling and deadline lookup) clamps to
        // `0` remaining rather than looking unconstrained; an offline peer with the sentinel is
        // skipped via `online_mask`.
        deadlines[0] = IDLE_WAKEUP_ACTIVE_SENTINEL;
        expect_eq!(earliest_domain_peer_remaining_ns(0x03, 0x03, 1, now_boot, |i| deadlines[i]), 0);
        expect_eq!(
            earliest_domain_peer_remaining_ns(0x03, 0x02, 1, now_boot, |i| deadlines[i]),
            ZX_TIME_INFINITE
        );

        // Cluster `0x03` peer (CPU 0) wakes in 20 ms while outer-cluster peer (CPU 2) wakes in
        // 1 ms: cluster scope sees 20 ms, wider scope sees 1 ms.
        deadlines[0] = now_boot + 20_000_000;
        if SMP_MAX_CPUS > 2 {
            deadlines[2] = now_boot + 1_000_000;
            expect_eq!(
                earliest_domain_peer_remaining_ns(0x03, 0x07, 1, now_boot, |i| deadlines[i]),
                20_000_000
            );
            expect_eq!(
                earliest_domain_peer_remaining_ns(0x07, 0x07, 1, now_boot, |i| deadlines[i]),
                1_000_000
            );
        }

        // Overdue peer deadline (`<= now_boot`) clamps to `0`, and bits `>= SMP_MAX_CPUS` are
        // ignored safely.
        deadlines[0] = now_boot - 1_000;
        expect_eq!(
            earliest_domain_peer_remaining_ns(u64::MAX, u64::MAX, 1, now_boot, |i| deadlines[i]),
            0
        );

        // Out-of-range CPU indices return `ZX_TIME_INFINITE` and guard enter/drop is a no-op.
        expect_eq!(load_idle_wakeup_deadline_boot(SMP_MAX_CPUS), ZX_TIME_INFINITE);
        drop(ScopedIdleWakeupDeadline::enter(SMP_MAX_CPUS as cpu_num_t, now_boot + 12_000_000));

        // Verify `ScopedIdleWakeupDeadline` publishes on enter and restores
        // `IDLE_WAKEUP_ACTIVE_SENTINEL` on drop using the current CPU's slot with interrupts
        // disabled (this CPU is not idle, so peers never observe it in deep idle coordination
        // meanwhile).
        let _irqd = InterruptDisableGuard::new();
        let cpu = curr_cpu_num();
        expect_eq!(load_idle_wakeup_deadline_boot(cpu as usize), IDLE_WAKEUP_ACTIVE_SENTINEL);
        {
            let _guard = ScopedIdleWakeupDeadline::enter(cpu, now_boot + 12_000_000);
            expect_eq!(load_idle_wakeup_deadline_boot(cpu as usize), now_boot + 12_000_000);
        }
        expect_eq!(load_idle_wakeup_deadline_boot(cpu as usize), IDLE_WAKEUP_ACTIVE_SENTINEL);
    }

    const TEST_ACTIVE_LEVELS: [ActivePowerLevelConfig<'static>; 1] = [ActivePowerLevelConfig {
        options: 0,
        control_interface: ControlInterface::CpuDriver,
        control_argument: 0,
        processing_rate: 1_000,
        frequency_khz: 0,
        active_power_nw: 1_000_000,
        static_power_nw: 100_000,
        diagnostic_name: "p0",
    }];

    fn make_test_domain_set(
        cpu: cpu_num_t,
        idle_states: &[IdlePowerStateConfig<'_>],
    ) -> Result<PowerDomainSet, Status> {
        let cpu_mask = u64::from(cpu_num_to_mask(cpu));
        let cfg = PowerDomainConfig {
            domain_id: 0,
            cpu_mask,
            active_levels: &TEST_ACTIVE_LEVELS,
            idle_states,
            active_transitions: &[],
        };
        let model = EnergyModel::create_from_config(&cfg, 1_000)?;
        let domain = PowerDomain::create_for_test(0, cpu_mask, model)?;
        Ok(PowerDomainSet::create_for_test(Some(&domain)))
    }

    struct FakeBroadcast<'b, 'h> {
        cpu: cpu_num_t,
        broadcast: &'b IdleWakeupBroadcast<8, &'h FakeHardwareWakeupTimer>,
        register_now_advance_ns: core::cell::Cell<zx_duration_mono_t>,
        pend_preempt_on_register: core::cell::Cell<bool>,
        clear_wakeup_calls: core::cell::Cell<usize>,
    }

    impl<'b, 'h> FakeBroadcast<'b, 'h> {
        #[inline(never)]
        fn new(
            cpu: cpu_num_t,
            broadcast: &'b IdleWakeupBroadcast<8, &'h FakeHardwareWakeupTimer>,
        ) -> Self {
            Self {
                cpu,
                broadcast,
                register_now_advance_ns: core::cell::Cell::new(0),
                pend_preempt_on_register: core::cell::Cell::new(false),
                clear_wakeup_calls: core::cell::Cell::new(0),
            }
        }
    }

    impl WakeupBroadcast for FakeBroadcast<'_, '_> {
        fn armed_deadline_hint(&self) -> zx_instant_boot_t {
            self.broadcast.armed_deadline_hint()
        }

        fn register_deadline(
            &self,
            cpu_num: cpu_num_t,
            deadline: zx_instant_boot_t,
            now_boot: zx_instant_boot_t,
        ) -> (WakeupRegistration, bool) {
            let slow_now = now_boot.saturating_add(self.register_now_advance_ns.get());
            let res =
                self.broadcast.register_deadline_with_now(cpu_num, deadline, now_boot, || slow_now);
            if self.pend_preempt_on_register.get() {
                // SAFETY: Running on `self.cpu` with interrupts and preemption disabled;
                // `current_preemption_state()` points to the current thread's live
                // `PreemptionState`.
                unsafe {
                    (*current_preemption_state()).preempts_pending_add(cpu_num_to_mask(self.cpu));
                }
            }
            res
        }

        fn clear_deadline(&self, cpu_num: cpu_num_t) {
            self.clear_wakeup_calls.set(self.clear_wakeup_calls.get() + 1);
            self.broadcast.clear_deadline(cpu_num);
        }
    }

    struct FakePrepared {
        primary_scope_mask: u64,
        local_timer_stops: bool,
    }

    struct FakeBackend<'f, 'b, 'h> {
        cpu: cpu_num_t,
        broadcast_enabled: bool,
        fake_broadcast: &'f FakeBroadcast<'b, 'h>,
        fixed_now_boot: Option<zx_instant_boot_t>,
        next_timer_remaining_ns: zx_duration_mono_t,
        force_prepared_local_timer_stops: Option<bool>,
        prepare_returns_none: bool,
        prepare_error: Option<Status>,
        pend_preempt_on_enter: bool,
        next_result: Result<CpuIdleOutcome, CpuIdleError>,
        prepare_calls: usize,
        enter_calls: usize,
        shallow_idle_calls: usize,
        seen_candidates: [IdlePowerState; MAX_IDLE_SELECTION_CANDIDATES],
        seen_len: usize,
        last_peeked_boot_deadline: core::cell::Cell<zx_instant_boot_t>,
        observed_wakeup_deadline: zx_instant_boot_t,
        observed_peer_remaining: zx_duration_mono_t,
        observed_broadcast_slot: zx_instant_boot_t,
        observed_active_mask_on_shallow: cpu_mask_t,
        observed_armed_hint_on_shallow: zx_instant_boot_t,
    }

    impl<'f, 'b, 'h> FakeBackend<'f, 'b, 'h> {
        #[inline(never)]
        fn new(cpu: cpu_num_t, fake_broadcast: &'f FakeBroadcast<'b, 'h>) -> Self {
            Self {
                cpu,
                broadcast_enabled: false,
                fake_broadcast,
                fixed_now_boot: None,
                next_timer_remaining_ns: zx_msec(200),
                force_prepared_local_timer_stops: None,
                prepare_returns_none: false,
                prepare_error: None,
                pend_preempt_on_enter: false,
                next_result: Ok(CpuIdleOutcome {
                    candidate_pos: 0,
                    domain_last_cpu: true,
                    denied_by_platform: false,
                }),
                prepare_calls: 0,
                enter_calls: 0,
                shallow_idle_calls: 0,
                seen_candidates: [IdlePowerState::default(); MAX_IDLE_SELECTION_CANDIDATES],
                seen_len: 0,
                last_peeked_boot_deadline: core::cell::Cell::new(IDLE_WAKEUP_ACTIVE_SENTINEL),
                observed_wakeup_deadline: IDLE_WAKEUP_ACTIVE_SENTINEL,
                observed_peer_remaining: -1,
                observed_broadcast_slot: ZX_TIME_INFINITE,
                observed_active_mask_on_shallow: cpu_mask_t::MAX,
                observed_armed_hint_on_shallow: IDLE_WAKEUP_ACTIVE_SENTINEL,
            }
        }

        fn reset_counts(&mut self) {
            self.fake_broadcast.clear_wakeup_calls.set(0);
            self.prepare_calls = 0;
            self.enter_calls = 0;
            self.shallow_idle_calls = 0;
            self.seen_len = 0;
            self.observed_wakeup_deadline = IDLE_WAKEUP_ACTIVE_SENTINEL;
            self.observed_peer_remaining = -1;
            self.observed_broadcast_slot = ZX_TIME_INFINITE;
            self.observed_active_mask_on_shallow = cpu_mask_t::MAX;
            self.observed_armed_hint_on_shallow = IDLE_WAKEUP_ACTIVE_SENTINEL;
        }
    }

    impl<'f, 'b, 'h> CpuIdleBackend for FakeBackend<'f, 'b, 'h> {
        type Prepared = FakePrepared;
        type Broadcast = &'f FakeBroadcast<'b, 'h>;

        fn is_state_supported(&self, interface: ControlInterface, control_argument: u64) -> bool {
            interface == ControlInterface::ArmPsci && u32::try_from(control_argument).is_ok()
        }

        fn wakeup_broadcast(&self) -> Option<Self::Broadcast> {
            self.broadcast_enabled.then_some(self.fake_broadcast)
        }

        unsafe fn peek_next_deadline(&self) -> NextTimerDeadline {
            let now_boot = self.fixed_now_boot.unwrap_or_else(|| current_boot_time().0);
            let remaining_ns = self.next_timer_remaining_ns;
            let boot_deadline = if remaining_ns == ZX_TIME_INFINITE {
                ZX_TIME_INFINITE
            } else {
                now_boot.saturating_add(remaining_ns)
            };
            self.last_peeked_boot_deadline.set(boot_deadline);
            NextTimerDeadline {
                remaining_ns,
                boot_deadline: InstantBoot(boot_deadline),
                now_boot: InstantBoot(now_boot),
            }
        }

        fn prepared_local_timer_stops(prepared: &Self::Prepared) -> bool {
            prepared.local_timer_stops
        }

        unsafe fn prepare(
            &mut self,
            candidates: &[IdlePowerState],
        ) -> Result<Option<Self::Prepared>, Status> {
            self.prepare_calls += 1;
            let count = candidates.len().min(MAX_IDLE_SELECTION_CANDIDATES);
            self.seen_candidates[..count].copy_from_slice(&candidates[..count]);
            self.seen_len = count;
            if let Some(err) = self.prepare_error {
                return Err(err);
            }
            if self.prepare_returns_none {
                return Ok(None);
            }
            Ok(Some(FakePrepared {
                primary_scope_mask: candidates[0].scope_cpu_mask(),
                local_timer_stops: self
                    .force_prepared_local_timer_stops
                    .unwrap_or_else(|| candidates.iter().any(IdlePowerState::local_timer_stops)),
            }))
        }

        unsafe fn enter(
            &mut self,
            prepared: Self::Prepared,
            _idle_state: &ScopedCpuIdleState,
            mut domain_peer_remaining: impl FnMut(u64) -> DurationMono,
        ) -> Result<CpuIdleOutcome, CpuIdleError> {
            self.enter_calls += 1;
            self.observed_wakeup_deadline = load_idle_wakeup_deadline_boot(self.cpu as usize);
            self.observed_peer_remaining =
                domain_peer_remaining(prepared.primary_scope_mask).into_nanos();
            self.observed_broadcast_slot =
                self.fake_broadcast.broadcast.slot_deadline_for_test(self.cpu);
            if self.pend_preempt_on_enter {
                // SAFETY: Running on `self.cpu` with interrupts and preemption disabled;
                // `current_preemption_state()` points to the current thread's live
                // `PreemptionState`.
                unsafe {
                    (*current_preemption_state()).preempts_pending_add(cpu_num_to_mask(self.cpu));
                }
            }
            self.next_result
        }

        unsafe fn enter_shallow_idle(&mut self) {
            self.shallow_idle_calls += 1;
            self.observed_active_mask_on_shallow =
                self.fake_broadcast.broadcast.active_mask_for_test();
            self.observed_armed_hint_on_shallow =
                self.fake_broadcast.broadcast.armed_deadline_hint();
        }
    }

    #[inline(never)]
    fn pick_governed_idle_test_cpu() -> cpu_num_t {
        let active_mask = peek_active_mask();
        (0..(PerCpu::processor_count().min(8) as cpu_num_t))
            .find(|&cpu| cpu != BOOT_CPU_ID && (active_mask & cpu_num_to_mask(cpu)) != 0)
            .unwrap_or(BOOT_CPU_ID)
    }

    #[inline(never)]
    fn acquire_governed_idle_irq_context(
        target_cpu: cpu_num_t,
    ) -> Option<(AutoPreemptDisabler, InterruptDisableGuard)> {
        for _ in 0..100 {
            let preempt = AutoPreemptDisabler::new();
            let irqd = InterruptDisableGuard::new();
            if curr_cpu_num() == target_cpu && preempts_pending() == 0 {
                return Some((preempt, irqd));
            }
            drop(irqd);
            drop(preempt);
            let _ = sleep_relative(DurationMono(zx_msec(1)));
        }
        None
    }

    #[inline(never)]
    fn make_fast_test_domain_set(local_cpu: cpu_num_t) -> Result<PowerDomainSet, Status> {
        let cpu_bit = u64::from(cpu_num_to_mask(local_cpu));
        let cluster_mask = cpu_bit | (1u64 << ((local_cpu + 1) % u64::BITS));
        // Synthetic `control_argument` values are never issued to firmware.
        let fast_states = [
            IdlePowerStateConfig::ARM_WFI,
            IdlePowerStateConfig {
                power_model: IdlePowerModel::PowerGated { residual_power_nw: 500_000 },
                flags: IdleStateFlags::empty(),
                min_residency_ns: 2_000,
                entry_latency_ns: 100,
                exit_latency_ns: 100,
                scope_cpu_mask: 0,
                control_interface: ControlInterface::ArmPsci,
                control_argument: 0x0000_0001,
                diagnostic_name: "test-c2",
            },
            IdlePowerStateConfig {
                power_model: IdlePowerModel::PowerGated { residual_power_nw: 100_000 },
                flags: IdleStateFlags::empty(),
                min_residency_ns: 10_000,
                entry_latency_ns: 200,
                exit_latency_ns: 200,
                scope_cpu_mask: cluster_mask,
                control_interface: ControlInterface::ArmPsci,
                control_argument: 0x0000_0002,
                diagnostic_name: "test-c3",
            },
        ];
        make_test_domain_set(local_cpu, &fast_states)
    }

    #[inline(never)]
    fn make_long_residency_test_domain_set(local_cpu: cpu_num_t) -> Result<PowerDomainSet, Status> {
        let long_states = [
            IdlePowerStateConfig::ARM_WFI,
            IdlePowerStateConfig {
                power_model: IdlePowerModel::PowerGated { residual_power_nw: 500_000 },
                flags: IdleStateFlags::empty(),
                min_residency_ns: 10_000_000_000,
                entry_latency_ns: 100,
                exit_latency_ns: 100,
                scope_cpu_mask: 0,
                control_interface: ControlInterface::ArmPsci,
                control_argument: 0x0000_0001,
                diagnostic_name: "test-long",
            },
        ];
        make_test_domain_set(local_cpu, &long_states)
    }

    #[inline(never)]
    fn make_timer_stops_test_domain_set(local_cpu: cpu_num_t) -> Result<PowerDomainSet, Status> {
        let timer_stops_states = [
            IdlePowerStateConfig::ARM_WFI,
            IdlePowerStateConfig {
                power_model: IdlePowerModel::PowerGated { residual_power_nw: 50_000 },
                flags: IdleStateFlags::LOCAL_TIMER_STOPS,
                min_residency_ns: 5_000,
                entry_latency_ns: 200,
                exit_latency_ns: 200,
                scope_cpu_mask: 0,
                control_interface: ControlInterface::ArmPsci,
                control_argument: 0x0000_0003,
                diagnostic_name: "test-timer-stops",
            },
        ];
        make_test_domain_set(local_cpu, &timer_stops_states)
    }

    /// Drives `enter_governed_idle_with` end to end for entry, cascade, and fallback outcomes.
    #[test]
    fn enter_governed_idle_with_fake_domain() {
        // Pin to a fixed active CPU `< 8` (matching the local `IdleWakeupBroadcast<8, _>` table,
        // preferring a non-boot CPU when available) so fake domain sets are constructed once
        // outside the IRQ-disabled section.
        // SAFETY: Called from normal thread context with no spinlocks held.
        let previous_affinity = unsafe { ThreadPtr::current().get_cpu_affinity() };
        let _restore_affinity = zr::defer(move || {
            // SAFETY: Restores the original CPU affinity on exit.
            let _ = unsafe { ThreadPtr::current().set_cpu_affinity(previous_affinity) };
        });
        let target_cpu = pick_governed_idle_test_cpu();
        // SAFETY: Pins the test thread to `target_cpu` with no spinlocks held.
        let _ = unsafe { ThreadPtr::current().set_cpu_affinity(cpu_num_to_mask(target_cpu)) };
        let local_cpu = curr_cpu_num();
        assert_eq!(local_cpu, target_cpu);

        let fast_set = unwrap_ok!(make_fast_test_domain_set(local_cpu));
        let fake_hw = FakeHardwareWakeupTimer::new(true, 0);
        stack_pin_init!(let fake_broadcast = IdleWakeupBroadcast::<8, _>::pin_init(&fake_hw));
        let fake_broadcast_handle = FakeBroadcast::new(local_cpu, &fake_broadcast);

        let (_preempt, _irqd) = unwrap_some!(
            acquire_governed_idle_irq_context(local_cpu),
            "failed to acquire IRQ/preempt-disabled context on target CPU with preempts_pending == 0"
        );

        let sched = &PerCpu::get_current().scheduler;
        let orig_active_level = sched.get_active_power_level();
        let orig_domain_set = sched.exchange_power_domain_set(fast_set);
        let mut orig_domain_slot = Some(orig_domain_set);
        let mut retired_end: Option<PowerDomainSet> = None;

        {
            let _restore = zr::defer(|| {
                if let Some(orig) = orig_domain_slot.take() {
                    retired_end = Some(sched.exchange_power_domain_set(orig));
                    if let Some(level) = orig_active_level {
                        let _ = sched.update_active_power_level(level);
                    }
                }
                // SAFETY: Running on `local_cpu` with interrupts disabled.
                unsafe {
                    IDLE_PREDICTORS.with_current_cpu_mut(local_cpu, |predictor| predictor.reset());
                }
                sched.reset_processor_idle_time();
            });

            // SAFETY: Running on `local_cpu` with interrupts disabled.
            unsafe {
                IDLE_PREDICTORS.with_current_cpu_mut(local_cpu, |predictor| predictor.reset());
            }
            sched.reset_processor_idle_time();

            // 1. Governed domain entry: exercises `peek_next_deadline` -> `select_idle_power_state`
            //    -> `prepare` -> `ScopedIdleWakeupDeadline` -> `enter` -> kcounter +
            //    `complete_deep_idle` + predictor update.
            let domain_before = COUNTER_CPU_IDLE_DOMAIN_ENTRIES.value_curr_cpu();
            let mut backend = FakeBackend::new(local_cpu, &fake_broadcast_handle);
            // Populate `SELECTABLE_DEEP_IDLE_FLAGS` using `FakeBackend`'s predicate so this test
            // does not depend on host `platform_supports_cpu_idle()`.
            // SAFETY: Running on `local_cpu` with interrupts disabled and `queue_lock_` not held.
            unsafe {
                sched.refresh_selectable_deep_idle_flags_with(|interface, arg| {
                    backend.is_state_supported(interface, arg)
                });
            }
            // SAFETY: Running on `local_cpu` with interrupts and preemption disabled, no locks
            // held, and using `FakeBackend`.
            unsafe { IdlePowerThread::enter_governed_idle_with(local_cpu, sched, &mut backend) };
            expect_eq!(backend.prepare_calls, 1);
            expect_eq!(backend.enter_calls, 1);
            expect_eq!(backend.shallow_idle_calls, 0);
            expect_eq!(backend.seen_len, 2);
            if let [c3, c2] = &backend.seen_candidates[..backend.seen_len] {
                expect_eq!(c3.state_index(), 2);
                expect_eq!(c3.control_argument(), 0x0000_0002);
                expect_eq!(c2.state_index(), 1);
                expect_eq!(c2.control_argument(), 0x0000_0001);
            }
            expect_eq!(backend.observed_wakeup_deadline, backend.last_peeked_boot_deadline.get());
            expect_ge!(backend.observed_peer_remaining, 0);
            expect_eq!(
                load_idle_wakeup_deadline_boot(local_cpu as usize),
                IDLE_WAKEUP_ACTIVE_SENTINEL
            );
            expect_eq!(COUNTER_CPU_IDLE_DOMAIN_ENTRIES.value_curr_cpu(), domain_before + 1);

            // 2. Denied cascade to per-CPU candidate increments both `cpu_entries` and
            //    `denied_fallbacks` without falling back to shallow idle.
            // SAFETY: Running on `local_cpu` with interrupts disabled.
            unsafe {
                IDLE_PREDICTORS.with_current_cpu_mut(local_cpu, |predictor| predictor.reset());
            }
            let cpu_before = COUNTER_CPU_IDLE_CPU_ENTRIES.value_curr_cpu();
            let denied_before_cascade = COUNTER_CPU_IDLE_DENIED_FALLBACKS.value_curr_cpu();
            backend.reset_counts();
            backend.next_result = Ok(CpuIdleOutcome {
                candidate_pos: 1,
                domain_last_cpu: false,
                denied_by_platform: true,
            });
            // SAFETY: Same as above.
            unsafe { IdlePowerThread::enter_governed_idle_with(local_cpu, sched, &mut backend) };
            expect_eq!(backend.prepare_calls, 1);
            expect_eq!(backend.enter_calls, 1);
            expect_eq!(backend.shallow_idle_calls, 0);
            expect_eq!(COUNTER_CPU_IDLE_CPU_ENTRIES.value_curr_cpu(), cpu_before + 1);
            expect_eq!(
                COUNTER_CPU_IDLE_DENIED_FALLBACKS.value_curr_cpu(),
                denied_before_cascade + 1
            );

            // 3. Platform denial triggers shallow fallback, increments denied counter, and
            //    restores `IDLE_NEXT_WAKEUP_BOOT_NS`.
            // SAFETY: Running on `local_cpu` with interrupts disabled.
            unsafe {
                IDLE_PREDICTORS.with_current_cpu_mut(local_cpu, |predictor| predictor.reset());
            }
            let denied_before = COUNTER_CPU_IDLE_DENIED_FALLBACKS.value_curr_cpu();
            backend.reset_counts();
            backend.next_result = Err(CpuIdleError::Denied);
            // SAFETY: Same as above.
            unsafe { IdlePowerThread::enter_governed_idle_with(local_cpu, sched, &mut backend) };
            expect_eq!(backend.prepare_calls, 1);
            expect_eq!(backend.enter_calls, 1);
            expect_eq!(backend.shallow_idle_calls, 1);
            expect_eq!(
                load_idle_wakeup_deadline_boot(local_cpu as usize),
                IDLE_WAKEUP_ACTIVE_SENTINEL
            );
            expect_eq!(COUNTER_CPU_IDLE_DENIED_FALLBACKS.value_curr_cpu(), denied_before + 1);

            // 4. Non-denied `enter` error (`Canceled`) falls back to shallow idle without
            //    incrementing the denied counter.
            // SAFETY: Running on `local_cpu` with interrupts disabled.
            unsafe {
                IDLE_PREDICTORS.with_current_cpu_mut(local_cpu, |predictor| predictor.reset());
            }
            let denied_before_cancel = COUNTER_CPU_IDLE_DENIED_FALLBACKS.value_curr_cpu();
            backend.reset_counts();
            backend.next_result = Err(CpuIdleError::Canceled);
            // SAFETY: Same as above.
            unsafe { IdlePowerThread::enter_governed_idle_with(local_cpu, sched, &mut backend) };
            expect_eq!(backend.prepare_calls, 1);
            expect_eq!(backend.enter_calls, 1);
            expect_eq!(backend.shallow_idle_calls, 1);
            expect_eq!(COUNTER_CPU_IDLE_DENIED_FALLBACKS.value_curr_cpu(), denied_before_cancel);

            // 5. `prepare` returning `Ok(None)` or `Err(_)` skips `enter` and falls back to
            //    shallow idle without incrementing the denied counter or publishing a deadline.
            for (returns_none, err) in [(true, None), (false, Some(Status::NOT_SUPPORTED))] {
                // SAFETY: Running on `local_cpu` with interrupts disabled.
                unsafe {
                    IDLE_PREDICTORS.with_current_cpu_mut(local_cpu, |predictor| predictor.reset());
                }
                let denied_before_prep = COUNTER_CPU_IDLE_DENIED_FALLBACKS.value_curr_cpu();
                backend.reset_counts();
                backend.prepare_returns_none = returns_none;
                backend.prepare_error = err;
                // SAFETY: Same as above.
                unsafe {
                    IdlePowerThread::enter_governed_idle_with(local_cpu, sched, &mut backend);
                }
                backend.prepare_returns_none = false;
                backend.prepare_error = None;
                expect_eq!(backend.prepare_calls, 1);
                expect_eq!(backend.enter_calls, 0);
                expect_eq!(backend.shallow_idle_calls, 1);
                expect_eq!(COUNTER_CPU_IDLE_DENIED_FALLBACKS.value_curr_cpu(), denied_before_prep);
                expect_eq!(
                    load_idle_wakeup_deadline_boot(local_cpu as usize),
                    IDLE_WAKEUP_ACTIVE_SENTINEL
                );
            }
        }

        // Re-enable interrupts and preemption before synchronizing across CPUs and dropping retired
        // `PowerDomainSet`s so heap deallocation happens with interrupts enabled.
        drop(_irqd);
        drop(_preempt);
        // SAFETY: `MpIpiTarget::All` does not require interrupts disabled on the calling CPU.
        unsafe {
            mp::sync_exec(mp::MpIpiTarget::All, 0, || {});
        }
        drop(retired_end);
    }

    /// Drives `enter_governed_idle_with` for pending-preemption aborts and horizon/empty fast paths.
    #[test]
    fn enter_governed_idle_preemption_and_fast_paths() {
        // SAFETY: Called from normal thread context with no spinlocks held.
        let previous_affinity = unsafe { ThreadPtr::current().get_cpu_affinity() };
        let _restore_affinity = zr::defer(move || {
            // SAFETY: Restores the original CPU affinity on exit.
            let _ = unsafe { ThreadPtr::current().set_cpu_affinity(previous_affinity) };
        });
        let target_cpu = pick_governed_idle_test_cpu();
        // SAFETY: Pins the test thread to `target_cpu` with no spinlocks held.
        let _ = unsafe { ThreadPtr::current().set_cpu_affinity(cpu_num_to_mask(target_cpu)) };
        let local_cpu = curr_cpu_num();
        assert_eq!(local_cpu, target_cpu);

        let fast_set = unwrap_ok!(make_fast_test_domain_set(local_cpu));
        let long_residency_set = unwrap_ok!(make_long_residency_test_domain_set(local_cpu));
        let empty_set = PowerDomainSet::default();

        let fake_hw = FakeHardwareWakeupTimer::new(true, 0);
        stack_pin_init!(let fake_broadcast = IdleWakeupBroadcast::<8, _>::pin_init(&fake_hw));
        let fake_broadcast_handle = FakeBroadcast::new(local_cpu, &fake_broadcast);

        let (_preempt, _irqd) = unwrap_some!(
            acquire_governed_idle_irq_context(local_cpu),
            "failed to acquire IRQ/preempt-disabled context on target CPU with preempts_pending == 0"
        );

        let sched = &PerCpu::get_current().scheduler;
        let orig_active_level = sched.get_active_power_level();
        let orig_domain_set = sched.exchange_power_domain_set(fast_set);
        let mut orig_domain_slot = Some(orig_domain_set);
        let retired_fast;
        let retired_long;
        let mut retired_end: Option<PowerDomainSet> = None;

        {
            let _restore = zr::defer(|| {
                if let Some(orig) = orig_domain_slot.take() {
                    retired_end = Some(sched.exchange_power_domain_set(orig));
                    if let Some(level) = orig_active_level {
                        let _ = sched.update_active_power_level(level);
                    }
                }
                // SAFETY: Running on `local_cpu` with interrupts disabled.
                unsafe {
                    IDLE_PREDICTORS.with_current_cpu_mut(local_cpu, |predictor| predictor.reset());
                }
                sched.reset_processor_idle_time();
            });

            let mut backend = FakeBackend::new(local_cpu, &fake_broadcast_handle);
            // SAFETY: Running on `local_cpu` with interrupts disabled and `queue_lock_` not held.
            unsafe {
                sched.refresh_selectable_deep_idle_flags_with(|interface, arg| {
                    backend.is_state_supported(interface, arg)
                });
            }

            // 1. Pending preemption before `prepare` returns early without calling `prepare`,
            //    `enter`, or shallow idle.
            // SAFETY: Running on `local_cpu` with interrupts disabled.
            unsafe {
                IDLE_PREDICTORS.with_current_cpu_mut(local_cpu, |predictor| predictor.reset());
            }
            backend.reset_counts();
            {
                let _clear_pending = zr::defer(|| {
                    // SAFETY: Running on `local_cpu` with interrupts and preemption disabled.
                    unsafe { (*current_preemption_state()).preempts_pending_clear() };
                });
                // SAFETY: Running on `local_cpu` with interrupts and preemption disabled.
                unsafe {
                    (*current_preemption_state()).preempts_pending_add(cpu_num_to_mask(local_cpu));
                }
                // SAFETY: Running on `local_cpu` with interrupts and preemption disabled, no locks
                // held, using `FakeBackend`, and `_restore` resets predictor and idle accounting
                // before re-enabling interrupts.
                unsafe {
                    IdlePowerThread::enter_governed_idle_with(local_cpu, sched, &mut backend);
                }
            }
            expect_eq!(backend.prepare_calls, 0);
            expect_eq!(backend.enter_calls, 0);
            expect_eq!(backend.shallow_idle_calls, 0);

            // 2. `enter` error with a pending preemption aborts directly without falling back to
            //    shallow idle or biasing `IDLE_PREDICTORS`, incrementing `denied_fallbacks` only
            //    for `CpuIdleError::Denied`.
            for (err, expect_denied_delta) in
                [(CpuIdleError::Denied, 1i64), (CpuIdleError::Canceled, 0i64)]
            {
                // SAFETY: Running on `local_cpu` with interrupts disabled.
                unsafe {
                    IDLE_PREDICTORS.with_current_cpu_mut(local_cpu, |predictor| predictor.reset());
                }
                let denied_before_abort = COUNTER_CPU_IDLE_DENIED_FALLBACKS.value_curr_cpu();
                backend.reset_counts();
                backend.next_result = Err(err);
                backend.pend_preempt_on_enter = true;
                {
                    let _clear_pending = zr::defer(|| {
                        // SAFETY: Running on `local_cpu` with interrupts and preemption disabled;
                        // `current_preemption_state()` points to the current thread's live
                        // `PreemptionState`.
                        unsafe { (*current_preemption_state()).preempts_pending_clear() };
                    });
                    // SAFETY: Same as above.
                    unsafe {
                        IdlePowerThread::enter_governed_idle_with(local_cpu, sched, &mut backend);
                    }
                    expect_true!(preempts_pending() != 0);
                }
                backend.pend_preempt_on_enter = false;
                expect_eq!(backend.prepare_calls, 1);
                expect_eq!(backend.enter_calls, 1);
                expect_eq!(backend.shallow_idle_calls, 0);
                expect_eq!(
                    COUNTER_CPU_IDLE_DENIED_FALLBACKS.value_curr_cpu(),
                    denied_before_abort + expect_denied_delta
                );
                expect_eq!(
                    load_idle_wakeup_deadline_boot(local_cpu as usize),
                    IDLE_WAKEUP_ACTIVE_SENTINEL
                );
                // Predictor was not biased by the aborted attempt: without resetting it, a
                // follow-up selection still picks `[C3, C2]`.
                // SAFETY: Running on `local_cpu` with interrupts disabled and `queue_lock_` not held.
                let still_selected = unsafe {
                    IDLE_PREDICTORS.with_current_cpu(local_cpu, |predictor| {
                        sched.select_idle_power_state(
                            TimerStopSupport::Unsupported,
                            zx_msec(200),
                            predictor,
                            |interface, arg| backend.is_state_supported(interface, arg),
                        )
                    })
                };
                expect_true!(still_selected.is_some());
            }

            // 3. Residency above timer horizon (10 s > 200 ms fake horizon) takes the shallow
            //    idle path without calling `prepare` or `enter`.
            // SAFETY: Running on `local_cpu` with interrupts disabled.
            unsafe {
                IDLE_PREDICTORS.with_current_cpu_mut(local_cpu, |predictor| predictor.reset());
            }
            retired_fast = sched.exchange_power_domain_set(long_residency_set);
            // SAFETY: Running on `local_cpu` with interrupts disabled and `queue_lock_` not held.
            unsafe {
                sched.refresh_selectable_deep_idle_flags_with(|interface, arg| {
                    backend.is_state_supported(interface, arg)
                });
            }
            backend.reset_counts();
            // SAFETY: Same as above.
            unsafe { IdlePowerThread::enter_governed_idle_with(local_cpu, sched, &mut backend) };
            expect_eq!(backend.prepare_calls, 0);
            expect_eq!(backend.enter_calls, 0);
            expect_eq!(backend.shallow_idle_calls, 1);

            // 4. Empty domain set takes the lock-free `has_selectable_deep_idle_state` fast path
            //    straight to baseline shallow idle.
            retired_long = sched.exchange_power_domain_set(empty_set);
            backend.reset_counts();
            // SAFETY: Same as above.
            unsafe { IdlePowerThread::enter_governed_idle_with(local_cpu, sched, &mut backend) };
            expect_eq!(backend.prepare_calls, 0);
            expect_eq!(backend.enter_calls, 0);
            expect_eq!(backend.shallow_idle_calls, 1);
        }

        drop(_irqd);
        drop(_preempt);
        // SAFETY: `MpIpiTarget::All` does not require interrupts disabled on the calling CPU.
        unsafe {
            mp::sync_exec(mp::MpIpiTarget::All, 0, || {});
        }
        drop((retired_fast, retired_long, retired_end));
    }

    /// Drives `enter_governed_idle_with` broadcast guards, non-timer-stopping bypass, and armed registration.
    #[test]
    fn enter_governed_idle_broadcast_guards_and_registration() {
        // SAFETY: Called from normal thread context with no spinlocks held.
        let previous_affinity = unsafe { ThreadPtr::current().get_cpu_affinity() };
        let _restore_affinity = zr::defer(move || {
            // SAFETY: Restores the original CPU affinity on exit.
            let _ = unsafe { ThreadPtr::current().set_cpu_affinity(previous_affinity) };
        });
        let target_cpu = pick_governed_idle_test_cpu();
        // SAFETY: Pins the test thread to `target_cpu` with no spinlocks held.
        let _ = unsafe { ThreadPtr::current().set_cpu_affinity(cpu_num_to_mask(target_cpu)) };
        let local_cpu = curr_cpu_num();
        assert_eq!(local_cpu, target_cpu);

        let fast_set = unwrap_ok!(make_fast_test_domain_set(local_cpu));
        let timer_stops_set = unwrap_ok!(make_timer_stops_test_domain_set(local_cpu));
        let fake_hw = FakeHardwareWakeupTimer::new(true, 0);
        stack_pin_init!(let fake_broadcast = IdleWakeupBroadcast::<8, _>::pin_init(&fake_hw));
        let fake_broadcast_handle = FakeBroadcast::new(local_cpu, &fake_broadcast);

        let (_preempt, _irqd) = unwrap_some!(
            acquire_governed_idle_irq_context(local_cpu),
            "failed to acquire IRQ/preempt-disabled context on target CPU with preempts_pending == 0"
        );

        let sched = &PerCpu::get_current().scheduler;
        let orig_active_level = sched.get_active_power_level();
        let orig_domain_set = sched.exchange_power_domain_set(fast_set);
        let mut orig_domain_slot = Some(orig_domain_set);
        let retired_fast;
        let mut retired_end: Option<PowerDomainSet> = None;

        {
            let _restore = zr::defer(|| {
                if let Some(orig) = orig_domain_slot.take() {
                    retired_end = Some(sched.exchange_power_domain_set(orig));
                    if let Some(level) = orig_active_level {
                        let _ = sched.update_active_power_level(level);
                    }
                }
                // SAFETY: Running on `local_cpu` with interrupts disabled.
                unsafe {
                    IDLE_PREDICTORS.with_current_cpu_mut(local_cpu, |predictor| predictor.reset());
                }
                sched.reset_processor_idle_time();
            });

            let mut backend = FakeBackend::new(local_cpu, &fake_broadcast_handle);
            // SAFETY: Running on `local_cpu` with interrupts disabled and `queue_lock_` not held.
            unsafe {
                sched.refresh_selectable_deep_idle_flags_with(|interface, arg| {
                    backend.is_state_supported(interface, arg)
                });
            }

            // 1. Defensive guard: if `prepare` reports `local_timer_stops == true` while
            //    `wakeup_broadcast()` is `None`, fall back to shallow idle without arming hardware
            //    or entering deep idle.
            // SAFETY: Running on `local_cpu` with interrupts disabled.
            unsafe {
                IDLE_PREDICTORS.with_current_cpu_mut(local_cpu, |predictor| predictor.reset());
            }
            let arms_before_guard = fake_hw.arm_calls.load(Ordering::Relaxed);
            backend.reset_counts();
            backend.force_prepared_local_timer_stops = Some(true);
            // SAFETY: Running on `local_cpu` with interrupts and preemption disabled, no locks
            // held, using `FakeBackend`, and `_restore` resets predictor and idle accounting
            // before re-enabling interrupts.
            unsafe { IdlePowerThread::enter_governed_idle_with(local_cpu, sched, &mut backend) };
            backend.force_prepared_local_timer_stops = None;
            expect_eq!(backend.prepare_calls, 1);
            expect_eq!(backend.enter_calls, 0);
            expect_eq!(backend.shallow_idle_calls, 1);
            expect_eq!(fake_broadcast_handle.clear_wakeup_calls.get(), 0);
            expect_eq!(fake_hw.arm_calls.load(Ordering::Relaxed), arms_before_guard);

            // 2. Non-timer-stopping bypass: with `wakeup_broadcast()` enabled on a domain whose
            //    prepared states do NOT stop the local timer (`fast_set`), deep idle proceeds
            //    without registering, clearing, or incrementing broadcast kcounters.
            // SAFETY: Running on `local_cpu` with interrupts disabled.
            unsafe {
                IDLE_PREDICTORS.with_current_cpu_mut(local_cpu, |predictor| predictor.reset());
            }
            let regs_before_non_ts = COUNTER_WAKEUP_BROADCAST_REGISTRATIONS.value_curr_cpu();
            let rearms_before_non_ts = COUNTER_WAKEUP_BROADCAST_HW_REARMS.value_curr_cpu();
            let arms_before_non_ts = fake_hw.arm_calls.load(Ordering::Relaxed);
            let disarms_before_non_ts = fake_hw.disarm_calls.load(Ordering::Relaxed);
            backend.reset_counts();
            backend.broadcast_enabled = true;
            // SAFETY: Same as above.
            unsafe { IdlePowerThread::enter_governed_idle_with(local_cpu, sched, &mut backend) };
            backend.broadcast_enabled = false;
            expect_eq!(backend.prepare_calls, 1);
            expect_eq!(backend.enter_calls, 1);
            expect_eq!(backend.shallow_idle_calls, 0);
            expect_eq!(backend.observed_broadcast_slot, ZX_TIME_INFINITE);
            expect_eq!(fake_broadcast_handle.clear_wakeup_calls.get(), 0);
            expect_eq!(fake_hw.arm_calls.load(Ordering::Relaxed), arms_before_non_ts);
            expect_eq!(fake_hw.disarm_calls.load(Ordering::Relaxed), disarms_before_non_ts);
            expect_eq!(COUNTER_WAKEUP_BROADCAST_REGISTRATIONS.value_curr_cpu(), regs_before_non_ts);
            expect_eq!(COUNTER_WAKEUP_BROADCAST_HW_REARMS.value_curr_cpu(), rearms_before_non_ts);

            // 3. `LOCAL_TIMER_STOPS` domain with `wakeup_broadcast() == None` takes fast path
            //    straight to shallow idle.
            retired_fast = sched.exchange_power_domain_set(timer_stops_set);
            // SAFETY: Running on `local_cpu` with interrupts disabled and `queue_lock_` not held.
            unsafe {
                sched.refresh_selectable_deep_idle_flags_with(|interface, arg| {
                    backend.is_state_supported(interface, arg)
                });
            }
            let arms_before_no_bc = fake_hw.arm_calls.load(Ordering::Relaxed);
            backend.reset_counts();
            // SAFETY: Same as above.
            unsafe { IdlePowerThread::enter_governed_idle_with(local_cpu, sched, &mut backend) };
            expect_eq!(backend.prepare_calls, 0);
            expect_eq!(backend.enter_calls, 0);
            expect_eq!(backend.shallow_idle_calls, 1);
            expect_eq!(fake_hw.arm_calls.load(Ordering::Relaxed), arms_before_no_bc);

            // 4. `AlwaysOnWakeupTimer` + `WakeupRegistration::Armed`: arms broadcast hardware,
            //    increments registration + rearm kcounters, enters deep idle with slot armed, and
            //    clears the slot + eagerly disarms hardware on exit.
            // SAFETY: Running on `local_cpu` with interrupts disabled.
            unsafe {
                IDLE_PREDICTORS.with_current_cpu_mut(local_cpu, |predictor| predictor.reset());
            }
            let regs_before = COUNTER_WAKEUP_BROADCAST_REGISTRATIONS.value_curr_cpu();
            let rearms_before = COUNTER_WAKEUP_BROADCAST_HW_REARMS.value_curr_cpu();
            let cpu_before_ts = COUNTER_CPU_IDLE_CPU_ENTRIES.value_curr_cpu();
            let arms_before_ts = fake_hw.arm_calls.load(Ordering::Relaxed);
            let disarms_before_ts = fake_hw.disarm_calls.load(Ordering::Relaxed);
            backend.reset_counts();
            backend.broadcast_enabled = true;
            backend.next_result = Ok(CpuIdleOutcome {
                candidate_pos: 0,
                domain_last_cpu: false,
                denied_by_platform: false,
            });
            // SAFETY: Same as above.
            unsafe { IdlePowerThread::enter_governed_idle_with(local_cpu, sched, &mut backend) };
            expect_eq!(backend.prepare_calls, 1);
            expect_eq!(backend.enter_calls, 1);
            expect_eq!(backend.shallow_idle_calls, 0);
            expect_eq!(backend.observed_broadcast_slot, backend.last_peeked_boot_deadline.get());
            expect_eq!(fake_broadcast_handle.clear_wakeup_calls.get(), 1);
            expect_eq!(fake_hw.arm_calls.load(Ordering::Relaxed), arms_before_ts + 1);
            expect_eq!(fake_hw.disarm_calls.load(Ordering::Relaxed), disarms_before_ts + 1);
            expect_eq!(fake_broadcast.slot_deadline_for_test(local_cpu), ZX_TIME_INFINITE);
            expect_eq!(fake_broadcast.active_mask_for_test(), 0);
            expect_eq!(fake_broadcast.armed_deadline_hint(), ZX_TIME_INFINITE);
            expect_eq!(COUNTER_WAKEUP_BROADCAST_REGISTRATIONS.value_curr_cpu(), regs_before + 1);
            expect_eq!(COUNTER_WAKEUP_BROADCAST_HW_REARMS.value_curr_cpu(), rearms_before + 1);
            expect_eq!(COUNTER_CPU_IDLE_CPU_ENTRIES.value_curr_cpu(), cpu_before_ts + 1);

            // 5. `AlwaysOnWakeupTimer` + `Armed` with pending preemption after registration:
            //    clears the broadcast slot, eagerly disarms hardware, and returns early.
            // SAFETY: Running on `local_cpu` with interrupts disabled.
            unsafe {
                IDLE_PREDICTORS.with_current_cpu_mut(local_cpu, |predictor| predictor.reset());
            }
            let regs_before_preempt = COUNTER_WAKEUP_BROADCAST_REGISTRATIONS.value_curr_cpu();
            let rearms_before_preempt = COUNTER_WAKEUP_BROADCAST_HW_REARMS.value_curr_cpu();
            let arms_before_preempt = fake_hw.arm_calls.load(Ordering::Relaxed);
            let disarms_before_preempt = fake_hw.disarm_calls.load(Ordering::Relaxed);
            backend.reset_counts();
            fake_broadcast_handle.pend_preempt_on_register.set(true);
            {
                let _clear_pending = zr::defer(|| {
                    // SAFETY: Running on `local_cpu` with interrupts and preemption disabled.
                    unsafe { (*current_preemption_state()).preempts_pending_clear() };
                });
                // SAFETY: Running on `local_cpu` with interrupts and preemption disabled, no locks
                // held, using `FakeBackend`, and `_restore` resets predictor and idle accounting
                // before re-enabling interrupts.
                unsafe {
                    IdlePowerThread::enter_governed_idle_with(local_cpu, sched, &mut backend);
                }
                expect_true!(preempts_pending() != 0);
            }
            fake_broadcast_handle.pend_preempt_on_register.set(false);
            expect_eq!(backend.prepare_calls, 1);
            expect_eq!(backend.enter_calls, 0);
            expect_eq!(backend.shallow_idle_calls, 0);
            expect_eq!(fake_broadcast_handle.clear_wakeup_calls.get(), 1);
            expect_eq!(fake_hw.arm_calls.load(Ordering::Relaxed), arms_before_preempt + 1);
            expect_eq!(fake_hw.disarm_calls.load(Ordering::Relaxed), disarms_before_preempt + 1);
            expect_eq!(fake_broadcast.slot_deadline_for_test(local_cpu), ZX_TIME_INFINITE);
            expect_eq!(fake_broadcast.active_mask_for_test(), 0);
            expect_eq!(fake_broadcast.armed_deadline_hint(), ZX_TIME_INFINITE);
            expect_eq!(
                COUNTER_WAKEUP_BROADCAST_REGISTRATIONS.value_curr_cpu(),
                regs_before_preempt + 1
            );
            expect_eq!(
                COUNTER_WAKEUP_BROADCAST_HW_REARMS.value_curr_cpu(),
                rearms_before_preempt + 1
            );
        }

        drop(_irqd);
        drop(_preempt);
        // SAFETY: `MpIpiTarget::All` does not require interrupts disabled on the calling CPU.
        unsafe {
            mp::sync_exec(mp::MpIpiTarget::All, 0, || {});
        }
        drop((retired_fast, retired_end));
    }

    /// Drives `enter_governed_idle_with` broadcast `AlreadyDue`, `Unavailable`, and peer-hint paths.
    #[test]
    fn enter_governed_idle_broadcast_due_unavailable_and_peer() {
        // SAFETY: Called from normal thread context with no spinlocks held.
        let previous_affinity = unsafe { ThreadPtr::current().get_cpu_affinity() };
        let _restore_affinity = zr::defer(move || {
            // SAFETY: Restores the original CPU affinity on exit.
            let _ = unsafe { ThreadPtr::current().set_cpu_affinity(previous_affinity) };
        });
        let target_cpu = pick_governed_idle_test_cpu();
        // SAFETY: Pins the test thread to `target_cpu` with no spinlocks held.
        let _ = unsafe { ThreadPtr::current().set_cpu_affinity(cpu_num_to_mask(target_cpu)) };
        let local_cpu = curr_cpu_num();
        assert_eq!(local_cpu, target_cpu);

        let timer_stops_set = unwrap_ok!(make_timer_stops_test_domain_set(local_cpu));
        let fake_hw = FakeHardwareWakeupTimer::new(true, 0);
        stack_pin_init!(let fake_broadcast = IdleWakeupBroadcast::<8, _>::pin_init(&fake_hw));
        let fake_broadcast_handle = FakeBroadcast::new(local_cpu, &fake_broadcast);

        let (_preempt, _irqd) = unwrap_some!(
            acquire_governed_idle_irq_context(local_cpu),
            "failed to acquire IRQ/preempt-disabled context on target CPU with preempts_pending == 0"
        );

        let sched = &PerCpu::get_current().scheduler;
        let orig_active_level = sched.get_active_power_level();
        let orig_domain_set = sched.exchange_power_domain_set(timer_stops_set);
        let mut orig_domain_slot = Some(orig_domain_set);
        let mut retired_end: Option<PowerDomainSet> = None;

        {
            let _restore = zr::defer(|| {
                if let Some(orig) = orig_domain_slot.take() {
                    retired_end = Some(sched.exchange_power_domain_set(orig));
                    if let Some(level) = orig_active_level {
                        let _ = sched.update_active_power_level(level);
                    }
                }
                // SAFETY: Running on `local_cpu` with interrupts disabled.
                unsafe {
                    IDLE_PREDICTORS.with_current_cpu_mut(local_cpu, |predictor| predictor.reset());
                }
                sched.reset_processor_idle_time();
            });

            let mut backend = FakeBackend::new(local_cpu, &fake_broadcast_handle);
            backend.broadcast_enabled = true;
            backend.next_result = Ok(CpuIdleOutcome {
                candidate_pos: 0,
                domain_last_cpu: false,
                denied_by_platform: false,
            });
            // SAFETY: Running on `local_cpu` with interrupts disabled and `queue_lock_` not held.
            unsafe {
                sched.refresh_selectable_deep_idle_flags_with(|interface, arg| {
                    backend.is_state_supported(interface, arg)
                });
            }

            // 1. `AlwaysOnWakeupTimer` + `WakeupRegistration::AlreadyDue`: returns early without
            //    entering deep or shallow idle or calling `clear_deadline`.
            // SAFETY: Running on `local_cpu` with interrupts disabled.
            unsafe {
                IDLE_PREDICTORS.with_current_cpu_mut(local_cpu, |predictor| predictor.reset());
            }
            let regs_before_due = COUNTER_WAKEUP_BROADCAST_REGISTRATIONS.value_curr_cpu();
            let rearms_before_due = COUNTER_WAKEUP_BROADCAST_HW_REARMS.value_curr_cpu();
            let arms_before_due = fake_hw.arm_calls.load(Ordering::Relaxed);
            let disarms_before_due = fake_hw.disarm_calls.load(Ordering::Relaxed);
            backend.reset_counts();
            fake_broadcast_handle.register_now_advance_ns.set(zx_msec(200));
            // SAFETY: Running on `local_cpu` with interrupts and preemption disabled, no locks
            // held, using `FakeBackend`, and `_restore` resets predictor and idle accounting
            // before re-enabling interrupts.
            unsafe { IdlePowerThread::enter_governed_idle_with(local_cpu, sched, &mut backend) };
            fake_broadcast_handle.register_now_advance_ns.set(0);
            expect_eq!(backend.prepare_calls, 1);
            expect_eq!(backend.enter_calls, 0);
            expect_eq!(backend.shallow_idle_calls, 0);
            expect_eq!(fake_broadcast_handle.clear_wakeup_calls.get(), 0);
            expect_eq!(fake_hw.arm_calls.load(Ordering::Relaxed), arms_before_due);
            expect_eq!(fake_hw.disarm_calls.load(Ordering::Relaxed), disarms_before_due);
            expect_eq!(COUNTER_WAKEUP_BROADCAST_REGISTRATIONS.value_curr_cpu(), regs_before_due);
            expect_eq!(COUNTER_WAKEUP_BROADCAST_HW_REARMS.value_curr_cpu(), rearms_before_due);
            expect_eq!(fake_broadcast.slot_deadline_for_test(local_cpu), ZX_TIME_INFINITE);
            expect_eq!(fake_broadcast.active_mask_for_test(), 0);
            expect_eq!(
                load_idle_wakeup_deadline_boot(local_cpu as usize),
                IDLE_WAKEUP_ACTIVE_SENTINEL
            );

            // 2. `AlwaysOnWakeupTimer` + `WakeupRegistration::Unavailable`: attempts hardware
            //    arming once, falls back to shallow idle without entering deep idle or calling
            //    `clear_deadline`.
            // SAFETY: Running on `local_cpu` with interrupts disabled.
            unsafe {
                IDLE_PREDICTORS.with_current_cpu_mut(local_cpu, |predictor| predictor.reset());
            }
            let regs_before_unavail = COUNTER_WAKEUP_BROADCAST_REGISTRATIONS.value_curr_cpu();
            let rearms_before_unavail = COUNTER_WAKEUP_BROADCAST_HW_REARMS.value_curr_cpu();
            let arms_before_unavail = fake_hw.arm_calls.load(Ordering::Relaxed);
            let disarms_before_unavail = fake_hw.disarm_calls.load(Ordering::Relaxed);
            fake_hw.available.store(false, Ordering::Relaxed);
            backend.reset_counts();
            // SAFETY: Same as above.
            unsafe { IdlePowerThread::enter_governed_idle_with(local_cpu, sched, &mut backend) };
            fake_hw.available.store(true, Ordering::Relaxed);
            expect_eq!(backend.prepare_calls, 1);
            expect_eq!(backend.enter_calls, 0);
            expect_eq!(backend.shallow_idle_calls, 1);
            expect_eq!(fake_broadcast_handle.clear_wakeup_calls.get(), 0);
            expect_eq!(fake_hw.arm_calls.load(Ordering::Relaxed), arms_before_unavail + 1);
            expect_eq!(fake_hw.disarm_calls.load(Ordering::Relaxed), disarms_before_unavail);
            expect_eq!(
                COUNTER_WAKEUP_BROADCAST_REGISTRATIONS.value_curr_cpu(),
                regs_before_unavail
            );
            expect_eq!(COUNTER_WAKEUP_BROADCAST_HW_REARMS.value_curr_cpu(), rearms_before_unavail);
            expect_eq!(fake_broadcast.slot_deadline_for_test(local_cpu), ZX_TIME_INFINITE);
            expect_eq!(fake_broadcast.active_mask_for_test(), 0);
            expect_eq!(
                load_idle_wakeup_deadline_boot(local_cpu as usize),
                IDLE_WAKEUP_ACTIVE_SENTINEL
            );

            // 3. Registration behind an already-armed earlier peer deadline (`Armed && !rearmed`)
            //    neither re-arms nor disarms hardware, leaves `hw_rearms` unchanged, preserves the
            //    peer slot/hint across `clear_deadline`, and clamps only `BOOT_CPU_ID`'s published
            //    wakeup deadline (secondary CPUs publish their unclamped local comparator deadline).
            // SAFETY: Running on `local_cpu` with interrupts disabled.
            unsafe {
                IDLE_PREDICTORS.with_current_cpu_mut(local_cpu, |predictor| predictor.reset());
            }
            let peer = if local_cpu == 7 { 6 } else { 7 };
            let now: zx_instant_boot_t = 1_000_000_000;
            expect_true!(
                fake_broadcast.register_deadline_with_now(peer, now + zx_msec(50), now, || now)
                    == (WakeupRegistration::Armed, true)
            );
            let peer_hint = fake_broadcast.armed_deadline_hint();
            let regs_before_peer = COUNTER_WAKEUP_BROADCAST_REGISTRATIONS.value_curr_cpu();
            let rearms_before_peer = COUNTER_WAKEUP_BROADCAST_HW_REARMS.value_curr_cpu();
            let arms_before_peer = fake_hw.arm_calls.load(Ordering::Relaxed);
            let disarms_before_peer = fake_hw.disarm_calls.load(Ordering::Relaxed);
            backend.reset_counts();
            backend.fixed_now_boot = Some(now);
            // SAFETY: Same as above.
            unsafe { IdlePowerThread::enter_governed_idle_with(local_cpu, sched, &mut backend) };
            backend.fixed_now_boot = None;
            expect_eq!(backend.prepare_calls, 1);
            expect_eq!(backend.enter_calls, 1);
            expect_eq!(backend.shallow_idle_calls, 0);
            expect_eq!(backend.observed_broadcast_slot, backend.last_peeked_boot_deadline.get());
            let expected_published_wakeup = if local_cpu == BOOT_CPU_ID {
                peer_hint
            } else {
                backend.last_peeked_boot_deadline.get()
            };
            expect_eq!(backend.observed_wakeup_deadline, expected_published_wakeup);
            expect_eq!(fake_broadcast_handle.clear_wakeup_calls.get(), 1);
            expect_eq!(fake_hw.arm_calls.load(Ordering::Relaxed), arms_before_peer);
            expect_eq!(fake_hw.disarm_calls.load(Ordering::Relaxed), disarms_before_peer);
            expect_eq!(
                COUNTER_WAKEUP_BROADCAST_REGISTRATIONS.value_curr_cpu(),
                regs_before_peer + 1
            );
            expect_eq!(COUNTER_WAKEUP_BROADCAST_HW_REARMS.value_curr_cpu(), rearms_before_peer);
            expect_eq!(fake_broadcast.slot_deadline_for_test(local_cpu), ZX_TIME_INFINITE);
            expect_eq!(fake_broadcast.armed_deadline_hint(), peer_hint);
            expect_eq!(fake_broadcast.active_mask_for_test(), cpu_num_to_mask(peer));
            fake_broadcast.clear_deadline(peer);
            expect_eq!(fake_broadcast.active_mask_for_test(), 0);
            expect_eq!(fake_broadcast.armed_deadline_hint(), ZX_TIME_INFINITE);
        }

        drop(_irqd);
        drop(_preempt);
        // SAFETY: `MpIpiTarget::All` does not require interrupts disabled on the calling CPU.
        unsafe {
            mp::sync_exec(mp::MpIpiTarget::All, 0, || {});
        }
        drop(retired_end);
    }

    /// Drives `enter_governed_idle_with` broadcast cleanup on denial and timerless `LOCAL_TIMER_STOPS`.
    #[test]
    fn enter_governed_idle_broadcast_denial_and_timerless() {
        // SAFETY: Called from normal thread context with no spinlocks held.
        let previous_affinity = unsafe { ThreadPtr::current().get_cpu_affinity() };
        let _restore_affinity = zr::defer(move || {
            // SAFETY: Restores the original CPU affinity on exit.
            let _ = unsafe { ThreadPtr::current().set_cpu_affinity(previous_affinity) };
        });
        let target_cpu = pick_governed_idle_test_cpu();
        // SAFETY: Pins the test thread to `target_cpu` with no spinlocks held.
        let _ = unsafe { ThreadPtr::current().set_cpu_affinity(cpu_num_to_mask(target_cpu)) };
        let local_cpu = curr_cpu_num();
        assert_eq!(local_cpu, target_cpu);

        let timer_stops_set = unwrap_ok!(make_timer_stops_test_domain_set(local_cpu));
        let fake_hw = FakeHardwareWakeupTimer::new(true, 0);
        stack_pin_init!(let fake_broadcast = IdleWakeupBroadcast::<8, _>::pin_init(&fake_hw));
        let fake_broadcast_handle = FakeBroadcast::new(local_cpu, &fake_broadcast);

        let (_preempt, _irqd) = unwrap_some!(
            acquire_governed_idle_irq_context(local_cpu),
            "failed to acquire IRQ/preempt-disabled context on target CPU with preempts_pending == 0"
        );

        let sched = &PerCpu::get_current().scheduler;
        let orig_active_level = sched.get_active_power_level();
        let orig_domain_set = sched.exchange_power_domain_set(timer_stops_set);
        let mut orig_domain_slot = Some(orig_domain_set);
        let mut retired_end: Option<PowerDomainSet> = None;

        {
            let _restore = zr::defer(|| {
                if let Some(orig) = orig_domain_slot.take() {
                    retired_end = Some(sched.exchange_power_domain_set(orig));
                    if let Some(level) = orig_active_level {
                        let _ = sched.update_active_power_level(level);
                    }
                }
                // SAFETY: Running on `local_cpu` with interrupts disabled.
                unsafe {
                    IDLE_PREDICTORS.with_current_cpu_mut(local_cpu, |predictor| predictor.reset());
                }
                sched.reset_processor_idle_time();
            });

            let mut backend = FakeBackend::new(local_cpu, &fake_broadcast_handle);
            backend.broadcast_enabled = true;
            // SAFETY: Running on `local_cpu` with interrupts disabled and `queue_lock_` not held.
            unsafe {
                sched.refresh_selectable_deep_idle_flags_with(|interface, arg| {
                    backend.is_state_supported(interface, arg)
                });
            }

            // 1. `enter` returning `Err(CpuIdleError::Denied)` clears the broadcast slot and
            //    disarms hardware when returning early on pending preemption.
            // SAFETY: Running on `local_cpu` with interrupts disabled.
            unsafe {
                IDLE_PREDICTORS.with_current_cpu_mut(local_cpu, |predictor| predictor.reset());
            }
            let denied_before_ts_err = COUNTER_CPU_IDLE_DENIED_FALLBACKS.value_curr_cpu();
            let arms_before_ts_err = fake_hw.arm_calls.load(Ordering::Relaxed);
            let disarms_before_ts_err = fake_hw.disarm_calls.load(Ordering::Relaxed);
            backend.reset_counts();
            backend.next_result = Err(CpuIdleError::Denied);
            backend.pend_preempt_on_enter = true;
            {
                let _clear_pending = zr::defer(|| {
                    // SAFETY: Running on `local_cpu` with interrupts and preemption disabled.
                    unsafe { (*current_preemption_state()).preempts_pending_clear() };
                });
                // SAFETY: Running on `local_cpu` with interrupts and preemption disabled, no locks
                // held, using `FakeBackend`, and `_restore` resets predictor and idle accounting
                // before re-enabling interrupts.
                unsafe {
                    IdlePowerThread::enter_governed_idle_with(local_cpu, sched, &mut backend);
                }
                expect_true!(preempts_pending() != 0);
            }
            backend.pend_preempt_on_enter = false;
            expect_eq!(backend.prepare_calls, 1);
            expect_eq!(backend.enter_calls, 1);
            expect_eq!(backend.shallow_idle_calls, 0);
            expect_eq!(fake_broadcast_handle.clear_wakeup_calls.get(), 1);
            expect_eq!(fake_hw.arm_calls.load(Ordering::Relaxed), arms_before_ts_err + 1);
            expect_eq!(fake_hw.disarm_calls.load(Ordering::Relaxed), disarms_before_ts_err + 1);
            expect_eq!(fake_broadcast.slot_deadline_for_test(local_cpu), ZX_TIME_INFINITE);
            expect_eq!(fake_broadcast.active_mask_for_test(), 0);
            expect_eq!(fake_broadcast.armed_deadline_hint(), ZX_TIME_INFINITE);
            expect_eq!(
                COUNTER_CPU_IDLE_DENIED_FALLBACKS.value_curr_cpu(),
                denied_before_ts_err + 1
            );

            // 2. Denied without a pending preemption falls back to shallow idle only *after*
            //    clearing the broadcast slot and disarming hardware.
            // SAFETY: Running on `local_cpu` with interrupts disabled.
            unsafe {
                IDLE_PREDICTORS.with_current_cpu_mut(local_cpu, |predictor| predictor.reset());
            }
            let denied_before_ts_shallow = COUNTER_CPU_IDLE_DENIED_FALLBACKS.value_curr_cpu();
            let arms_before_ts_shallow = fake_hw.arm_calls.load(Ordering::Relaxed);
            let disarms_before_ts_shallow = fake_hw.disarm_calls.load(Ordering::Relaxed);
            backend.reset_counts();
            // SAFETY: Same as above.
            unsafe { IdlePowerThread::enter_governed_idle_with(local_cpu, sched, &mut backend) };
            backend.next_result = Ok(CpuIdleOutcome {
                candidate_pos: 0,
                domain_last_cpu: false,
                denied_by_platform: false,
            });
            expect_eq!(backend.prepare_calls, 1);
            expect_eq!(backend.enter_calls, 1);
            expect_eq!(backend.shallow_idle_calls, 1);
            expect_eq!(backend.observed_active_mask_on_shallow, 0);
            expect_eq!(backend.observed_armed_hint_on_shallow, ZX_TIME_INFINITE);
            expect_eq!(fake_broadcast_handle.clear_wakeup_calls.get(), 1);
            expect_eq!(fake_hw.arm_calls.load(Ordering::Relaxed), arms_before_ts_shallow + 1);
            expect_eq!(fake_hw.disarm_calls.load(Ordering::Relaxed), disarms_before_ts_shallow + 1);
            expect_eq!(fake_broadcast.slot_deadline_for_test(local_cpu), ZX_TIME_INFINITE);
            expect_eq!(fake_broadcast.active_mask_for_test(), 0);
            expect_eq!(fake_broadcast.armed_deadline_hint(), ZX_TIME_INFINITE);
            expect_eq!(
                COUNTER_CPU_IDLE_DENIED_FALLBACKS.value_curr_cpu(),
                denied_before_ts_shallow + 1
            );

            // 3. Timerless `LOCAL_TIMER_STOPS` entry (`boot_deadline == ZX_TIME_INFINITE`) enters
            //    deep idle without acquiring `hw_lock` for registration or clearance or
            //    incrementing broadcast kcounters.
            // SAFETY: Running on `local_cpu` with interrupts disabled.
            unsafe {
                IDLE_PREDICTORS.with_current_cpu_mut(local_cpu, |predictor| predictor.reset());
            }
            let regs_before_inf = COUNTER_WAKEUP_BROADCAST_REGISTRATIONS.value_curr_cpu();
            let rearms_before_inf = COUNTER_WAKEUP_BROADCAST_HW_REARMS.value_curr_cpu();
            let arms_before_inf = fake_hw.arm_calls.load(Ordering::Relaxed);
            let disarms_before_inf = fake_hw.disarm_calls.load(Ordering::Relaxed);
            backend.reset_counts();
            backend.next_timer_remaining_ns = ZX_TIME_INFINITE;
            // SAFETY: Same as above.
            unsafe { IdlePowerThread::enter_governed_idle_with(local_cpu, sched, &mut backend) };
            backend.next_timer_remaining_ns = zx_msec(200);
            expect_eq!(backend.prepare_calls, 1);
            expect_eq!(backend.enter_calls, 1);
            expect_eq!(backend.shallow_idle_calls, 0);
            expect_eq!(backend.observed_broadcast_slot, ZX_TIME_INFINITE);
            expect_eq!(fake_broadcast_handle.clear_wakeup_calls.get(), 0);
            expect_eq!(fake_hw.arm_calls.load(Ordering::Relaxed), arms_before_inf);
            expect_eq!(fake_hw.disarm_calls.load(Ordering::Relaxed), disarms_before_inf);
            expect_eq!(COUNTER_WAKEUP_BROADCAST_REGISTRATIONS.value_curr_cpu(), regs_before_inf);
            expect_eq!(COUNTER_WAKEUP_BROADCAST_HW_REARMS.value_curr_cpu(), rearms_before_inf);
        }

        drop(_irqd);
        drop(_preempt);
        // SAFETY: `MpIpiTarget::All` does not require interrupts disabled on the calling CPU.
        unsafe {
            mp::sync_exec(mp::MpIpiTarget::All, 0, || {});
        }
        drop(retired_end);
    }

    /// Verifies `enter_governed_idle_with` on `BOOT_CPU_ID` clamps horizon and wakeup deadline.
    #[test]
    fn enter_governed_idle_boot_cpu_clamps_to_broadcast_hint() {
        // Pin unconditionally to `BOOT_CPU_ID` so SMP runs exercise `BOOT_CPU_ID`'s broadcast-hint
        // clamping end to end.
        // SAFETY: Called from normal thread context with no spinlocks held.
        let previous_affinity = unsafe { ThreadPtr::current().get_cpu_affinity() };
        let _restore_affinity = zr::defer(move || {
            // SAFETY: Restores the original CPU affinity on exit.
            let _ = unsafe { ThreadPtr::current().set_cpu_affinity(previous_affinity) };
        });
        // SAFETY: Pins the test thread to `BOOT_CPU_ID` with no spinlocks held.
        let _ = unsafe { ThreadPtr::current().set_cpu_affinity(cpu_num_to_mask(BOOT_CPU_ID)) };
        assert_eq!(curr_cpu_num(), BOOT_CPU_ID);

        let timer_stops_states = [
            IdlePowerStateConfig::ARM_WFI,
            IdlePowerStateConfig {
                power_model: IdlePowerModel::PowerGated { residual_power_nw: 200_000 },
                flags: IdleStateFlags::LOCAL_TIMER_STOPS,
                min_residency_ns: 10_000,
                entry_latency_ns: 200,
                exit_latency_ns: 200,
                scope_cpu_mask: 0,
                control_interface: ControlInterface::ArmPsci,
                control_argument: 0x0000_0004,
                diagnostic_name: "boot-c2-ts",
            },
        ];
        let timer_stops_set = unwrap_ok!(make_test_domain_set(BOOT_CPU_ID, &timer_stops_states));

        let fake_hw = FakeHardwareWakeupTimer::new(true, 0);
        stack_pin_init!(let fake_broadcast = IdleWakeupBroadcast::<8, _>::pin_init(&fake_hw));
        let fake_broadcast_handle = FakeBroadcast::new(BOOT_CPU_ID, &fake_broadcast);

        let (_preempt, _irqd) = unwrap_some!(
            acquire_governed_idle_irq_context(BOOT_CPU_ID),
            "failed to acquire IRQ/preempt-disabled context on BOOT_CPU_ID"
        );

        let sched = &PerCpu::get_current().scheduler;
        let orig_active_level = sched.get_active_power_level();
        let orig_domain_set = sched.exchange_power_domain_set(timer_stops_set);
        let mut orig_domain_slot = Some(orig_domain_set);
        let mut retired_end: Option<PowerDomainSet> = None;

        {
            let _restore = zr::defer(|| {
                if let Some(orig) = orig_domain_slot.take() {
                    retired_end = Some(sched.exchange_power_domain_set(orig));
                    if let Some(level) = orig_active_level {
                        let _ = sched.update_active_power_level(level);
                    }
                }
                // SAFETY: Running on `BOOT_CPU_ID` with interrupts disabled.
                unsafe {
                    IDLE_PREDICTORS
                        .with_current_cpu_mut(BOOT_CPU_ID, |predictor| predictor.reset());
                }
                sched.reset_processor_idle_time();
            });

            // SAFETY: Running on `BOOT_CPU_ID` with interrupts disabled.
            unsafe {
                IDLE_PREDICTORS.with_current_cpu_mut(BOOT_CPU_ID, |predictor| predictor.reset());
            }
            sched.reset_processor_idle_time();

            let fixed_now: zx_instant_boot_t = 1_000_000_000;
            let mut backend = FakeBackend::new(BOOT_CPU_ID, &fake_broadcast_handle);
            backend.broadcast_enabled = true;
            backend.fixed_now_boot = Some(fixed_now);
            backend.next_result = Ok(CpuIdleOutcome {
                candidate_pos: 0,
                domain_last_cpu: false,
                denied_by_platform: false,
            });
            // SAFETY: Running on `BOOT_CPU_ID` with interrupts disabled and `queue_lock_` not held.
            unsafe {
                sched.refresh_selectable_deep_idle_flags_with(|interface, arg| {
                    backend.is_state_supported(interface, arg)
                });
            }

            // 1. Peer deadline earlier than `BOOT_CPU_ID`'s comparator but above `min_residency_ns`
            //    clamps `BOOT_CPU_ID`'s published wakeup deadline to `peer_hint` while registering
            //    `BOOT_CPU_ID`'s unclamped local comparator deadline in its broadcast slot.
            let peer: cpu_num_t = BOOT_CPU_ID + 1;
            let peer_hint = fixed_now + zx_msec(50);
            expect_true!(
                fake_broadcast.register_deadline_with_now(peer, peer_hint, fixed_now, || fixed_now)
                    == (WakeupRegistration::Armed, true)
            );
            backend.reset_counts();
            // SAFETY: Running on `BOOT_CPU_ID` with interrupts and preemption disabled.
            unsafe { IdlePowerThread::enter_governed_idle_with(BOOT_CPU_ID, sched, &mut backend) };
            expect_eq!(backend.prepare_calls, 1);
            expect_eq!(backend.enter_calls, 1);
            expect_eq!(backend.shallow_idle_calls, 0);
            expect_eq!(backend.observed_wakeup_deadline, peer_hint);
            expect_eq!(backend.observed_broadcast_slot, fixed_now + zx_msec(200));
            expect_eq!(fake_broadcast.active_mask_for_test(), cpu_num_to_mask(peer));
            expect_eq!(fake_broadcast.armed_deadline_hint(), peer_hint);
            fake_broadcast.clear_deadline(peer);

            // 2. Imminent peer deadline below `min_residency_ns` (1 us < 10 us) clamps
            //    `BOOT_CPU_ID`'s selection horizon so it falls back to shallow idle without
            //    calling `prepare` or `enter`.
            // SAFETY: Running on `BOOT_CPU_ID` with interrupts disabled.
            unsafe {
                IDLE_PREDICTORS.with_current_cpu_mut(BOOT_CPU_ID, |predictor| predictor.reset());
            }
            let imminent_hint = fixed_now + 1_000;
            expect_true!(
                fake_broadcast
                    .register_deadline_with_now(peer, imminent_hint, fixed_now, || fixed_now)
                    == (WakeupRegistration::Armed, true)
            );
            backend.reset_counts();
            // SAFETY: Same as above.
            unsafe { IdlePowerThread::enter_governed_idle_with(BOOT_CPU_ID, sched, &mut backend) };
            expect_eq!(backend.prepare_calls, 0);
            expect_eq!(backend.enter_calls, 0);
            expect_eq!(backend.shallow_idle_calls, 1);
            expect_eq!(fake_broadcast.active_mask_for_test(), cpu_num_to_mask(peer));
            expect_eq!(fake_broadcast.armed_deadline_hint(), imminent_hint);
            fake_broadcast.clear_deadline(peer);
            expect_eq!(fake_broadcast.active_mask_for_test(), 0);
        }

        drop(_irqd);
        drop(_preempt);
        // SAFETY: `MpIpiTarget::All` does not require interrupts disabled on the calling CPU.
        unsafe {
            mp::sync_exec(mp::MpIpiTarget::All, 0, || {});
        }
        drop(retired_end);
    }

    /// Verifies `clamp_domain_peer_ns_with_broadcast` across caller, scope, mode, and hint cases.
    #[test]
    fn clamp_domain_peer_ns_with_broadcast_branches() {
        let now_boot: zx_instant_boot_t = 100_000_000;
        let peer_ns: zx_duration_mono_t = 20_000_000;
        let boot_bit = 1u64 << BOOT_CPU_ID;
        let other_cluster = 0xf0u64 & !boot_bit;
        let secondary_cpu = BOOT_CPU_ID + 1;

        struct Case {
            name: &'static str,
            scope_mask: u64,
            cpu_num: cpu_num_t,
            timer_stop_support: TimerStopSupport,
            armed_hint: zx_instant_boot_t,
            expect_loaded: bool,
            expected_ns: zx_duration_mono_t,
        }

        let cases = [
            Case {
                name: "secondary in boot-containing domain clamps to earlier broadcast hint",
                scope_mask: boot_bit | (1u64 << secondary_cpu),
                cpu_num: secondary_cpu,
                timer_stop_support: TimerStopSupport::AlwaysOnWakeupTimer,
                armed_hint: now_boot + 2_000_000,
                expect_loaded: true,
                expected_ns: 2_000_000,
            },
            Case {
                name: "secondary in boot domain keeps smaller peer_ns when hint is later",
                scope_mask: boot_bit | (1u64 << secondary_cpu),
                cpu_num: secondary_cpu,
                timer_stop_support: TimerStopSupport::AlwaysOnWakeupTimer,
                armed_hint: now_boot + 50_000_000,
                expect_loaded: true,
                expected_ns: peer_ns,
            },
            Case {
                name: "infinite armed hint leaves peer_ns unchanged",
                scope_mask: boot_bit | (1u64 << secondary_cpu),
                cpu_num: secondary_cpu,
                timer_stop_support: TimerStopSupport::AlwaysOnWakeupTimer,
                armed_hint: ZX_TIME_INFINITE,
                expect_loaded: true,
                expected_ns: peer_ns,
            },
            Case {
                name: "overdue broadcast hint clamps to 0",
                scope_mask: boot_bit | (1u64 << secondary_cpu),
                cpu_num: secondary_cpu,
                timer_stop_support: TimerStopSupport::AlwaysOnWakeupTimer,
                armed_hint: now_boot - 500,
                expect_loaded: true,
                expected_ns: 0,
            },
            Case {
                name: "domain without BOOT_CPU_ID skips broadcast hint",
                scope_mask: other_cluster,
                cpu_num: 4,
                timer_stop_support: TimerStopSupport::AlwaysOnWakeupTimer,
                armed_hint: now_boot + 1_000_000,
                expect_loaded: false,
                expected_ns: peer_ns,
            },
            Case {
                name: "caller == BOOT_CPU_ID skips broadcast hint (already clamped own horizon)",
                scope_mask: boot_bit | (1u64 << secondary_cpu),
                cpu_num: BOOT_CPU_ID,
                timer_stop_support: TimerStopSupport::AlwaysOnWakeupTimer,
                armed_hint: now_boot + 1_000_000,
                expect_loaded: false,
                expected_ns: peer_ns,
            },
            Case {
                name: "TimerStopSupport::Unsupported skips broadcast hint",
                scope_mask: boot_bit | (1u64 << secondary_cpu),
                cpu_num: secondary_cpu,
                timer_stop_support: TimerStopSupport::Unsupported,
                armed_hint: now_boot + 1_000_000,
                expect_loaded: false,
                expected_ns: peer_ns,
            },
        ];

        for case in cases {
            let mut loaded = false;
            let actual = clamp_domain_peer_ns_with_broadcast(
                peer_ns,
                case.scope_mask,
                case.cpu_num,
                now_boot,
                case.timer_stop_support,
                || {
                    loaded = true;
                    case.armed_hint
                },
            );
            expect_eq!(loaded, case.expect_loaded, case.name);
            expect_eq!(actual, case.expected_ns, case.name);
        }
    }

    /// Fake always-on wakeup timer backend for deterministic `IdleWakeupBroadcast` tests.
    struct FakeHardwareWakeupTimer {
        available: AtomicBool,
        max_delta_ns: AtomicI64,
        arm_calls: AtomicU32,
        disarm_calls: AtomicU32,
        last_armed: AtomicI64,
    }

    impl FakeHardwareWakeupTimer {
        const fn new(available: bool, max_delta_ns: i64) -> Self {
            Self {
                available: AtomicBool::new(available),
                max_delta_ns: AtomicI64::new(max_delta_ns),
                arm_calls: AtomicU32::new(0),
                disarm_calls: AtomicU32::new(0),
                last_armed: AtomicI64::new(ZX_TIME_INFINITE),
            }
        }
    }

    impl HardwareWakeupTimer for &FakeHardwareWakeupTimer {
        fn arm_deadline(
            &self,
            now: zx_instant_boot_t,
            deadline: zx_instant_boot_t,
        ) -> Option<zx_instant_boot_t> {
            self.arm_calls.fetch_add(1, Ordering::Relaxed);
            if !self.available.load(Ordering::Relaxed) {
                return None;
            }
            let max_delta = self.max_delta_ns.load(Ordering::Relaxed);
            let armed =
                if max_delta > 0 { now.saturating_add(max_delta).min(deadline) } else { deadline };
            self.last_armed.store(armed, Ordering::Relaxed);
            Some(armed)
        }

        fn disarm(&self) {
            self.disarm_calls.fetch_add(1, Ordering::Relaxed);
            self.last_armed.store(ZX_TIME_INFINITE, Ordering::Relaxed);
        }
    }

    /// Verifies `IdleWakeupBroadcast` registration, re-arm, due/unavailable checks, and bounds.
    #[test]
    fn wakeup_broadcast_registration_paths() {
        let hw = FakeHardwareWakeupTimer::new(true, 0);
        stack_pin_init!(let broadcast = IdleWakeupBroadcast::<8, _>::pin_init(&hw));
        let _irq_guard = InterruptDisableGuard::new();

        // Out-of-range CPU is rejected without touching hardware or sampling `now_fn`.
        let mut unexpected_now = false;
        expect_true!(
            broadcast.register_deadline_with_now(8, 2_000, 1_000, || {
                unexpected_now = true;
                1_000
            }) == (WakeupRegistration::Unavailable, false)
        );
        expect_false!(unexpected_now);
        expect_eq!(hw.arm_calls.load(Ordering::Relaxed), 0);

        // `ZX_TIME_INFINITE` succeeds without arming hardware.
        expect_true!(
            broadcast.register_deadline_with_now(0, ZX_TIME_INFINITE, 1_000, || {
                unexpected_now = true;
                1_000
            }) == (WakeupRegistration::Armed, false)
        );
        expect_false!(unexpected_now);
        expect_eq!(hw.arm_calls.load(Ordering::Relaxed), 0);
        expect_eq!(broadcast.active_mask_for_test(), 0);

        // Already-due deadline returns `AlreadyDue` without arming hardware.
        expect_true!(
            broadcast.register_deadline_with_now(1, 1_000, 1_000, || {
                unexpected_now = true;
                1_000
            }) == (WakeupRegistration::AlreadyDue, false)
        );
        expect_true!(
            broadcast.register_deadline_with_now(1, 900, 1_000, || {
                unexpected_now = true;
                1_000
            }) == (WakeupRegistration::AlreadyDue, false)
        );
        expect_false!(unexpected_now);
        expect_eq!(hw.arm_calls.load(Ordering::Relaxed), 0);
        expect_eq!(broadcast.active_mask_for_test(), 0);

        // First future registration on `BOOT_CPU_ID` (`cpu 0`) arms hardware.
        expect_true!(
            broadcast.register_deadline_with_now(0, 5_000, 1_000, || 1_000)
                == (WakeupRegistration::Armed, true)
        );
        expect_eq!(hw.arm_calls.load(Ordering::Relaxed), 1);
        expect_eq!(hw.last_armed.load(Ordering::Relaxed), 5_000);
        expect_eq!(broadcast.active_mask_for_test(), cpu_num_to_mask(0));

        // Later or equal deadline on CPUs 2 and 3 records slots without reprogramming hardware or
        // re-sampling `now_fn`.
        expect_true!(
            broadcast.register_deadline_with_now(2, 5_000, 1_100, || {
                unexpected_now = true;
                1_100
            }) == (WakeupRegistration::Armed, false)
        );
        expect_true!(
            broadcast.register_deadline_with_now(3, 9_000, 1_200, || {
                unexpected_now = true;
                1_200
            }) == (WakeupRegistration::Armed, false)
        );
        expect_false!(unexpected_now);
        expect_eq!(hw.arm_calls.load(Ordering::Relaxed), 1);

        // Earlier deadline on CPU 4 reprograms hardware directly.
        expect_true!(
            broadcast.register_deadline_with_now(4, 3_000, 1_300, || 1_300)
                == (WakeupRegistration::Armed, true)
        );
        expect_eq!(hw.arm_calls.load(Ordering::Relaxed), 2);
        expect_eq!(hw.last_armed.load(Ordering::Relaxed), 3_000);

        // Overwriting an existing finite slot with `ZX_TIME_INFINITE` or an `AlreadyDue` deadline
        // clears that slot and bit without disarming hardware while other CPUs remain active.
        expect_eq!(broadcast.slot_deadline_for_test(2), 5_000);
        expect_true!(
            broadcast.register_deadline_with_now(2, ZX_TIME_INFINITE, 1_400, || 1_400)
                == (WakeupRegistration::Armed, false)
        );
        expect_eq!(broadcast.slot_deadline_for_test(2), ZX_TIME_INFINITE);
        expect_eq!(broadcast.slot_deadline_for_test(3), 9_000);
        expect_true!(
            broadcast.register_deadline_with_now(3, 1_400, 1_400, || 1_400)
                == (WakeupRegistration::AlreadyDue, false)
        );
        expect_eq!(broadcast.slot_deadline_for_test(3), ZX_TIME_INFINITE);
        expect_eq!(broadcast.active_mask_for_test(), cpu_num_to_mask(0) | cpu_num_to_mask(4));
        expect_eq!(hw.arm_calls.load(Ordering::Relaxed), 2);
        expect_eq!(hw.disarm_calls.load(Ordering::Relaxed), 0);

        // If `now_fn` advances past `deadline` before arming, clear any prior slot and return
        // `AlreadyDue`.
        expect_true!(
            broadcast.register_deadline_with_now(5, 6_000, 1_450, || 1_450)
                == (WakeupRegistration::Armed, false)
        );
        expect_eq!(broadcast.slot_deadline_for_test(5), 6_000);
        let res = broadcast.register_deadline_with_now(5, 2_000, 1_500, || 2_000);
        expect_true!(res == (WakeupRegistration::AlreadyDue, false));
        expect_eq!(hw.arm_calls.load(Ordering::Relaxed), 2);
        expect_eq!(broadcast.slot_deadline_for_test(5), ZX_TIME_INFINITE);
        expect_eq!(broadcast.active_mask_for_test(), cpu_num_to_mask(0) | cpu_num_to_mask(4));

        // Clamped arming passes the fresh post-lock `now_fn()` timestamp (700, not stale pre-lock
        // `now_boot` 500) to `arm_deadline`, preserves the unclamped CPU deadline, and records the
        // clamped hardware deadline in `armed_deadline_hint`.
        let clamped_hw = FakeHardwareWakeupTimer::new(true, 1_000);
        stack_pin_init!(let clamped_broadcast = IdleWakeupBroadcast::<8, _>::pin_init(&clamped_hw));
        expect_true!(
            clamped_broadcast.register_deadline_with_now(1, 10_000, 500, || 700)
                == (WakeupRegistration::Armed, true)
        );
        expect_eq!(clamped_hw.last_armed.load(Ordering::Relaxed), 1_700);
        expect_eq!(clamped_broadcast.armed_deadline_hint(), 1_700);
        expect_eq!(clamped_broadcast.slot_deadline_for_test(1), 10_000);

        // Overwriting the sole active slot with `ZX_TIME_INFINITE` disarms hardware immediately.
        expect_true!(
            clamped_broadcast.register_deadline_with_now(1, ZX_TIME_INFINITE, 600, || 600)
                == (WakeupRegistration::Armed, false)
        );
        expect_eq!(clamped_hw.disarm_calls.load(Ordering::Relaxed), 1);
        expect_eq!(clamped_broadcast.armed_deadline_hint(), ZX_TIME_INFINITE);
        expect_eq!(clamped_broadcast.active_mask_for_test(), 0);

        // Exercise `is_armed_for_only_boot_cpu` across disarmed, boot-CPU-armed, and
        // secondary-CPU-armed states for both single-CPU and SMP online masks.
        #[cfg(debug_assertions)]
        {
            let boot_only = cpu_num_to_mask(BOOT_CPU_ID);
            let smp_online = boot_only | cpu_num_to_mask(1);
            let mut online_mask_calls = 0usize;
            expect_false!(clamped_broadcast.is_armed_for_only_boot_cpu(|| {
                online_mask_calls += 1;
                boot_only
            }));
            expect_eq!(online_mask_calls, 0);
            expect_false!(clamped_broadcast.is_armed_for_only_boot_cpu(|| smp_online));
            expect_true!(
                clamped_broadcast.register_deadline_with_now(BOOT_CPU_ID, 2_000, 700, || 700)
                    == (WakeupRegistration::Armed, true)
            );
            expect_true!(clamped_broadcast.is_armed_for_only_boot_cpu(|| {
                online_mask_calls += 1;
                smp_online
            }));
            expect_eq!(online_mask_calls, 0);
            expect_true!(clamped_broadcast.is_armed_for_only_boot_cpu(|| boot_only));
            clamped_broadcast.clear_deadline(BOOT_CPU_ID);
            expect_false!(clamped_broadcast.is_armed_for_only_boot_cpu(|| boot_only));
            expect_true!(
                clamped_broadcast.register_deadline_with_now(1, 2_000, 700, || 700)
                    == (WakeupRegistration::Armed, true)
            );
            expect_false!(clamped_broadcast.is_armed_for_only_boot_cpu(|| {
                online_mask_calls += 1;
                smp_online
            }));
            expect_eq!(online_mask_calls, 1);
            expect_true!(clamped_broadcast.is_armed_for_only_boot_cpu(|| boot_only));
            clamped_broadcast.clear_deadline(1);
            expect_false!(clamped_broadcast.is_armed_for_only_boot_cpu(|| boot_only));
        }

        // Unavailable hardware attempts arming once, clears any prior slot, preserves the prior
        // armed hint, and returns `Unavailable`.
        expect_true!(
            broadcast.register_deadline_with_now(6, 7_000, 1_450, || 1_450)
                == (WakeupRegistration::Armed, false)
        );
        expect_eq!(broadcast.slot_deadline_for_test(6), 7_000);
        let arms_before_unavail = hw.arm_calls.load(Ordering::Relaxed);
        hw.available.store(false, Ordering::Relaxed);
        expect_true!(
            broadcast.register_deadline_with_now(6, 2_500, 1_500, || 1_500)
                == (WakeupRegistration::Unavailable, false)
        );
        expect_eq!(hw.arm_calls.load(Ordering::Relaxed), arms_before_unavail + 1);
        expect_eq!(broadcast.slot_deadline_for_test(6), ZX_TIME_INFINITE);
        expect_eq!(broadcast.active_mask_for_test(), cpu_num_to_mask(0) | cpu_num_to_mask(4));
        expect_eq!(broadcast.armed_deadline_hint(), 3_000);
    }

    /// Verifies `IdleWakeupBroadcast` IRQ dispatch, boot+secondary wakes, and clamped re-arms.
    #[test]
    fn wakeup_broadcast_irq_dispatch_and_clamped_rearm() {
        // Simulate a hardware timer clamped to at most 10_000 ns per oneshot arm.
        let hw = FakeHardwareWakeupTimer::new(true, 10_000);
        stack_pin_init!(let broadcast = IdleWakeupBroadcast::<8, _>::pin_init(&hw));
        let _irq_guard = InterruptDisableGuard::new();

        // CPU 0 (`BOOT_CPU_ID`) at 2_500 (strictly past when IRQ arrives at 3_000), CPU 3 at
        // 25_000, CPU 4 at 3_000 (expired after a future slot), and CPU 5 at 24_000 (earlier than
        // lower-numbered CPU 3 so ascending bit-scan order exercises `d < earliest_future`).
        expect_true!(
            broadcast.register_deadline_with_now(0, 2_500, 1_000, || 1_000)
                == (WakeupRegistration::Armed, true)
        );
        expect_true!(
            broadcast.register_deadline_with_now(3, 25_000, 1_000, || 1_000)
                == (WakeupRegistration::Armed, false)
        );
        expect_true!(
            broadcast.register_deadline_with_now(4, 3_000, 1_000, || 1_000)
                == (WakeupRegistration::Armed, false)
        );
        expect_true!(
            broadcast.register_deadline_with_now(5, 24_000, 1_000, || 1_000)
                == (WakeupRegistration::Armed, false)
        );

        // IRQ fires at `now = 3_000`: wakes CPUs 0 (`deadline < now`) and 4 (`deadline == now`),
        // re-arms clamped to `3_000 + 10_000` toward CPU 5's earlier 24_000 deadline without
        // calling `hw.disarm()`.
        let (mask1, rearmed1) = broadcast.handle_irq_with_now(|| 3_000);
        expect_eq!(mask1, cpu_num_to_mask(0) | cpu_num_to_mask(4));
        expect_eq!(broadcast_ipi_mask(mask1, cpu_mask_t::MAX), cpu_num_to_mask(4));
        expect_true!(rearmed1);
        expect_eq!(hw.disarm_calls.load(Ordering::Relaxed), 0);
        expect_eq!(hw.last_armed.load(Ordering::Relaxed), 13_000);
        expect_eq!(broadcast.armed_deadline_hint(), 13_000);
        // A later registration while re-armed must take the fast path
        // (`state.armed_deadline == 13_000`).
        expect_true!(
            broadcast.register_deadline_with_now(1, 20_000, 3_100, || 3_100)
                == (WakeupRegistration::Armed, false)
        );
        expect_eq!(hw.last_armed.load(Ordering::Relaxed), 13_000);
        broadcast.clear_deadline(1);
        expect_eq!(broadcast.slot_deadline_for_test(0), ZX_TIME_INFINITE);
        expect_eq!(broadcast.slot_deadline_for_test(4), ZX_TIME_INFINITE);
        expect_eq!(broadcast.slot_deadline_for_test(3), 25_000);
        expect_eq!(broadcast.slot_deadline_for_test(5), 24_000);
        expect_eq!(broadcast.active_mask_for_test(), cpu_num_to_mask(3) | cpu_num_to_mask(5));

        // Intermediate clamped IRQ at `now = 13_000`: wakes 0 CPUs, re-arms to `13_000 + 10_000`
        // without calling `hw.disarm()`.
        let (mask2, rearmed2) = broadcast.handle_irq_with_now(|| 13_000);
        expect_eq!(mask2, 0);
        expect_true!(rearmed2);
        expect_eq!(hw.disarm_calls.load(Ordering::Relaxed), 0);
        expect_eq!(hw.last_armed.load(Ordering::Relaxed), 23_000);
        expect_eq!(broadcast.armed_deadline_hint(), 23_000);

        // Second intermediate clamped IRQ at `now = 23_000`: wakes 0 CPUs, re-arms to CPU 5's
        // exact 24_000 (not CPU 3's 25_000) without calling `hw.disarm()`.
        let (mask3, rearmed3) = broadcast.handle_irq_with_now(|| 23_000);
        expect_eq!(mask3, 0);
        expect_true!(rearmed3);
        expect_eq!(hw.disarm_calls.load(Ordering::Relaxed), 0);
        expect_eq!(hw.last_armed.load(Ordering::Relaxed), 24_000);
        expect_eq!(broadcast.armed_deadline_hint(), 24_000);

        // At `now = 24_000`: wakes CPU 5 and re-arms for CPU 3 at 25_000 without disarming.
        let (mask4, rearmed4) = broadcast.handle_irq_with_now(|| 24_000);
        expect_eq!(mask4, cpu_num_to_mask(5));
        expect_true!(rearmed4);
        expect_eq!(hw.disarm_calls.load(Ordering::Relaxed), 0);
        expect_eq!(hw.last_armed.load(Ordering::Relaxed), 25_000);
        expect_eq!(broadcast.armed_deadline_hint(), 25_000);

        // Final IRQ at `now = 25_000`: wakes CPU 3 and disarms hardware on the non-rearmed path.
        let (mask5, rearmed5) = broadcast.handle_irq_with_now(|| 25_000);
        expect_eq!(mask5, cpu_num_to_mask(3));
        expect_false!(rearmed5);
        expect_eq!(hw.disarm_calls.load(Ordering::Relaxed), 1);
        expect_eq!(hw.last_armed.load(Ordering::Relaxed), ZX_TIME_INFINITE);
        expect_eq!(broadcast.armed_deadline_hint(), ZX_TIME_INFINITE);
        expect_eq!(broadcast.active_mask_for_test(), 0);

        // If hardware re-arm fails (`None`) while future sleepers remain, `handle_irq_with_now`
        // disarms hardware, clears their slots, and wakes them fail-safely so no CPU is stranded.
        expect_true!(
            broadcast.register_deadline_with_now(2, 30_000, 26_000, || 26_000)
                == (WakeupRegistration::Armed, true)
        );
        expect_true!(
            broadcast.register_deadline_with_now(4, 35_000, 26_000, || 26_000)
                == (WakeupRegistration::Armed, false)
        );
        expect_true!(
            broadcast.register_deadline_with_now(6, 40_000, 26_000, || 26_000)
                == (WakeupRegistration::Armed, false)
        );
        let arms_before_fail = hw.arm_calls.load(Ordering::Relaxed);
        let disarms_before_fail = hw.disarm_calls.load(Ordering::Relaxed);
        hw.available.store(false, Ordering::Relaxed);
        let (mask_fail, rearmed_fail) = broadcast.handle_irq_with_now(|| 30_000);
        expect_eq!(hw.arm_calls.load(Ordering::Relaxed), arms_before_fail + 1);
        expect_eq!(hw.disarm_calls.load(Ordering::Relaxed), disarms_before_fail + 1);
        expect_eq!(mask_fail, cpu_num_to_mask(2) | cpu_num_to_mask(4) | cpu_num_to_mask(6));
        expect_false!(rearmed_fail);
        expect_eq!(broadcast.slot_deadline_for_test(2), ZX_TIME_INFINITE);
        expect_eq!(broadcast.slot_deadline_for_test(4), ZX_TIME_INFINITE);
        expect_eq!(broadcast.slot_deadline_for_test(6), ZX_TIME_INFINITE);
        expect_eq!(broadcast.active_mask_for_test(), 0);
        expect_eq!(broadcast.armed_deadline_hint(), ZX_TIME_INFINITE);

        // Exercise the full-width `N == cpu_mask_t::BITS as usize` (32-CPU) `VALID_MASK` without
        // shift overflow (`1u32 << 32`), verifying both bit 0 and bit 31 are scanned.
        let hw32 = FakeHardwareWakeupTimer::new(true, 0);
        stack_pin_init!(let broadcast32 = IdleWakeupBroadcast::<32, _>::pin_init(&hw32));
        expect_true!(
            broadcast32.register_deadline_with_now(0, 1_000, 500, || 500)
                == (WakeupRegistration::Armed, true)
        );
        expect_true!(
            broadcast32.register_deadline_with_now(31, 2_000, 500, || 500)
                == (WakeupRegistration::Armed, false)
        );
        let (mask32, rearmed32) = broadcast32.handle_irq_with_now(|| 1_000);
        expect_eq!(mask32, cpu_num_to_mask(0));
        expect_true!(rearmed32);
        expect_eq!(hw32.disarm_calls.load(Ordering::Relaxed), 0);
        expect_eq!(hw32.last_armed.load(Ordering::Relaxed), 2_000);
        let (mask32_hi, rearmed32_hi) = broadcast32.handle_irq_with_now(|| 2_000);
        expect_eq!(mask32_hi, 1u32 << 31);
        expect_false!(rearmed32_hi);
        expect_eq!(hw32.disarm_calls.load(Ordering::Relaxed), 1);
        expect_eq!(broadcast32.active_mask_for_test(), 0);
    }

    /// Verifies `broadcast_ipi_mask`, `broadcast_entry_action`, and broadcast horizon clamping.
    #[test]
    fn wakeup_broadcast_pure_helpers() {
        let online_0_3 = cpu_num_to_mask(BOOT_CPU_ID) | cpu_num_to_mask(3);
        expect_eq!(broadcast_ipi_mask(cpu_num_to_mask(BOOT_CPU_ID), online_0_3), 0);
        expect_eq!(
            broadcast_ipi_mask(cpu_num_to_mask(BOOT_CPU_ID) | cpu_num_to_mask(3), online_0_3),
            cpu_num_to_mask(3)
        );
        // Offline secondary CPUs (e.g., CPU 2 not in `online_mask`) are filtered out.
        expect_eq!(
            broadcast_ipi_mask(
                cpu_num_to_mask(BOOT_CPU_ID) | cpu_num_to_mask(2) | cpu_num_to_mask(3),
                online_0_3
            ),
            cpu_num_to_mask(3)
        );
        expect_eq!(broadcast_ipi_mask(cpu_num_to_mask(2), online_0_3), 0);

        for (registration, preempts_pending, expected) in [
            (WakeupRegistration::Armed, false, BroadcastEntryAction::EnterDeepIdle),
            (
                WakeupRegistration::Armed,
                true,
                BroadcastEntryAction::ReturnEarly { clear_deadline: true },
            ),
            (
                WakeupRegistration::AlreadyDue,
                false,
                BroadcastEntryAction::ReturnEarly { clear_deadline: false },
            ),
            (
                WakeupRegistration::AlreadyDue,
                true,
                BroadcastEntryAction::ReturnEarly { clear_deadline: false },
            ),
            (WakeupRegistration::Unavailable, false, BroadcastEntryAction::ShallowIdle),
            (WakeupRegistration::Unavailable, true, BroadcastEntryAction::ShallowIdle),
        ] {
            expect_true!(broadcast_entry_action(registration, preempts_pending) == expected);
        }

        expect_eq!(
            clamp_horizon_with_broadcast_hint(1_000_000, 10_000, ZX_TIME_INFINITE),
            1_000_000
        );
        expect_eq!(clamp_horizon_with_broadcast_hint(1_000_000, 10_000, 10_300), 300);
        expect_eq!(clamp_horizon_with_broadcast_hint(1_000_000, 10_000, 9_500), 0);
        expect_eq!(clamp_horizon_with_broadcast_hint(200, 10_000, 10_300), 200);
    }

    /// Verifies eager hardware disarm when `clear_deadline` clears the last active sleeper.
    #[test]
    fn wakeup_broadcast_clear_and_eager_disarm() {
        let hw = FakeHardwareWakeupTimer::new(true, 0);
        stack_pin_init!(let broadcast = IdleWakeupBroadcast::<8, _>::pin_init(&hw));
        let _irq_guard = InterruptDisableGuard::new();

        expect_true!(
            broadcast.register_deadline_with_now(1, 5_000, 1_000, || 1_000)
                == (WakeupRegistration::Armed, true)
        );
        expect_true!(
            broadcast.register_deadline_with_now(2, 8_000, 1_000, || 1_000)
                == (WakeupRegistration::Armed, false)
        );
        expect_eq!(hw.disarm_calls.load(Ordering::Relaxed), 0);
        expect_eq!(broadcast.active_mask_for_test(), cpu_num_to_mask(1) | cpu_num_to_mask(2));

        // Clearing CPU 1 while CPU 2 remains active keeps hardware armed and preserves the hint.
        broadcast.clear_deadline(1);
        expect_eq!(hw.disarm_calls.load(Ordering::Relaxed), 0);
        expect_eq!(broadcast.slot_deadline_for_test(1), ZX_TIME_INFINITE);
        expect_eq!(broadcast.active_mask_for_test(), cpu_num_to_mask(2));
        expect_eq!(broadcast.armed_deadline_hint(), 5_000);

        // Clearing CPU 2 empties `active_mask`, immediately disarming hardware and clearing hint.
        broadcast.clear_deadline(2);
        expect_eq!(hw.disarm_calls.load(Ordering::Relaxed), 1);
        expect_eq!(hw.last_armed.load(Ordering::Relaxed), ZX_TIME_INFINITE);
        expect_eq!(broadcast.slot_deadline_for_test(2), ZX_TIME_INFINITE);
        expect_eq!(broadcast.active_mask_for_test(), 0);
        expect_eq!(broadcast.armed_deadline_hint(), ZX_TIME_INFINITE);

        // Repeated or out-of-range `clear_deadline` calls when already disarmed are no-ops.
        broadcast.clear_deadline(2);
        broadcast.clear_deadline(99);
        expect_eq!(hw.disarm_calls.load(Ordering::Relaxed), 1);

        // A spurious IRQ arriving after eager disarm wakes 0 CPUs and does not re-arm hardware.
        let (mask, rearmed) = broadcast.handle_irq_with_now(|| 6_000);
        expect_eq!(mask, 0);
        expect_false!(rearmed);
        expect_eq!(hw.disarm_calls.load(Ordering::Relaxed), 2);
        expect_eq!(hw.last_armed.load(Ordering::Relaxed), ZX_TIME_INFINITE);
        expect_eq!(broadcast.armed_deadline_hint(), ZX_TIME_INFINITE);
    }

    /// Verifies `idle_horizon_and_planned_wakeup` clamping and lazy reads across CPU/mode cases.
    #[test]
    fn idle_horizon_and_planned_wakeup_cases() {
        const NOW: zx_instant_boot_t = 10_000;
        struct Case {
            name: &'static str,
            cpu_num: cpu_num_t,
            support: TimerStopSupport,
            local_rem: zx_duration_mono_t,
            local_boot: zx_instant_boot_t,
            hint: zx_instant_boot_t,
            exp_rem: zx_duration_mono_t,
            exp_boot: zx_instant_boot_t,
            exp_hint_read: bool,
        }
        let cases = [
            Case {
                name: "non-boot CPU skips hint read even with earlier armed hint",
                cpu_num: 1,
                support: TimerStopSupport::AlwaysOnWakeupTimer,
                local_rem: 5_000,
                local_boot: 15_000,
                hint: 10_300,
                exp_rem: 5_000,
                exp_boot: 15_000,
                exp_hint_read: false,
            },
            Case {
                name: "boot CPU without always-on wakeup timer skips hint read",
                cpu_num: BOOT_CPU_ID,
                support: TimerStopSupport::Unsupported,
                local_rem: 5_000,
                local_boot: 15_000,
                hint: 10_300,
                exp_rem: 5_000,
                exp_boot: 15_000,
                exp_hint_read: false,
            },
            Case {
                name: "boot CPU with infinite armed hint loads hint and preserves local horizon",
                cpu_num: BOOT_CPU_ID,
                support: TimerStopSupport::AlwaysOnWakeupTimer,
                local_rem: 5_000,
                local_boot: 15_000,
                hint: ZX_TIME_INFINITE,
                exp_rem: 5_000,
                exp_boot: 15_000,
                exp_hint_read: true,
            },
            Case {
                name: "earlier armed hint clamps both horizon and planned wakeup",
                cpu_num: BOOT_CPU_ID,
                support: TimerStopSupport::AlwaysOnWakeupTimer,
                local_rem: 5_000,
                local_boot: 15_000,
                hint: 10_300,
                exp_rem: 300,
                exp_boot: 10_300,
                exp_hint_read: true,
            },
            Case {
                name: "later armed hint preserves local horizon and planned wakeup",
                cpu_num: BOOT_CPU_ID,
                support: TimerStopSupport::AlwaysOnWakeupTimer,
                local_rem: 200,
                local_boot: 10_200,
                hint: 10_300,
                exp_rem: 200,
                exp_boot: 10_200,
                exp_hint_read: true,
            },
            Case {
                name: "infinite local deadline with finite hint adopts hint for both outputs",
                cpu_num: BOOT_CPU_ID,
                support: TimerStopSupport::AlwaysOnWakeupTimer,
                local_rem: ZX_TIME_INFINITE,
                local_boot: ZX_TIME_INFINITE,
                hint: 10_800,
                exp_rem: 800,
                exp_boot: 10_800,
                exp_hint_read: true,
            },
            Case {
                name: "overdue armed hint clamps horizon to 0 and publishes overdue deadline",
                cpu_num: BOOT_CPU_ID,
                support: TimerStopSupport::AlwaysOnWakeupTimer,
                local_rem: 5_000,
                local_boot: 15_000,
                hint: 9_500,
                exp_rem: 0,
                exp_boot: 9_500,
                exp_hint_read: true,
            },
        ];

        for case in cases {
            let mut hint_read = false;
            let (rem, boot) = idle_horizon_and_planned_wakeup(
                case.cpu_num,
                case.support,
                case.local_rem,
                case.local_boot,
                NOW,
                || {
                    hint_read = true;
                    case.hint
                },
            );
            expect_eq!(rem, case.exp_rem, case.name);
            expect_eq!(boot, case.exp_boot, case.name);
            expect_eq!(hint_read, case.exp_hint_read, case.name);
        }
    }
}
