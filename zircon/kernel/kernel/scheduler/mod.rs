// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::owned_wait_queue::ThreadUnblockList;
use super::percpu::PerCpu;
use super::relaxed_atomic::{RelaxedAtomicI64, RelaxedAtomicU8, RelaxedAtomicU64};
use super::scheduler_state::{HIGHEST_PRIORITY, IDLE_PRIORITY, ThreadStateKind as ThreadState};
use super::stats::CpuStats;
use super::thread::{SaveStateList, Thread, ThreadName, ThreadPtr, UnblockList};
use super::types::{
    AtomicCpuMask, INVALID_CPU, SMP_MAX_CPUS, cpu_mask_t as CpuMask, cpu_num_t as CpuNum,
    cpu_num_to_mask, is_valid_cpu_num,
};
use super::wait_queue::WaitQueueBase;
use crate::arch_rs::ints_disabled;
use crate::counters::define_kcounter;
use crate::kconcurrent::{
    ChainLock, ChainLockGuard, ChainLockProof, ChainLockTransaction, ChainLockTransactionToken,
    IRQ_SAVE_OPTION, assert_transaction_active, clt_tag, single_chain_lock_guard,
};
use crate::kernel::align::CpuAligned;
use crate::ktrace;
use crate::ktrace::OptionalKTraceScope;
use crate::platform_rs::power::{
    platform_is_idle_state_supported, platform_on_idle_states_updated,
};
use crate::power_management::{
    ControlInterface, IdleWakeupPredictor, MAX_IDLE_SELECTION_CANDIDATES, PowerState,
    SelectedIdleStates, TimerStopSupport, compute_idle_energy_nj, has_selectable_idle_state_where,
    select_idle_state_where, shallow_idle_duration_ns,
};
use core::mem::MaybeUninit;
use core::pin::Pin;
use core::ptr::null_mut;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU16, Ordering};
use ffl::{FastFixed, Fixed};
use zx_types::{ZX_KOID_INVALID, zx_duration_mono_t};

/// Copies the thread's name into a stack-allocated buffer using byte-wise
/// relaxed atomic loads so that concurrent calls to `Thread::set_name` (which
/// does not synchronize with scheduler locks) cannot cause a data race or
/// out-of-bounds read.
///
/// # Safety
/// `thread` must be null or point to a valid `Thread`.
#[inline]
unsafe fn thread_name(thread: *const Thread) -> ThreadName {
    if thread.is_null() {
        core::hint::cold_path();
        ThreadName::EMPTY
    } else {
        // SAFETY: `thread` is non-null and valid per the caller's contract.
        unsafe { Thread::name_copy_ptr(thread) }
    }
}

/// Per-CPU deep (`index > 0`) idle duration and pre-computed steady-state idle energy accumulated
/// lock-free in [`Scheduler::complete_deep_idle`] and drained together under `queue_lock_` in
/// [`Scheduler::take_processor_idle_accounting`].
///
/// Kept outside `RustSchedulerState` so the cross-language FFI layout remains invariant and
/// cache-line aligned (`MAX_CACHE_LINE`) so CPUs do not false-share. `Relaxed` suffices because
/// both fields are written only on the owning CPU's idle/power thread with interrupts disabled
/// and drained under `queue_lock_` either on the owning CPU in `reschedule_common` (with
/// interrupts disabled), remotely by PI updates in `pi.rs` (which only target a running non-idle
/// thread, so the owning CPU's idle/power thread is never concurrently in `complete_deep_idle`),
/// or while offline in `reset_processor_idle_time`.
struct DeepIdleAccounting {
    time_ns: RelaxedAtomicI64,
    energy_nj: RelaxedAtomicU64,
}

impl DeepIdleAccounting {
    const fn new() -> Self {
        Self { time_ns: RelaxedAtomicI64::new(0), energy_nj: RelaxedAtomicU64::new(0) }
    }
}

static DEEP_IDLE_ACCOUNTING: [CpuAligned<DeepIdleAccounting>; SMP_MAX_CPUS] =
    [const { CpuAligned::new(DeepIdleAccounting::new()) }; SMP_MAX_CPUS];

const SELECTABLE_DEEP_IDLE_UNSUPPORTED_BIT: u8 = 1 << 0;
const SELECTABLE_DEEP_IDLE_ALWAYS_ON_BIT: u8 = 1 << 1;

/// Per-CPU bitmask caching whether this processor's registered
/// [`crate::power_management::PowerDomain`] exposes at least one platform-supported deep idle
/// state under [`TimerStopSupport::Unsupported`] and/or
/// [`TimerStopSupport::AlwaysOnWakeupTimer`].
///
/// Updated under this scheduler's `queue_lock_` whenever the power domain set changes (see
/// `Scheduler::on_power_domain_set_updated`) and self-healed one-way under the same `queue_lock_`
/// in [`Scheduler::select_idle_power_state`] whenever platform filtering leaves no supported
/// state, allowing the idle loop fast path to skip `queue_lock_` without polling platform state
/// when no deep idle state is selectable. Because a cleared bit skips `select_idle_power_state`
/// until the next domain-set update, this cache assumes platform support is monotonically
/// non-increasing between domain-set updates (true today; for example, on arm64
/// `DISABLED_PSCI_STATES` is append-only and `DAP_CONFIGURED` is write-once); any future platform
/// whose support predicate can transition back to supported must expose and call a refresh helper
/// (or update the domain set). `Relaxed` suffices because this is a fast-path hint;
/// [`Scheduler::select_idle_power_state`] still validates against the authoritative
/// [`crate::power_management::PowerDomain`] and platform support predicate under `queue_lock_`.
static SELECTABLE_DEEP_IDLE_FLAGS: [CpuAligned<RelaxedAtomicU8>; SMP_MAX_CPUS] =
    [const { CpuAligned::new(RelaxedAtomicU8::new(0)) }; SMP_MAX_CPUS];

/// Resolved deep idle candidate chain together with each candidate's steady-state idle power in
/// nanowatts latched under `queue_lock_` at selection time, so deep-idle energy accounting at
/// wakeup uses the energy model that was actually entered even if the power domain set is swapped
/// mid-idle.
#[derive(Copy, Clone, Debug)]
pub(super) struct SelectedIdleCandidates {
    pub(super) states: SelectedIdleStates,
    power_nw: [u64; MAX_IDLE_SELECTION_CANDIDATES],
}

impl SelectedIdleCandidates {
    /// Returns the steady-state power consumption in nanowatts latched at selection time for the
    /// candidate with `EnergyModel::idle_states` index `state_index`, or `None` if `state_index`
    /// is `0` or not present in `self.states`.
    #[inline]
    pub(super) fn power_nw_for_state(&self, state_index: u8) -> Option<u64> {
        if state_index == 0 {
            return None;
        }
        self.states
            .as_slice()
            .iter()
            .position(|state| state.state_index() == state_index)
            .map(|candidate_index| self.power_nw[candidate_index])
    }
}

/// Returns shallow (`index 0`) idle energy in nanojoules for an accounting interval after
/// subtracting the portion already accumulated by [`Scheduler::complete_deep_idle`] and drained
/// alongside it in `Scheduler::update_estimated_energy_consumption`.
#[inline]
fn shallow_idle_energy_nj(idle_ns: i64, deep_idle_ns: i64, shallow_power_nw: u64) -> u64 {
    let shallow_ns = shallow_idle_duration_ns(idle_ns, deep_idle_ns);
    if shallow_ns > 0 { compute_idle_energy_nj(shallow_power_nw, shallow_ns) } else { 0 }
}

// Counts the number of times a thread's effective profile or affinity changed
// while transitioning from READY to RUNNING.
define_kcounter!(COUNTER_UPDATE_IN_TRANSITION, "scheduler.update_in_transition", Sum);

// Counts the number of times we had to run FindTargetCpu again because our
// selected Target became in-active after we chose it.
define_kcounter!(COUNTER_FIND_TARGET_CPU_RETRIES, "scheduler.find_target_cpu.retries", Sum);

// Counts the number of times the fair timeline was snapped forward to make a
// fair thread eligible to run.
define_kcounter!(COUNTER_FAIR_TIMELINE_SNAP_COUNT, "scheduler.fair-timeline-snap.count", Sum);

// Counts the amount of variable time the fair timeline was snapped forward to
// make a fair thread eligible to run.
define_kcounter!(COUNTER_FAIR_TIMELINE_SNAP_TIME, "scheduler.fair-timeline-snap.time", Sum);

ktrace::declare_interned_string!(PLACEMENT_INSERTION, "Insertion");
ktrace::declare_interned_string!(PLACEMENT_ADJUSTMENT, "Adjustment");
ktrace::declare_interned_string!(PLACEMENT_PREEMPTION, "Preemption");
ktrace::declare_interned_string!(PLACEMENT_MIGRATION, "Migration");
ktrace::declare_interned_string!(PLACEMENT_ASSOCIATION, "Association");

ktrace::declare_interned_string!(PREEMPT_IRQ, "irq");
ktrace::declare_interned_string!(PREEMPT_FLUSH_PENDING, "flush-pending");
ktrace::declare_interned_string!(PREEMPT_RESCHEDULE, "reschedule");

const SCHEDULER_TRACING_LEVEL: u32 = if cfg!(scheduler_tracing_level = "1") {
    1
} else if cfg!(scheduler_tracing_level = "2") {
    2
} else if cfg!(scheduler_tracing_level = "3") {
    3
} else if cfg!(scheduler_tracing_level = "4") {
    4
} else if cfg!(scheduler_tracing_level = "5") {
    5
} else if cfg!(scheduler_tracing_level = "6") {
    6
} else {
    0
};

const SCHEDULER_QUEUE_TRACING_ENABLED: bool = cfg!(scheduler_queue_tracing_enabled);

const LOCAL_KTRACE_LEVEL: u32 = if SCHEDULER_TRACING_LEVEL == 0 && SCHEDULER_QUEUE_TRACING_ENABLED {
    1 // LEVEL_COMMON
} else {
    SCHEDULER_TRACING_LEVEL
};

macro_rules! level_val {
    (STANDARD) => {
        0
    };
    (COMMON) => {
        1
    };
    (BANDWIDTH) => {
        2
    };
    (QUEUE) => {
        3
    };
    (FLOW) => {
        4
    };
    (COUNTER) => {
        5
    };
    (DETAILED) => {
        6
    };
}

macro_rules! local_ktrace_level_enabled {
    ($level:ident) => {
        LOCAL_KTRACE_LEVEL >= level_val!($level)
    };
}

macro_rules! local_ktrace_instant {
    ($level:ident, $label:tt $(, $key:tt => $val:expr)* $(,)?) => {
        if local_ktrace_level_enabled!($level) {
            ktrace::cpu_instant!("kernel:sched", $label $(, $key => $val)*);
        }
    };
}

macro_rules! local_ktrace_begin_scope {
    ($level:ident, $label:tt $(, $key:tt => $val:expr)* $(,)?) => {
        ktrace::cpu_begin_scope_cond!(
            local_ktrace_level_enabled!($level),
            "kernel:sched",
            $label
            $(, $key => $val)*
        )
    };
}

macro_rules! local_ktrace_flow_begin {
    ($level:ident, $label:tt, $flow_id:expr $(, $key:tt => $val:expr)* $(,)?) => {
        if local_ktrace_level_enabled!($level) {
            ktrace::cpu_flow_begin!("kernel:sched", $label, $flow_id $(, $key => $val)*);
        }
    };
}

macro_rules! local_ktrace_flow_step {
    ($level:ident, $label:tt, $flow_id:expr $(, $key:tt => $val:expr)* $(,)?) => {
        if local_ktrace_level_enabled!($level) {
            ktrace::cpu_flow_step!("kernel:sched", $label, $flow_id $(, $key => $val)*);
        }
    };
}

macro_rules! local_ktrace_flow_end {
    ($level:ident, $label:tt, $flow_id:expr $(, $key:tt => $val:expr)* $(,)?) => {
        if local_ktrace_level_enabled!($level) {
            ktrace::cpu_flow_end!("kernel:sched", $label, $flow_id $(, $key => $val)*);
        }
    };
}

macro_rules! local_ktrace_counter {
    ($level:ident, $label:tt, $counter_id:expr $(, $key:tt => $val:expr)* $(,)?) => {
        if local_ktrace_level_enabled!($level) {
            ktrace::cpu_counter!("kernel:sched", $label, $counter_id $(, $key => $val)*);
        }
    };
}

macro_rules! local_ktrace_counter_timestamp {
    (
        $level:ident,
        $label:tt,
        $timestamp:expr,
        $counter_id:expr
        $(, $key:tt => $val:expr)* $(,)?
    ) => {
        if local_ktrace_level_enabled!($level) {
            ktrace::cpu_counter_timestamp!(
                "kernel:sched",
                $label,
                $timestamp,
                $counter_id
                $(, $key => $val)*
            );
        }
    };
}

mod bandwidth_reservation;
mod diagnostics;
mod fair_starvation;
mod pi;
mod placement;
mod power;
mod profile;
mod reschedule;
mod run_queue;
pub use bandwidth_reservation::BandwidthReservationCache;
pub use diagnostics::{TryDumpResult, get_projected_cpu_stats};
pub use fair_starvation::{FairStarvationReport, fair_starvation_init};
pub use pi::{
    PiNode, PiNodeRef, PiTarget, join_node_to_pi_graph, split_node_from_pi_graph,
    thread_base_profile_changed, upstream_thread_base_profile_changed,
};
pub use power::{DownHoldPreemptTimerAction, PowerLevelControlState, update_power_level};
pub(crate) use profile::ProfileUpdate;
pub use profile::{
    AffinityType, BaseProfile, EffectiveProfile, InheritedProfileValues, K_MIN_FAIR_WEIGHT,
    QueueDisposition, SchedDeadlineParams, SchedDiscipline, SchedulerQueueState, SchedulerState,
    ThreadProfile, WaitQueueInheritedSchedulerState,
};
use reschedule::RescheduleTimeslice;
pub(crate) use reschedule::trampoline_lock_handoff;
pub use run_queue::{RunQueue, find_earliest_eligible_thread};

#[cfg(ktest)]
mod tests;

/// Fixed-point task weight.
///
/// The 10-bit fractional component accommodates the exponential curve defining
/// the priority-to-weight relation:
///
///      Weight = 1.1^(Priority - 31)
///
/// This yields roughly a 4-5% bandwidth difference between adjacent priorities.
///
/// Weights should not be negative, however, the value is signed for consistency
/// with `zx_instant_mono_t` (`SchedTime`) and `zx_duration_mono_t` (`SchedDuration`),
/// which are the primary types used in conjunction with `SchedWeight`. This is to
/// make it less likely that expressions involving weights are accidentally
/// promoted to unsigned.
pub type SchedWeight = FastFixed<i64, 10>;

/// Fixed-point utilization factor. Represents the ratio between capacity and
/// period or capacity and relative deadline, depending on which type of
/// utilization is being evaluated.
///
/// The 31-bit fractional component represents the utilization with a precision
/// of ~0.5ns.
pub type SchedUtilization = FastFixed<i64, 31>;

/// Fixed-point types wrapping time and duration types to make time expressions
/// cleaner in the scheduler code.
pub type SchedDuration = FastFixed<zx_types::zx_duration_mono_t, 0>;
pub type SchedTime = FastFixed<zx_types::zx_instant_mono_t, 0>;

/// A smaller duration type that can represent up to ~2.15 seconds. This is
/// longer than any useful deadline scheduling period.
// TODO(eieio): Use this type more extensively for profile parameter values to
// save space.
pub type SchedCompactDuration = FastFixed<i32, 0>;

/// The processing rate of a CPU relative to the fastest CPU in the system.
pub type SchedProcessingRate = FastFixed<i64, 31>;

// Simplify trace event arguments by automatically converting fixed-point values with zero
// fractional bits to the corresponding integral records.
impl<'a> From<FastFixed<i64, 0>> for ktrace::ArgValue<'a> {
    fn from(v: FastFixed<i64, 0>) -> Self {
        ktrace::ArgValue::Int64(v.raw_value())
    }
}

impl<'a> From<FastFixed<u64, 0>> for ktrace::ArgValue<'a> {
    fn from(v: FastFixed<u64, 0>) -> Self {
        ktrace::ArgValue::Uint64(v.raw_value())
    }
}

impl<'a> From<FastFixed<i32, 0>> for ktrace::ArgValue<'a> {
    fn from(v: FastFixed<i32, 0>) -> Self {
        ktrace::ArgValue::Int32(v.raw_value())
    }
}

impl<'a> From<FastFixed<u32, 0>> for ktrace::ArgValue<'a> {
    fn from(v: FastFixed<u32, 0>) -> Self {
        ktrace::ArgValue::Uint32(v.raw_value())
    }
}

// Until the FXT format supports fixed-point argument values, scale utilization
// values by 1000 to improve the interpretability in trace event arguments. Use
// i32 for the more compact encoding, since visualized utilization values do
// not need high precision and will not typically have large integral
// components.
impl<'a> From<FastFixed<i64, 31>> for ktrace::ArgValue<'a> {
    fn from(v: FastFixed<i64, 31>) -> Self {
        let scaled: Fixed<i32, 0> = v.into_fixed().mul_to(Fixed::<i64, 0>::from_raw(1000));
        ktrace::ArgValue::Int32(scaled.raw_value())
    }
}

// Utilities that return fixed-point `SchedDuration` values representing the given
// integer time units in terms of system time units (nanoseconds).
#[inline]
pub const fn sched_ns(nanoseconds: zx_types::zx_duration_mono_t) -> SchedDuration {
    SchedDuration::from_raw(nanoseconds)
}

#[inline]
pub const fn sched_us(microseconds: zx_types::zx_duration_mono_t) -> SchedDuration {
    SchedDuration::from_raw(microseconds * 1_000)
}

#[inline]
pub const fn sched_ms(milliseconds: zx_types::zx_duration_mono_t) -> SchedDuration {
    SchedDuration::from_raw(milliseconds * 1_000_000)
}

#[inline]
pub const fn sched_s(seconds: zx_types::zx_duration_mono_t) -> SchedDuration {
    SchedDuration::from_raw(seconds * 1_000_000_000)
}

/// The maximum deadline utilization permitted for a single thread. This limit
/// is applied when scaling the utilization of a deadline task to the relative
/// performance of a candidate target processor -- placing a task on a
/// processor that would cause the scaled thread utilization to exceed this
/// value is avoided if possible.
pub const K_THREAD_UTILIZATION_MAX: SchedUtilization = SchedUtilization::from_raw(1 << 31);

/// The per-CPU deadline utilization limit to attempt to honor when selecting a
/// CPU to place a task. It is up to userspace to ensure that the total set of
/// deadline tasks can honor this limit. Even if userspace ensures the total
/// set of deadline utilizations is within the total available processor
/// resources, when total utilization is high enough it may not be possible to
/// honor this limit due to the bin packing problem.
pub const K_CPU_UTILIZATION_LIMIT: SchedUtilization = SchedUtilization::from_raw(1 << 31);
pub const ZX_TIME_INFINITE: zx_types::zx_instant_mono_t = zx_types::zx_instant_mono_t::MAX;

/// The default period for fair tasks when period expansion is not in effect.
pub const K_DEFAULT_FAIR_PERIOD: SchedDuration = sched_ms(10);

/// The minimum fair utilization before period expansion is needed.
/// Equivalent to `K_MINIMUM_FAIR_CAPACITY / K_DEFAULT_FAIR_PERIOD` (truncated).
pub const K_MIN_FAIR_UTILIZATION: SchedUtilization = SchedUtilization::from_raw(214_748_364);

/// The adjustment rates of the exponential moving averages tracking the
/// expected runtimes of each thread.
pub const K_EXPECTED_RUNTIME_ALPHA: FastFixed<i64, 2> = FastFixed::from_raw(1);
pub const K_EXPECTED_RUNTIME_BETA: FastFixed<i64, 0> = FastFixed::from_raw(1);

/// Minimum fair time slice. Set to avoid excessive reschedule overhead.
// TODO(eieio): This needs to be revised and/or scaled for lower OPPs.
pub const K_MINIMUM_FAIR_CAPACITY: SchedDuration = sched_ms(1); // 1ms

/// A mask of all of the currently active schedulers in the system. An
/// "active" scheduler is one that will accept general threads to be executed.
/// An "inactive" scheduler belongs to a CPU that is offline or being taken
/// offline and accepts only threads hard-pinned exclusively to that CPU (which
/// remain queued until the CPU returns online) or threads queued onto
/// `save_state_list` while `cpu_deactivating` is set.
///
/// Note that to change the active state of a scheduler for CPU X (e.g., to
/// toggle the state of bit X in the `ACTIVE_SCHEDULERS` mask) that scheduler's
/// `queue_lock` must be held. Therefore, observations of the schedulers'
/// active mask must typically be assumed to be volatile. As soon as the mask
/// is observed, it can immediately change.
static ACTIVE_SCHEDULERS: AtomicCpuMask = AtomicCpuMask::new(0);

/// A mask of all of the currently idle schedulers in the system. An
/// "idle" scheduler is one which last selected the idle/power thread to run,
/// while a "busy" scheduler is one which is running a non-idle thread.
///
/// Like the active mask, the idle mask is volatile and subject to change at
/// any time barring special circumstances.
static IDLE_SCHEDULERS: AtomicCpuMask = AtomicCpuMask::new(0);

/// Per-CPU hardware idle state exported by `IdlePowerThread` for lock-free
/// task placement reads in `Scheduler::find_target_cpu`.
///
/// TODO(https://fxbug.dev/578188233): Reconcile with `PowerState::idle_state_index`
/// (which currently stays `0` in `SchedulerPowerStateSnapshot`) when the idle
/// governor selects runtime platform idle states.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum CpuIdleState {
    /// The CPU is executing non-idle work, or is awake in the idle loop
    /// outside a hardware sleep state.
    Active,
    /// The CPU has entered (or voted to permit, prior to OS-Initiated non-last
    /// clamping) `EnergyModel::idle_states()[state_index]`. Index `0`
    /// represents baseline architectural `WFI`/`HLT`; higher indices represent
    /// deeper platform idle states.
    Idle(u8),
    /// The CPU is powered off with its state kept (see `platform_suspend_off_cpu`), or is about
    /// to be. Unlike an idle CPU it cannot be woken by an IPI, so a thread placed on it does not
    /// run until another CPU powers it back on. It is still active in the scheduler.
    DeepSuspend,
}

impl CpuIdleState {
    const ACTIVE_RAW: u16 = 0;
    const DEEP_SUSPEND_RAW: u16 = u16::MAX;

    #[inline]
    const fn to_raw(self) -> u16 {
        match self {
            Self::Active => Self::ACTIVE_RAW,
            Self::Idle(index) => (index as u16) + 1,
            Self::DeepSuspend => Self::DEEP_SUSPEND_RAW,
        }
    }

    #[inline]
    const fn from_raw(raw: u16) -> Self {
        match raw {
            Self::ACTIVE_RAW => Self::Active,
            Self::DEEP_SUSPEND_RAW => Self::DeepSuspend,
            encoded => {
                let idx = encoded - 1;
                Self::Idle(if idx > u8::MAX as u16 { u8::MAX } else { idx as u8 })
            }
        }
    }
}

/// Per-CPU atomic slot holding an encoded [`CpuIdleState`] inside [`PerCpu`].
#[derive(Debug)]
#[repr(transparent)]
pub struct CpuIdleStateSlot(AtomicU16);

impl CpuIdleStateSlot {
    /// Creates a slot initialized to [`CpuIdleState::Active`].
    #[inline]
    pub const fn new() -> Self {
        Self(AtomicU16::new(CpuIdleState::ACTIVE_RAW))
    }
}

/// The CPUs whose published state is [`CpuIdleState::DeepSuspend`]. Kept next to the per-CPU
/// `cpu_idle_state` slots so that placement can rule these CPUs out with one load instead of
/// reading every CPU's slot. Almost always zero.
static DEEP_SUSPEND_CPUS: AtomicCpuMask = AtomicCpuMask::new(0);

/// Publishes `cpu`'s current hardware idle state for lock-free placement reads.
#[inline]
fn set_cpu_idle_state(cpu: CpuNum, state: CpuIdleState) {
    let idx = cpu as usize;
    let cpu_count = PerCpu::processor_count();
    debug_assert!(idx < cpu_count);
    if idx < cpu_count {
        // SAFETY: `idx < PerCpu::processor_count()` was checked above.
        let slot = &unsafe { PerCpu::get(cpu) }.cpu_idle_state;
        // `Relaxed` suffices: `cpu_idle_state` is a standalone advisory placement hint and does
        // not synchronize non-atomic state across CPUs.
        slot.0.store(state.to_raw(), Ordering::Relaxed);

        // Keep `DEEP_SUSPEND_CPUS` in step. Only `cpu` itself publishes its state, so its bit
        // cannot change under it, and the usual idle transitions only pay for a load. Like the
        // slot, the mask is an advisory hint that publishes no other data, so `Relaxed` suffices:
        // a stale read at worst places a thread on a CPU that is off, and that CPU looks at its
        // run queue again when it comes back.
        let cpu_mask = cpu_num_to_mask(cpu);
        if state == CpuIdleState::DeepSuspend {
            DEEP_SUSPEND_CPUS.fetch_or(cpu_mask, Ordering::Relaxed);
        } else if (DEEP_SUSPEND_CPUS.load(Ordering::Relaxed) & cpu_mask) != 0 {
            core::hint::cold_path();
            DEEP_SUSPEND_CPUS.fetch_and(!cpu_mask, Ordering::Relaxed);
        }
    }
}

/// Peek at the CPUs that are in [`CpuIdleState::DeepSuspend`].
///
/// Like the active mask, this is a lockless load and can change at any time.
#[inline]
pub fn peek_deep_suspend_mask() -> CpuMask {
    DEEP_SUSPEND_CPUS.load(Ordering::Relaxed)
}

/// Reads `cpu`'s published hardware idle state without locking.
#[inline]
fn peek_cpu_idle_state(cpu: CpuNum) -> CpuIdleState {
    if (cpu as usize) >= PerCpu::processor_count() {
        return CpuIdleState::Active;
    }
    // SAFETY: `(cpu as usize) < PerCpu::processor_count()` was checked above.
    let slot = &unsafe { PerCpu::get(cpu) }.cpu_idle_state;
    // `Relaxed` suffices: task placement only requires an approximate lock-free snapshot.
    CpuIdleState::from_raw(slot.0.load(Ordering::Relaxed))
}

/// Snapshots published per-CPU hardware idle states once for the CPUs in `cpu_mask`, treating
/// `calling_cpu` as [`CpuIdleState::Active`]: on architectures where `enter_idle_state()`
/// transiently unmasks interrupts before returning to `IdlePowerThread` (such as x86 `sti; mwait`
/// / `sti; hlt`), a waking ISR on `calling_cpu` runs `find_target_cpu` while `calling_cpu`'s slot
/// still holds `Idle(_)`.
#[inline]
fn snapshot_cpu_idle_states(
    cpu_mask: CpuMask,
    calling_cpu: CpuNum,
) -> [CpuIdleState; SMP_MAX_CPUS] {
    let mut states = [CpuIdleState::Active; SMP_MAX_CPUS];
    let mut mask = if (calling_cpu as usize) < SMP_MAX_CPUS {
        cpu_mask & !cpu_num_to_mask(calling_cpu)
    } else {
        cpu_mask
    };
    while mask != 0 {
        let cpu = mask.trailing_zeros();
        mask &= mask - 1;
        if let Some(slot) = states.get_mut(cpu as usize) {
            *slot = peek_cpu_idle_state(cpu);
        }
    }
    states
}

/// RAII guard publishing `Idle(state_index)` on `cpu` and restoring [`CpuIdleState::Active`] on
/// drop.
#[must_use = "if unused, the CPU idle state immediately reverts to Active"]
pub struct ScopedCpuIdleState(CpuNum);

impl ScopedCpuIdleState {
    /// Publishes `CpuIdleState::Idle(state_index)` for `cpu` until the returned guard is dropped.
    ///
    /// Guards must not be nested on the same `cpu`, as [`Drop`] unconditionally restores
    /// [`CpuIdleState::Active`].
    #[inline]
    pub fn enter(cpu: CpuNum, state_index: u8) -> Self {
        set_cpu_idle_state(cpu, CpuIdleState::Idle(state_index));
        Self(cpu)
    }

    /// Updates the published idle state index for this guard's CPU while remaining idle (for
    /// example, when platform entry demotes a domain primary state to a per-CPU fallback).
    #[inline]
    pub fn update(&self, state_index: u8) {
        set_cpu_idle_state(self.0, CpuIdleState::Idle(state_index));
    }
}

impl Drop for ScopedCpuIdleState {
    #[inline]
    fn drop(&mut self) {
        set_cpu_idle_state(self.0, CpuIdleState::Active);
    }
}

/// RAII guard publishing [`CpuIdleState::DeepSuspend`] on `cpu` and restoring
/// [`CpuIdleState::Active`] on drop.
///
/// Separate from [`ScopedCpuIdleState`] so [`ScopedCpuIdleState::update`] cannot be called on a
/// deep-suspend guard and overwrite `DeepSuspend` with `Idle(...)`.
#[must_use = "if unused, the CPU deep-suspend state immediately reverts to Active"]
pub struct ScopedCpuDeepSuspend(CpuNum);

impl ScopedCpuDeepSuspend {
    /// Publishes [`CpuIdleState::DeepSuspend`] for `cpu`, which is about to be powered off with
    /// its state kept, until the returned guard is dropped. Placement then avoids `cpu` (see
    /// [`peek_deep_suspend_mask`]).
    ///
    /// Guards must not be nested with [`ScopedCpuIdleState`] or another `ScopedCpuDeepSuspend` on
    /// the same `cpu`, as [`Drop`] unconditionally restores [`CpuIdleState::Active`].
    #[inline]
    pub fn enter(cpu: CpuNum) -> Self {
        set_cpu_idle_state(cpu, CpuIdleState::DeepSuspend);
        Self(cpu)
    }
}

impl Drop for ScopedCpuDeepSuspend {
    #[inline]
    fn drop(&mut self) {
        set_cpu_idle_state(self.0, CpuIdleState::Active);
    }
}

/// Peek at the current active mask for all schedulers.
///
/// Note that this is just a lockless atomic load. Barring special
/// circumstances, the set of active schedulers can change at any time.
#[inline]
pub fn peek_active_mask() -> CpuMask {
    ACTIVE_SCHEDULERS.load(core::sync::atomic::Ordering::Relaxed)
}

/// Lock class for `Scheduler::queue_lock_`.
///
/// `Scheduler::queue_lock_` is constructed in C++ and only accessed via a
/// `&KMonitoredSpinlock` facade, so `LockClass::ID` is never used to construct a Rust spinlock.
pub enum SchedulerQueueLockClass {}

impl ksync::LockClass for SchedulerQueueLockClass {
    const ID: *mut core::ffi::c_void = core::ptr::null_mut();
    const FLAGS: ksync::LockFlags = crate::ksync_kernel::TrackedMonitoredSpinlock::LOCK_FLAGS;
}

#[allow(improper_ctypes)]
unsafe extern "C" {
    /// Returns a pointer to `scheduler`'s `queue_lock_` capability, layout-compatible with
    /// `KMonitoredSpinlock<SchedulerQueueLockClass>` and valid for the lifetime of `*scheduler`.
    ///
    /// # Safety
    ///
    /// `scheduler` must be non-null, properly aligned, and point to a live, initialized
    /// `Scheduler`.
    fn cpp_scheduler_get_queue_lock(
        scheduler: *const Scheduler,
    ) -> *const crate::ksync_kernel::KMonitoredSpinlock<SchedulerQueueLockClass>;
}

/// Peek at the current active mask state for a given CPU's scheduler.
///
/// Note that this is just a lockless atomic load. Barring special
/// circumstances, the set of active schedulers can change at any time.
#[inline]
pub fn peek_is_active(cpu: CpuNum) -> bool {
    (peek_active_mask() & cpu_num_to_mask(cpu)) != 0
}

/// Accessors for the "idle" state mask; similar to the active state mask.
#[inline]
pub fn peek_idle_mask() -> CpuMask {
    IDLE_SCHEDULERS.load(core::sync::atomic::Ordering::Relaxed)
}

/// Returns true if the given CPU's scheduler is currently marked idle; similar
/// to the active state mask.
#[inline]
pub fn peek_is_idle(cpu: CpuNum) -> bool {
    (peek_idle_mask() & cpu_num_to_mask(cpu)) != 0
}

/// Returns true if new scheduler wakeup accounting is enabled either by boot
/// option or gn arg.
#[inline]
pub fn enable_new_wakeup_accounting() -> bool {
    if cfg!(experimental_force_new_wakeup_accounting) {
        true
    } else {
        boot_options::BootOptions::get().enable_new_wakeup_accounting
    }
}

/// Returns true if the decay of a fair thread's expected runtime estimate is weighted by the
/// length of each sample relative to the fair period.
#[inline]
pub fn fair_demand_weighted_decay_enabled() -> bool {
    boot_options::BootOptions::get().scheduler_fair_demand_weighted_decay
}

/// Returns true if the estimated (variable) bandwidth demand of fair threads is
/// considered when selecting a CPU for a waking or migrating thread.
#[inline]
pub fn variable_demand_placement_enabled() -> bool {
    boot_options::BootOptions::get().scheduler_variable_demand_placement
}

/// Returns true if a waking deadline thread stays on its last CPU when that CPU can admit it
/// and has no other runnable deadline work, even if another CPU is idle. See
/// `kernel.scheduler.deadline-wake-affinity`.
#[inline]
pub fn deadline_wake_affinity_enabled() -> bool {
    boot_options::BootOptions::get().scheduler_deadline_wake_affinity
}

/// Returns true if the variable demand of a fair thread stays reserved on the CPU it blocked
/// on for one fair period after it blocks.
#[inline]
pub fn variable_demand_reservation_enabled() -> bool {
    boot_options::BootOptions::get().scheduler_variable_demand_reservation
}

/// Maximum allowed value for `kernel.power.opp-down-hysteresis-us` (100 ms).
/// Larger values are clamped and logged once at boot so misconfigurations (for example,
/// entering nanoseconds instead of microseconds) are visible instead of holding OPPs high.
pub(crate) const MAX_OPP_DOWN_HYSTERESIS_US: u64 = 100_000;

/// Clamps a configured `kernel.power.opp-down-hysteresis-us` value to
/// [`MAX_OPP_DOWN_HYSTERESIS_US`] and converts it to a [`SchedDuration`].
#[inline]
pub(super) fn clamp_opp_down_hysteresis_us(us: u64) -> SchedDuration {
    SchedDuration::from_raw((us.min(MAX_OPP_DOWN_HYSTERESIS_US) * 1_000) as i64)
}

/// Returns the minimum duration that a power domain's clamped demand must remain below the
/// preceding OPP before RPPM scales the domain down, clamped to [`MAX_OPP_DOWN_HYSTERESIS_US`].
#[inline]
pub fn opp_down_hysteresis_ns() -> SchedDuration {
    clamp_opp_down_hysteresis_us(boot_options::BootOptions::get().power_opp_down_hysteresis_us)
}

fn log_clamped_opp_down_hysteresis(_level: init::LkInitLevel) {
    let configured_us = boot_options::BootOptions::get().power_opp_down_hysteresis_us;
    if configured_us > MAX_OPP_DOWN_HYSTERESIS_US {
        debug::dprintf!(
            ALWAYS,
            "scheduler: clamping kernel.power.opp-down-hysteresis-us from {} us to {} us\n",
            configured_us,
            MAX_OPP_DOWN_HYSTERESIS_US,
        );
    }
}
init::lk_init_hook!(
    scheduler_opp_down_hysteresis_check,
    log_clamped_opp_down_hysteresis,
    init::LK_INIT_LEVEL_THREADING
);

/// Returns true if priority inheritance keeps its target eligible: a deadline target keeps at
/// least its own remaining time slice when a deadline upstream joins it, and a fair target that
/// is ineligible (its start time is in the future) starts a new activation immediately when it
/// gains inherited weight or sheds an inherited deadline. See `join_deadline_pi_nodes`.
#[inline]
pub fn pi_target_eligibility_enabled() -> bool {
    boot_options::BootOptions::get().scheduler_pi_target_eligibility
}

/// Returns the policy weighing a fair thread's last cluster against CPUs that are available
/// now when placing it. See `kernel.scheduler.fair-placement-affinity`.
#[inline]
pub fn fair_placement_affinity() -> boot_options::FairPlacementAffinity {
    boot_options::BootOptions::get().scheduler_fair_placement_affinity
}

/// Returns true if fair threads that saturate a CPU's capacity are periodically re-placed
/// on CPUs with a higher maximum processing rate. Requires variable demand placement.
#[inline]
pub fn variable_demand_migration_enabled() -> bool {
    variable_demand_placement_enabled()
        && boot_options::BootOptions::get().scheduler_variable_demand_migration
}

/// Specifies how to associate a thread with a `Scheduler` instance, update
/// metadata, and whether/where to place the thread in a run queue.
#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    /// Selects a place in the queue based on the current insertion time and
    /// thread weight or deadline.
    Insertion = 0,

    /// Selects a place in the queue based on the original insertion time and
    /// the updated (inherited or changed) weight or deadline on the same CPU.
    Adjustment = 1,

    /// Selects a place in the queue based on the original insertion time and
    /// the updated time slice due to being preempted by another thread.
    Preemption = 2,

    /// Selects a place in the queue based on the insertion time in the original
    /// queue adjusted for the new queue.
    Migration = 3,

    /// Updates the metadata to account for a stolen thread that was just taken
    /// from a different queue. This is distinct from `Migration` in that the
    /// thread is not also enqueued, it is run immediately by the new CPU.
    Association = 4,
}

/// Fixed-point type of the `Affine` slope.
pub type Slope = FastFixed<i64, { Affine::K_PRECISION_BITS }>;

/// `Affine` performs simple affine transformations between monotonic and variable timelines for
/// variable bandwidth scheduling.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Affine {
    pub monotonic_reference_time: SchedTime,
    pub variable_reference_time: SchedTime,
    pub slope: Slope,
}

impl Default for Affine {
    fn default() -> Self {
        Self {
            monotonic_reference_time: SchedTime::from_raw(0),
            variable_reference_time: SchedTime::from_raw(0),
            slope: Self::K_MAX_SLOPE,
        }
    }
}

impl Affine {
    /// Number of fractional bits in `slope`; `1 << K_PRECISION_BITS` is the fixed-point scale of
    /// `slope`.
    pub const K_PRECISION_BITS: usize = 10;
    /// Smallest valid slope: the fixed-point epsilon.
    pub const K_MIN_SLOPE: Slope = Slope::from_raw(1);
    /// Largest valid slope: 1.0, at which the variable timeline advances at the monotonic rate.
    pub const K_MAX_SLOPE: Slope = Slope::from_raw(1 << Self::K_PRECISION_BITS);

    /// Maps a monotonic time to the variable timeline.
    pub fn monotonic_to_variable(&self, monotonic: SchedTime) -> SchedTime {
        self.multiply(monotonic - self.monotonic_reference_time) + self.variable_reference_time
    }

    /// Maps a variable time to the monotonic timeline.
    pub fn variable_to_monotonic(&self, variable: SchedTime) -> SchedTime {
        self.divide(variable - self.variable_reference_time) + self.monotonic_reference_time
    }

    /// Maps `val` from the monotonic to the variable timeline in place.
    pub fn monotonic_to_variable_in_place(&self, val: &mut SchedTime) {
        *val = self.monotonic_to_variable(*val);
    }

    /// Maps `val` from the variable to the monotonic timeline in place.
    pub fn variable_to_monotonic_in_place(&self, val: &mut SchedTime) {
        *val = self.variable_to_monotonic(*val);
    }

    /// Changes the slope at `monotonic`, keeping the variable timeline continuous there.
    pub fn change_slope_at_monotonic_time(&mut self, monotonic: SchedTime, slope: Slope) {
        debug_assert!(slope >= Self::K_MIN_SLOPE && slope <= Self::K_MAX_SLOPE);
        self.variable_reference_time = self.monotonic_to_variable(monotonic);
        self.monotonic_reference_time = monotonic;
        self.slope = slope;
    }

    /// Advances the reference times to at least `monotonic`/`variable`.
    pub fn snap(&mut self, monotonic: SchedTime, variable: SchedTime) {
        self.monotonic_reference_time = core::cmp::max(monotonic, self.monotonic_reference_time);
        self.variable_reference_time = core::cmp::max(variable, self.variable_reference_time);
    }

    fn multiply(&self, delta: SchedTime) -> SchedTime {
        if self.slope != Self::K_MAX_SLOPE {
            // Truncating division by the scale (rounds toward zero).
            let shifted = delta.raw_value() / (1 << Self::K_PRECISION_BITS);
            // Saturates, as `ffl` fixed-point multiplication does.
            let scaled = shifted.saturating_mul(self.slope.raw_value());
            return SchedTime::from_raw(scaled);
        }
        delta
    }

    fn divide(&self, delta: SchedTime) -> SchedTime {
        if self.slope != Self::K_MAX_SLOPE {
            let scaled = delta.raw_value() / self.slope.raw_value();
            // Arithmetic left shift, saturating as `ffl` fixed-point multiplication does.
            let shifted = scaled.saturating_mul(1 << Self::K_PRECISION_BITS);
            return SchedTime::from_raw(shifted);
        }
        delta
    }
}

/// A coherent pair of corresponding time/ticks values in the monotonic and
/// boot timelines.
#[derive(Debug, Clone, Copy)]
pub struct SchedMonoTimeAndBootTicks {
    pub mono_time: SchedTime,
    pub boot_ticks: zx_types::zx_instant_boot_ticks_t,
}

#[allow(improper_ctypes)]
unsafe extern "C" {
    /// Acquires `sched`'s `queue_lock_` untracked (interrupts must already be disabled).
    ///
    /// # Safety
    ///
    /// - `sched` must be non-null, properly aligned, and point to a live, initialized `Scheduler`
    ///   for the duration of the call.
    /// - Interrupts must be disabled on the calling CPU, and `sched`'s `queue_lock_` must not
    ///   already be held by the calling CPU.
    fn cpp_scheduler_lock_queue(sched: *const Scheduler);

    /// Releases `sched`'s `queue_lock_` untracked.
    ///
    /// # Safety
    ///
    /// - `sched` must be non-null, properly aligned, and point to a live, initialized `Scheduler`
    ///   for the duration of the call.
    /// - Interrupts must be disabled on the calling CPU, `sched`'s `queue_lock_` must currently
    ///   be held untracked by the calling CPU, and no references guarded by `queue_lock_` may
    ///   remain live.
    fn cpp_scheduler_unlock_queue(sched: *const Scheduler);

    /// Disables interrupts and acquires `sched`'s `queue_lock_` untracked, returning the saved
    /// interrupt state.
    ///
    /// # Safety
    ///
    /// - `sched` must be non-null, properly aligned, and point to a live, initialized `Scheduler`
    ///   for the duration of the call.
    /// - `sched`'s `queue_lock_` must not already be held by the calling CPU.
    fn cpp_scheduler_lock_queue_irq_save(sched: *const Scheduler) -> u64;

    /// Releases `sched`'s `queue_lock_` untracked and restores interrupt state `state`.
    ///
    /// # Safety
    ///
    /// - `sched` must be non-null, properly aligned, and point to a live, initialized `Scheduler`
    ///   for the duration of the call.
    /// - `sched`'s `queue_lock_` must currently be held untracked by the calling CPU with no live
    ///   references guarded by `queue_lock_`, and `state` must be the value returned by the
    ///   matching `cpp_scheduler_lock_queue_irq_save` call on the same CPU.
    fn cpp_scheduler_unlock_queue_irq_restore(sched: *const Scheduler, state: u64);

    /// Initializes the C++-managed fields of a `Scheduler` in place (`queue_lock_` and
    /// `rust_tail_.save_state_list`).
    ///
    /// # Safety
    ///
    /// - `out` must be non-null, properly aligned for `Scheduler`, point to writable storage for
    ///   one `Scheduler`, and be exclusively accessed for the duration of this call.
    /// - `cpp_scheduler_init` leaves `rust_state_` and `rust_tail_.power_state` as opaque storage;
    ///   the caller must pin-initialize `state` via `RustSchedulerState::init()` and write
    ///   `PowerState::new()` into `tail.power_state` before forming any `&Scheduler` reference or
    ///   accessing either field.
    fn cpp_scheduler_init(out: *mut MaybeUninit<Scheduler>);
}

/// Returns a pointer to the `ChainLock` embedded in `thread`.
///
/// # Safety
/// `thread` must point to a valid `Thread`.
#[inline(always)]
unsafe fn thread_get_lock(thread: *const Thread) -> *const ChainLock {
    // SAFETY: The caller guarantees `thread` is valid; `Thread::lock_ptr` projects the lock field
    // without forming a `&Thread`, and no guard or proof is formed from it here.
    unsafe { (*Thread::lock_ptr(thread)).as_chain_lock() }
}

/// Returns the scheduler of `cpu`.
///
/// # Safety
/// `(cpu as usize) < PerCpu::processor_count()`.
#[inline]
unsafe fn scheduler_get(cpu: CpuNum) -> *mut Scheduler {
    // `Scheduler` is interior-mutable throughout (`state`, `_cpp_queue_lock`, and `tail` are
    // `UnsafeCell`s), so the pointer derived from the shared `PerCpu` reference may be written
    // through.
    // SAFETY: The caller guarantees `(cpu as usize) < PerCpu::processor_count()`.
    core::ptr::from_ref(&unsafe { PerCpu::get(cpu) }.scheduler).cast_mut()
}

/// Returns the statistics of `cpu` (`&percpu::Get(cpu).stats`).
///
/// # Safety
/// `(cpu as usize) < PerCpu::processor_count()`.
#[inline]
unsafe fn cpu_stats_get(cpu: CpuNum) -> *mut CpuStats {
    // SAFETY: The caller guarantees `(cpu as usize) < PerCpu::processor_count()`.
    unsafe { PerCpu::get(cpu) }.stats.get()
}

/// Returns the disposition of `thread`'s scheduler queue state.
///
/// # Safety
/// `thread` must point to a valid, live `Thread`, and the caller must hold both `thread`'s lock
/// and the `queue_lock_` of the scheduler the thread is associated with.
#[inline]
unsafe fn thread_disposition(thread: *const Thread) -> QueueDisposition {
    // SAFETY: `thread` is valid and both locks guarding its queue state are held (caller's
    // contract), so the shared reference does not alias a writer.
    unsafe { (*Thread::scheduler_queue_state_raw(thread)).disposition() }
}

/// Returns the wait queue `thread` is currently blocked in, or null if none.
///
/// # Safety
/// `thread` must point to a valid, live `Thread` whose lock the caller holds for the duration of
/// the call, and no other `ChainLockProof` or guard for `thread` may be used to access the state
/// its lock protects during the call.
#[inline]
unsafe fn thread_blocking_wait_queue(thread: *const Thread) -> *mut WaitQueueBase {
    // SAFETY: `thread` is a valid `Thread` whose lock the caller holds, and no other proof or
    // guard for it is used during the call (caller's contract); the temporary proof does not
    // escape this call.
    let proof = unsafe { ChainLockProof::assume_held_unchecked(&*thread) };
    proof
        .wait_queue_state()
        .blocking_wait_queue(proof.token())
        .map_or(core::ptr::null_mut(), core::ptr::NonNull::as_ptr)
}

/// Returns a pointer to the `ChainLock` embedded in `wq` (`WaitQueueBase::get_lock()`).
///
/// # Safety
/// `wq` must point to a valid, live `WaitQueueBase`. The returned lock must not be used to release
/// the lock or create overlapping guards while any proof or guard for `wq` is live.
#[inline]
unsafe fn wait_queue_get_lock(wq: *const WaitQueueBase) -> *const ChainLock {
    // SAFETY: `wq` is a valid `WaitQueueBase` (caller's contract); `as_chain_lock`'s requirements
    // about overlapping guards are forwarded to the caller.
    unsafe { (*wq).get_lock().as_chain_lock() }
}

/// Reciprocal of the default fair period to minimize runtime divisions in fair
/// utilization calculations.
pub const K_RECIPROCAL_DEFAULT_FAIR_PERIOD: SchedUtilization = SchedUtilization::from_raw(214);

#[pin_init::pin_data]
#[repr(C)]
pub struct RustSchedulerState {
    /// The run queue of fair scheduled threads ready to run, but not currently running.
    #[pin]
    pub fair_run_queue: RunQueue,

    /// The run queue of deadline scheduled threads ready to run, but not currently running.
    #[pin]
    pub deadline_run_queue: RunQueue,

    /// The run queue of critical deadline scheduled threads ready to run, but
    /// not currently running.
    #[pin]
    pub critical_deadline_run_queue: RunQueue,

    /// Count of the threads running on this CPU, including threads in the run
    /// queue and the currently running thread. Does not include the idle thread.
    pub runnable_task_count: i32,

    /// Total weights of threads running on this CPU, including threads in the
    /// run queue and the currently running thread. Does not include the idle
    /// thread.
    pub weight_total: SchedWeight,

    /// The value of `weight_total` when the current thread was scheduled.
    /// Provides a reference for determining whether the total weights changed
    /// since the last reschedule.
    pub scheduled_weight_total: SchedWeight,

    /// Pointer to the thread actively running on this CPU.
    pub active_thread: *mut Thread,

    pub fair_period: SchedDuration,
    pub reciprocal_fair_period: SchedUtilization,

    /// The system time since the last update to the global virtual time.
    pub last_update_time_ns: SchedTime,

    /// The system time that the current time slice started.
    pub start_of_current_time_slice_ns: SchedTime,

    /// The system time that the current thread should be preempted. Initialized to
    /// `ZX_TIME_INFINITE` to pass the assertion `now < target_preemption_time_ns` (or
    /// else the current time slice is expired) on the first entry into the
    /// scheduler.
    pub target_preemption_time_ns: SchedTime,

    /// The sum of the expected runtimes of all active threads on this CPU. This
    /// value is an estimate of the average queuing time for this CPU, given the
    /// current set of active threads.
    pub total_expected_runtime_ns: SchedDuration,

    /// The CPU this scheduler instance is associated with.
    ///
    /// Initialized to `INVALID_CPU` by `Scheduler::init`, set once during `PerCpu::init` via
    /// `Scheduler::set_this_cpu` before shared references exist, and immutable thereafter.
    // TODO(eieio): Figure out a better long-term solution to determine which
    // CPU is associated with each instance of this class. This is needed by
    // non-static methods that are called from arbitrary CPUs, namely `insert()`.
    pub this_cpu: CpuNum,

    /// The index of the logical cluster this CPU belongs to. CPUs with the same
    /// logical cluster index have the best chance of good cache affinity with
    /// respect to load distribution decisions.
    pub cluster: usize,

    /// Flag indicating that this `Scheduler`'s CPU is in the process of becoming
    /// inactive. When true, threads who have a migration function which must be
    /// run on this CPU are permitted to join this CPU's ready queue, even if the
    /// CPU has already been flagged as inactive. The thread who is in charge of
    /// deactivating the CPU will make sure to run the migration function of the
    /// thread on this CPU before finishing the deactivation process.
    pub cpu_deactivating: core::sync::atomic::AtomicBool,

    // Values exported for lock-free access across CPUs. These are mirrors of the
    // members of the same name without the `exported_` prefix. This avoids
    // unnecessary atomic loads when updating the values using arithmetic
    // operations on the local CPU. These values are atomically readonly to other
    // CPUs.
    // TODO(eieio): Look at cache line alignment for these members to optimize
    // cache performance.
    /// Total weight of the fair threads runnable on this CPU, for lock-free reads by CPU
    /// selection on other CPUs. The share of surplus capacity a fair thread can expect here is
    /// its weight over this total plus its own.
    pub exported_fair_weight_total: RelaxedAtomicI64,
    /// The lock-free value of the estimated deadline utilization for the
    /// CPU this scheduler is associated with.
    pub exported_deadline_utilization: RelaxedAtomicI64,
    /// The lock-free value of the estimated deadline utilization for the
    /// CPU, clamped to the current rate limits, for the CPU this scheduler is
    /// associated with.
    pub exported_clamped_deadline_utilization: RelaxedAtomicI64,
    /// The lock-free value of the estimated fair utilization for the
    /// CPU this scheduler is associated with.
    pub exported_fair_utilization: RelaxedAtomicI64,
    /// The lock-free value of the estimated fair utilization for the
    /// CPU, clamped to the current rate limits, for the CPU this scheduler is
    /// associated with.
    pub exported_clamped_fair_utilization: RelaxedAtomicI64,
    /// The lock-free value of the total estimated utilization (deadline + fair)
    /// for the CPU, clamped to the current rate limits, for the CPU this scheduler
    /// is associated with.
    pub exported_clamped_total_utilization: RelaxedAtomicI64,
    /// The lock-free value of the processing rate for the CPU this
    /// scheduler is associated with.
    pub exported_processing_rate: RelaxedAtomicI64,
    /// The lock-free value of the max processing rate for the CPU this
    /// scheduler is associated with.
    pub exported_max_processing_rate: RelaxedAtomicI64,

    /// The thread which ran just before this thread was scheduled. Used by
    /// `lock_handoff_internal` to release the previous thread's lock after a
    /// context switch operation has fully completed.
    pub previous_thread: core::sync::atomic::AtomicPtr<Thread>,

    /// The total critical deadline utilization of threads associated with this CPU.
    pub critical_deadline_utilization: SchedUtilization,

    pub active_thread_weight: SchedWeight,

    /// The affine transform for converting between monotonic and variable
    /// timelines for the fair run queue.
    pub fair_affine_transform: Affine,

    /// Accumulates the time spent in an idle state since the last reschedule.
    pub processor_idle_time_ns: RelaxedAtomicI64,

    /// Track bandwidth reservations for up to `MAX_BANDWIDTH_RESERVATIONS` recently blocked
    /// threads.
    pub bandwidth_reservation_cache: BandwidthReservationCache<MAX_BANDWIDTH_RESERVATIONS>,

    /// Encapsulates the CPU energy model and power level control interface state
    /// for energy aware scheduling.
    pub power_level_control: PowerLevelControlState,

    /// Tracks the variable (fair) bandwidth demand of up to 4 recently blocked fair threads
    /// until one fair period after each blocked, so that the processing rate stays provisioned
    /// for a periodic thread between its jobs. Unlike `bandwidth_reservation_cache`, entries are
    /// never cleared when the CPU idles: the point is to carry the demand across the idle gap.
    /// Only used when `variable_demand_reservation_enabled()`.
    pub variable_reservation_cache: BandwidthReservationCache<4>,

    /// The tid held by each slot of `bandwidth_reservation_cache` (`ZX_KOID_INVALID` when
    /// empty), exported for CPU selection on other CPUs: a waking deadline thread that
    /// recorded a reservation here (`SchedulerState::deadline_reservation_cpu/slot`) checks its
    /// slot to learn whether the reservation is still present, since the cache is cleared when
    /// this CPU idles and entries are evicted under pressure. Written under `queue_lock_`
    /// whenever the cache changes (`Scheduler::export_reservation_tids`).
    pub exported_reservation_tids: [RelaxedAtomicU64; MAX_BANDWIDTH_RESERVATIONS],
}

impl RustSchedulerState {
    /// Returns an in-place initializer for a default [`RustSchedulerState`].
    #[inline]
    fn init() -> impl pin_init::PinInit<Self, core::convert::Infallible> {
        let power_level_control = PowerLevelControlState::new();
        pin_init::pin_init!(Self {
            fair_run_queue <- RunQueue::new(),
            deadline_run_queue <- RunQueue::new(),
            critical_deadline_run_queue <- RunQueue::new(),
            runnable_task_count: 0,
            weight_total: SchedWeight::from_raw(0),
            scheduled_weight_total: SchedWeight::from_raw(0),
            active_thread: null_mut(),
            fair_period: K_DEFAULT_FAIR_PERIOD,
            reciprocal_fair_period: K_RECIPROCAL_DEFAULT_FAIR_PERIOD,
            last_update_time_ns: SchedTime::from_raw(0),
            start_of_current_time_slice_ns: SchedTime::from_raw(0),
            target_preemption_time_ns: SchedTime::from_raw(ZX_TIME_INFINITE),
            total_expected_runtime_ns: SchedDuration::from_raw(0),
            this_cpu: INVALID_CPU,
            cluster: 0,
            cpu_deactivating: AtomicBool::new(false),
            exported_fair_weight_total: RelaxedAtomicI64::new(0),
            exported_deadline_utilization: RelaxedAtomicI64::new(0),
            exported_clamped_deadline_utilization: RelaxedAtomicI64::new(0),
            exported_fair_utilization: RelaxedAtomicI64::new(0),
            exported_clamped_fair_utilization: RelaxedAtomicI64::new(0),
            exported_clamped_total_utilization: RelaxedAtomicI64::new(0),
            exported_processing_rate: RelaxedAtomicI64::new(
                power_level_control.processing_rate.raw_value(),
            ),
            exported_max_processing_rate: RelaxedAtomicI64::new(
                power_level_control.clamped_max_processing_rate().raw_value(),
            ),
            previous_thread: AtomicPtr::new(null_mut()),
            critical_deadline_utilization: SchedUtilization::from_raw(0),
            active_thread_weight: SchedWeight::max(),
            fair_affine_transform: Affine::default(),
            processor_idle_time_ns: RelaxedAtomicI64::new(0),
            bandwidth_reservation_cache: BandwidthReservationCache::new(),
            power_level_control,
            variable_reservation_cache: BandwidthReservationCache::new(),
            exported_reservation_tids: [const { RelaxedAtomicU64::new(ZX_KOID_INVALID) };
                MAX_BANDWIDTH_RESERVATIONS],
        })
    }
}

/// Capacity of `RustSchedulerState::bandwidth_reservation_cache`, shared with
/// `exported_reservation_tids` so the two cannot disagree.
pub const MAX_BANDWIDTH_RESERVATIONS: usize = 8;

/// Rust-owned tail state of [`Scheduler`] placed after `queue_lock_` so that
/// `queue_lock_` remains at its original offset in `PerCpu` and does not share
/// a cache line with `PerCpu::active_cl_transaction`.
#[repr(C)]
struct RustSchedulerTail {
    /// The list of threads that need to run the Save stage of their migrate functions.
    ///
    /// There are several invariants that must be maintained when interacting with this
    /// list:
    /// 1. Other CPUs can put threads into this `save_state_list`, but only this `Scheduler` (and
    ///    thus this CPU) can remove threads from it. Removal is currently handled in
    ///    `process_save_state_list`.
    /// 2. Interrupts must be disabled while removing threads from this list, effectively ensuring
    ///    that only one call to `process_save_state_list` can be made at a time on a given CPU.
    /// 3. Threads cannot be destroyed until they are removed from this list. This is guaranteed
    ///    today by the fact that dead threads clean themselves up when they are scheduled, which is
    ///    not possible if the thread is in this list.
    save_state_list: SaveStateList,

    /// Encapsulates the current power level, power domain, and energy model for this processor.
    power_state: PowerState,
}

const CPP_SCHEDULER_QUEUE_LOCK_BYTES: usize = core::mem::size_of::<percpu_bindings::Scheduler>()
    - core::mem::size_of::<RustSchedulerState>()
    - core::mem::size_of::<RustSchedulerTail>();

/// Implements fair and deadline scheduling algorithms and manages the associated
/// per-CPU state.
#[repr(C)]
pub struct Scheduler {
    // Safety invariant: `&mut RustSchedulerState` is never formed; accesses project to individual
    // fields via raw pointers (`self.state.get()`) under each field's synchronization contract
    // (for example, `this_cpu` is read lock-free via raw pointer once initialized by
    // `PerCpu::init`).
    pub state: core::cell::UnsafeCell<RustSchedulerState>,
    _cpp_queue_lock:
        core::cell::UnsafeCell<core::mem::MaybeUninit<[u8; CPP_SCHEDULER_QUEUE_LOCK_BYTES]>>,
    /// `save_state_list` is initialized by C++ (`cpp_scheduler_init`) and `power_state` is
    /// initialized by Rust (`Scheduler::init`). `Scheduler` instances live in immortal `PerCpu`
    /// storage and are never dropped, so `ManuallyDrop` suppresses automatic drops. Access fields
    /// through [`Scheduler::tail_ptr`].
    tail: core::cell::UnsafeCell<core::mem::ManuallyDrop<RustSchedulerTail>>,
}

impl Scheduler {
    /// Raw place of the Rust-owned tail state (`Scheduler::rust_tail_`), guarded by `queue_lock_`.
    #[inline(always)]
    fn tail_ptr(&self) -> *mut RustSchedulerTail {
        // `ManuallyDrop` is `repr(transparent)`, so this only drops the wrapper from the type.
        self.tail.get().cast::<RustSchedulerTail>()
    }

    /// Offset of the C++ `Scheduler::queue_lock_` within [`Scheduler`].
    ///
    /// `queue_lock_` is the first C++ field after `rust_state_` (asserted by C++
    /// `Scheduler::AssertLayout`).
    // TODO(https://fxbug.dev/581980797): goes away with the cross-language layout asserts.
    pub const QUEUE_LOCK_OFFSET: usize = core::mem::size_of::<RustSchedulerState>();
}

// Make sure `power_management` and the scheduler fixed-point types stay in sync.
const _: fn(SchedProcessingRate) -> crate::power_management::ProcessingRate =
    core::convert::identity;
const _: fn(SchedUtilization) -> crate::power_management::Utilization = core::convert::identity;

// Layout assertions against C++ `Scheduler::RustSchedulerState` (`OpaqueStorage<800, 8>`).
zr::static_assert!(core::mem::size_of::<RustSchedulerState>() == 800);
zr::static_assert!(core::mem::align_of::<RustSchedulerState>() == 8);

// RustSchedulerTail layout assertions
zr::static_assert!(core::mem::size_of::<RustSchedulerTail>() == 64);
zr::static_assert!(core::mem::align_of::<RustSchedulerTail>() == 8);
zr::static_assert!(core::mem::offset_of!(RustSchedulerTail, save_state_list) == 0);
zr::static_assert!(core::mem::offset_of!(RustSchedulerTail, power_state) == 8);

zr::static_assert!(core::mem::offset_of!(Scheduler, state) == 0);
zr::static_assert!(
    core::mem::offset_of!(Scheduler, tail)
        == core::mem::size_of::<percpu_bindings::Scheduler>()
            - core::mem::size_of::<RustSchedulerTail>()
);
zr::static_assert!(
    core::mem::size_of::<Scheduler>() == core::mem::size_of::<percpu_bindings::Scheduler>()
);
zr::static_assert!(
    core::mem::align_of::<Scheduler>() == core::mem::align_of::<percpu_bindings::Scheduler>()
);

/// Returns a tracing string ref for the given placement value.
fn placement_to_str(placement: Placement) -> &'static ktrace::InternedString {
    match placement {
        Placement::Insertion => PLACEMENT_INSERTION,
        Placement::Adjustment => PLACEMENT_ADJUSTMENT,
        Placement::Preemption => PLACEMENT_PREEMPTION,
        Placement::Migration => PLACEMENT_MIGRATION,
        Placement::Association => PLACEMENT_ASSOCIATION,
    }
}

/// Returns a tracing string ref for the given preemption type.
fn preempt_type_to_str(t: PreemptType) -> &'static ktrace::InternedString {
    match t {
        PreemptType::Irq => PREEMPT_IRQ,
        PreemptType::FlushPending => PREEMPT_FLUSH_PENDING,
        PreemptType::Reschedule => PREEMPT_RESCHEDULE,
    }
}

impl Scheduler {
    /// Asserts that a given thread belongs to `self` `Scheduler` instance.
    /// Requires holding the scheduler's `queue_lock`.
    ///
    /// # Safety
    /// The caller must ensure that `thread` is a valid pointer and `queue_lock_` is held.
    pub unsafe fn assert_in_scheduler(&self, thread: *const Thread) {
        // Evaluate nothing in release builds.
        if cfg!(debug_assertions) {
            // SAFETY: `thread` is valid and `queue_lock_` is held, which synchronizes
            // access to `curr_cpu`, `stolen_by`, and `active_thread`.
            let (curr_cpu, stolen_by, active_thread) = unsafe {
                (
                    (*Thread::scheduler_state_raw(thread)).curr_cpu,
                    (*Thread::scheduler_queue_state_raw(thread)).stolen_by,
                    (*self.state.get()).active_thread,
                )
            };
            let this_cpu = self.this_cpu();
            // TODO(johngro): Come back here and remove the `thread == active_thread`
            // clause once other system-wide invariants have been cleaned up. See
            // https://fxbug.dev/340551498 for details.
            debug_assert!(
                curr_cpu == this_cpu || stolen_by == this_cpu || thread == active_thread,
                "Thread {} expected to be a member of scheduler {}, but curr_cpu says {}",
                // SAFETY: `thread` is valid.
                unsafe { Thread::tid_ptr(thread) },
                this_cpu,
                curr_cpu
            );
        }
    }

    /// It would be nice to be able to make a stronger assertion here (that the
    /// thread was not just in a run queue, but the specific run queue we expect it
    /// to be in), but unfortunately, there is no inexpensive way of doing that.
    ///
    /// Thankfully, most of the time that we need to invoke an assertion like this,
    /// it is pretty obvious from the context that the assertion is true. It might
    /// be reasonable to (someday) consider removing even this weak runtime check,
    /// and just leaving this as a static analysis workaround, and nothing more.
    ///
    /// # Safety
    /// The caller must ensure that `thread` is a valid pointer and `queue_lock_` is held.
    pub unsafe fn assert_in_run_queue(&self, thread: *const Thread) {
        // Evaluate nothing in release builds.
        if cfg!(debug_assertions) {
            // SAFETY: `thread` is valid and `queue_lock_` is held, which synchronizes
            // access to `curr_cpu` and the run queue node state.
            let (curr_cpu, in_queue) = unsafe {
                (
                    (*Thread::scheduler_state_raw(thread)).curr_cpu,
                    (*Thread::scheduler_queue_state_raw(thread)).in_queue(),
                )
            };
            let this_cpu = self.this_cpu();
            debug_assert!(
                curr_cpu == this_cpu && in_queue,
                "Thread {} expected to be in run queue of scheduler {}, curr_cpu={}, in_queue={}",
                // SAFETY: `thread` is valid.
                unsafe { Thread::tid_ptr(thread) },
                this_cpu,
                curr_cpu,
                in_queue
            );
        }
    }

    /// Returns the number of the CPU this scheduler instance is associated with.
    #[inline]
    pub fn this_cpu(&self) -> CpuNum {
        // SAFETY: `this_cpu` is initialized by `Scheduler::init` (`INVALID_CPU`), set once during
        // `PerCpu::init` via `set_this_cpu` before shared references exist, and immutable
        // thereafter. `Scheduler` never forms `&mut RustSchedulerState`, so reading the field
        // directly via raw pointer cannot alias a mutable reference.
        unsafe { (*self.state.get()).this_cpu }
    }

    /// Returns the system time that the current time slice started.
    ///
    /// # Safety
    /// The caller must ensure that the scheduler's queue lock is held.
    unsafe fn start_of_current_time_slice_ns(&self) -> SchedTime {
        // SAFETY: The caller holds `queue_lock_`, synchronizing access to
        // `start_of_current_time_slice_ns`.
        unsafe { (*self.state.get()).start_of_current_time_slice_ns }
    }

    /// # Safety
    /// The caller must ensure that the scheduler's queue lock is held.
    unsafe fn set_start_of_current_time_slice_ns(&self, t: SchedTime) {
        // SAFETY: The caller holds `queue_lock_`, synchronizing access to
        // `start_of_current_time_slice_ns`.
        unsafe {
            (*self.state.get()).start_of_current_time_slice_ns = t;
        }
    }

    /// Total weights of threads running on this CPU, including threads in the
    /// run queue and the currently running thread. Does not include the idle
    /// thread.
    ///
    /// # Safety
    /// The caller must ensure that the scheduler's queue lock is held.
    pub unsafe fn weight_total(&self) -> SchedWeight {
        // SAFETY: The caller holds `queue_lock_`, synchronizing access to `weight_total`.
        unsafe { (*self.state.get()).weight_total }
    }

    /// # Safety
    /// The caller must ensure that the scheduler's queue lock is held.
    pub unsafe fn set_weight_total(&self, w: SchedWeight) {
        // SAFETY: The caller holds `queue_lock_`, synchronizing access to `weight_total`.
        unsafe {
            (*self.state.get()).weight_total = w;
            (*self.state.get()).exported_fair_weight_total.store(w.raw_value());
        }
    }

    /// The value of `weight_total` when the current thread was scheduled.
    /// Provides a reference for determining whether the total weights changed
    /// since the last reschedule.
    ///
    /// # Safety
    /// The caller must ensure that the scheduler's queue lock is held.
    pub unsafe fn scheduled_weight_total(&self) -> SchedWeight {
        // SAFETY: The caller holds `queue_lock_`, synchronizing access to `scheduled_weight_total`.
        unsafe { (*self.state.get()).scheduled_weight_total }
    }

    /// # Safety
    /// The caller must ensure that the scheduler's queue lock is held.
    pub unsafe fn set_scheduled_weight_total(&self, w: SchedWeight) {
        // SAFETY: The caller holds `queue_lock_`, synchronizing access to `scheduled_weight_total`.
        unsafe { (*self.state.get()).scheduled_weight_total = w };
    }

    /// # Safety
    /// The caller must ensure that the scheduler's queue lock is held.
    unsafe fn set_active_thread(&self, thread: *mut Thread) {
        // SAFETY: The caller holds `queue_lock_`, synchronizing access to `active_thread`.
        unsafe {
            (*self.state.get()).active_thread = thread;
        }
    }

    /// Returns the system time that the current thread should be preempted.
    ///
    /// # Safety
    /// The caller must ensure that the scheduler's queue lock is held.
    unsafe fn target_preemption_time_ns(&self) -> SchedTime {
        // SAFETY: The caller holds `queue_lock_`, synchronizing access to
        // `target_preemption_time_ns`.
        unsafe { (*self.state.get()).target_preemption_time_ns }
    }

    /// # Safety
    /// The caller must ensure that the scheduler's queue lock is held.
    unsafe fn set_target_preemption_time_ns(&self, t: SchedTime) {
        // SAFETY: The caller holds `queue_lock_`, synchronizing access to
        // `target_preemption_time_ns`.
        unsafe {
            (*self.state.get()).target_preemption_time_ns = t;
        }
    }

    /// Accumulates processor idle time.
    #[inline]
    pub fn add_processor_idle_time(&self, idle_time: SchedDuration) {
        // `Relaxed` suffices for accumulating diagnostic per-CPU idle duration counters.
        // SAFETY: `self.state` points to the live `RustSchedulerState` owned by this `Scheduler`,
        // and `processor_idle_time_ns` is an atomic field.
        unsafe {
            (*self.state.get()).processor_idle_time_ns.fetch_add(idle_time.raw_value());
        }
    }

    /// Clears any accumulated processor idle time.
    #[inline]
    pub fn reset_processor_idle_time(&self) {
        // `Relaxed` suffices because callers reset this diagnostic counter while taking the CPU
        // offline.
        // SAFETY: `self.state` points to the live `RustSchedulerState` owned by this `Scheduler`,
        // and `processor_idle_time_ns` is an atomic field.
        unsafe {
            (*self.state.get()).processor_idle_time_ns.store(0);
        }
        let cpu = self.this_cpu();
        debug_assert!(is_valid_cpu_num(cpu));
        let accounting = DEEP_IDLE_ACCOUNTING[cpu as usize].get();
        accounting.time_ns.store(0);
        accounting.energy_nj.store(0);
    }

    /// Refreshes this CPU's lock-free `SELECTABLE_DEEP_IDLE_FLAGS` cache from `power_state`,
    /// filtering candidates through `is_supported`. Callers must hold this scheduler's
    /// `queue_lock_` so the cache tracks domain swaps in order.
    fn update_selectable_deep_idle_flags_with(
        &self,
        power_state: &PowerState,
        mut is_supported: impl FnMut(ControlInterface, u64) -> bool,
    ) {
        let cpu = self.this_cpu();
        if !is_valid_cpu_num(cpu) {
            return;
        }
        let mut flags = 0u8;
        if let Some(domain) = power_state.domain().as_ref() {
            let idle_states = domain.model().idle_states();
            if has_selectable_idle_state_where(
                idle_states,
                cpu,
                TimerStopSupport::Unsupported,
                |state| is_supported(state.control(), state.control_argument()),
            ) {
                flags |= SELECTABLE_DEEP_IDLE_UNSUPPORTED_BIT;
            }
            if has_selectable_idle_state_where(
                idle_states,
                cpu,
                TimerStopSupport::AlwaysOnWakeupTimer,
                |state| is_supported(state.control(), state.control_argument()),
            ) {
                flags |= SELECTABLE_DEEP_IDLE_ALWAYS_ON_BIT;
            }
        }
        SELECTABLE_DEEP_IDLE_FLAGS[cpu as usize].get().store(flags);
    }

    /// Refreshes this CPU's lock-free `SELECTABLE_DEEP_IDLE_FLAGS` cache from `power_state` using
    /// [`platform_is_idle_state_supported`] and notifies the platform layer via
    /// [`platform_on_idle_states_updated`]. Callers must hold this scheduler's `queue_lock_`.
    fn update_selectable_deep_idle_flags(&self, power_state: &PowerState) {
        self.update_selectable_deep_idle_flags_with(power_state, platform_is_idle_state_supported);
        let cpu = self.this_cpu();
        if is_valid_cpu_num(cpu) {
            let idle_states = power_state
                .domain()
                .as_ref()
                .map_or(&[][..], |domain| domain.model().idle_states());
            platform_on_idle_states_updated(cpu, idle_states);
        }
    }

    /// Acquires `queue_lock_` and refreshes this CPU's `SELECTABLE_DEEP_IDLE_FLAGS` cache from the
    /// current [`crate::power_management::PowerDomain`] using `is_supported`.
    ///
    /// # Safety
    ///
    /// Interrupts must be disabled on the calling CPU and this scheduler's `queue_lock_` must not
    /// already be held by the calling CPU.
    #[cfg(ktest)]
    pub(super) unsafe fn refresh_selectable_deep_idle_flags_with(
        &self,
        is_supported: impl FnMut(ControlInterface, u64) -> bool,
    ) {
        let sched_mut = (&raw const *self).cast_mut();
        // SAFETY: `sched_mut` is valid, interrupts are disabled, and `queue_lock_` is not held.
        let _guard = unsafe { QueueLockGuard::acquire(sched_mut) };
        // SAFETY: `self` is valid and `_guard` holds `queue_lock_` exclusively.
        let power_state = unsafe { &(*self.tail_ptr()).power_state };
        self.update_selectable_deep_idle_flags_with(power_state, is_supported);
    }

    /// Returns `true` when this processor's registered [`crate::power_management::PowerDomain`] has at least one
    /// platform-supported deep idle state beyond baseline shallow idle (`index 0`) eligible under
    /// `timer_stop_support`.
    ///
    /// Reads a lock-free per-CPU cache updated whenever the power domain set changes and refreshed
    /// when platform idle states are disabled; callers that proceed to select a state still
    /// re-validate against the authoritative domain under `queue_lock_` inside
    /// [`Self::select_idle_power_state`].
    #[inline]
    pub(super) fn has_selectable_deep_idle_state(
        &self,
        timer_stop_support: TimerStopSupport,
    ) -> bool {
        let cpu = self.this_cpu();
        if !is_valid_cpu_num(cpu) {
            return false;
        }
        let bit = match timer_stop_support {
            TimerStopSupport::Unsupported => SELECTABLE_DEEP_IDLE_UNSUPPORTED_BIT,
            TimerStopSupport::AlwaysOnWakeupTimer => SELECTABLE_DEEP_IDLE_ALWAYS_ON_BIT,
        };
        (SELECTABLE_DEEP_IDLE_FLAGS[cpu as usize].get().load() & bit) != 0
    }

    /// Selects an ordered deepest-to-shallowest chain of platform-supported deep idle states from
    /// this processor's registered [`crate::power_management::PowerDomain`] energy model, filtering candidates through
    /// `is_supported` and latching each candidate's idle power at the current active power level.
    ///
    /// Refreshes `SELECTABLE_DEEP_IDLE_FLAGS` under the same `queue_lock_` hold when platform
    /// filtering leaves no supported candidate. Returns `None` when no domain is registered or
    /// when the governor selects baseline shallow idle (`index 0`).
    ///
    /// # Safety
    ///
    /// Interrupts must be disabled on the calling CPU and this scheduler's `queue_lock_` must not
    /// already be held by the calling CPU.
    pub(super) unsafe fn select_idle_power_state(
        &self,
        timer_stop_support: TimerStopSupport,
        time_until_timer_ns: zx_duration_mono_t,
        predictor: &IdleWakeupPredictor,
        mut is_supported: impl FnMut(ControlInterface, u64) -> bool,
    ) -> Option<SelectedIdleCandidates> {
        let sched_mut = (&raw const *self).cast_mut();
        // SAFETY: `sched_mut` is valid, interrupts are disabled, and `queue_lock_` is not held.
        let _guard = unsafe { QueueLockGuard::acquire(sched_mut) };
        let cpu_num = self.this_cpu();
        // SAFETY: `self` is valid and `_guard` holds `queue_lock_` exclusively.
        let power_state = unsafe { &(*self.tail_ptr()).power_state };
        let domain = power_state.domain().as_ref()?;
        let idle_states = domain.model().idle_states();
        let mut saw_supported = false;
        let mut saw_unsupported = false;
        let Some(selection) = select_idle_state_where(
            idle_states,
            cpu_num,
            timer_stop_support,
            time_until_timer_ns,
            predictor,
            |state| {
                let supported = is_supported(state.control(), state.control_argument());
                if supported {
                    saw_supported = true;
                } else {
                    saw_unsupported = true;
                }
                supported
            },
        ) else {
            if saw_unsupported && !saw_supported {
                self.update_selectable_deep_idle_flags_with(power_state, is_supported);
            }
            return None;
        };
        let states = selection.resolve(idle_states)?;
        let active_level = power_state.active_power_level().map(usize::from);
        let mut power_nw = [0u64; MAX_IDLE_SELECTION_CANDIDATES];
        for (slot, state) in power_nw.iter_mut().zip(states.as_slice()) {
            *slot = domain.model().idle_power_nw(usize::from(state.state_index()), active_level);
        }
        Some(SelectedIdleCandidates { states, power_nw })
    }

    /// Lock-free exit accounting for a governed idle attempt: adds `idle_duration` to
    /// `processor_idle_time_ns`, and when a deep idle state executed (`entered_power_nw` is `Some`,
    /// latched from the energy model at selection time), accumulates deep idle time and
    /// pre-computed energy into [`DEEP_IDLE_ACCOUNTING`] for draining in
    /// [`Self::update_estimated_energy_consumption`] without acquiring `queue_lock_` on the wakeup
    /// path.
    pub(super) fn complete_deep_idle(
        &self,
        entered_power_nw: Option<u64>,
        idle_duration: SchedDuration,
    ) {
        debug_assert!(ints_disabled());
        if idle_duration <= SchedDuration::from_raw(0) {
            return;
        }

        self.add_processor_idle_time(idle_duration);
        let Some(deep_idle_power_nw) = entered_power_nw else {
            return;
        };

        let cpu = self.this_cpu();
        debug_assert!(is_valid_cpu_num(cpu));
        let accounting = DEEP_IDLE_ACCOUNTING[cpu as usize].get();
        accounting.time_ns.fetch_add(idle_duration.raw_value());
        let idle_energy_nj = compute_idle_energy_nj(deep_idle_power_nw, idle_duration.raw_value());
        if idle_energy_nj > 0 {
            accounting.energy_nj.fetch_add(idle_energy_nj);
        }
    }

    /// Returns the accumulated processor idle time for assertions/diagnostics.
    #[inline]
    pub fn processor_idle_time(&self) -> SchedDuration {
        // `Relaxed` suffices because this diagnostic counter does not order other memory accesses.
        // SAFETY: `self.state` points to the live `RustSchedulerState` owned by this `Scheduler`,
        // and `processor_idle_time_ns` is an atomic field.
        unsafe { SchedDuration::from_raw((*self.state.get()).processor_idle_time_ns.load()) }
    }

    /// Updates the total expected runtime estimator with the given delta and exports the
    /// resulting fair demand for cross-CPU readers (see `trace_fair_demand`).
    ///
    /// # Safety
    ///
    /// The caller must ensure that the scheduler's queue lock is held before calling
    /// this method.
    unsafe fn update_total_expected_runtime(&self, delta_ns: SchedDuration) {
        let state = self.state.get();
        // SAFETY: The queue lock is held by the caller, allowing safe mutable access to the state.
        let total = unsafe {
            (*state).total_expected_runtime_ns += delta_ns;
            (*state).total_expected_runtime_ns
        };
        debug_assert!(total.raw_value() >= 0);
        // Export the fair demand for CPU selection on other CPUs (and for power level control,
        // when enabled) and trace it.
        // SAFETY: The queue lock is held by the caller.
        unsafe { self.trace_fair_demand() };
    }

    fn arch_yield() {
        libarch::r#yield()
    }

    /// # Safety
    /// The caller must ensure that the scheduler's queue lock is held.
    unsafe fn set_active_thread_weight(&self, w: SchedWeight) {
        // SAFETY: The caller holds `queue_lock_`, synchronizing access to `active_thread_weight`.
        unsafe {
            (*self.state.get()).active_thread_weight = w;
        }
    }

    /// Count of the threads running on this CPU, including threads in the run
    /// queue and the currently running thread. Does not include the idle thread.
    ///
    /// # Safety
    /// The caller must ensure that the scheduler's queue lock is held.
    unsafe fn runnable_task_count(&self) -> i32 {
        // SAFETY: The caller must hold the scheduler's queue lock, ensuring
        // exclusive mutable access to the run queues and task count.
        unsafe { (*self.state.get()).runnable_task_count }
    }

    /// # Safety
    /// The caller must ensure that the scheduler's queue lock is held.
    unsafe fn set_runnable_task_count(&self, count: i32) {
        // SAFETY: The caller must hold the scheduler's queue lock, ensuring
        // exclusive mutable access to the run queues and task count.
        unsafe { (*self.state.get()).runnable_task_count = count };
    }

    /// The run queue of critical deadline scheduled threads ready to run, but
    /// not currently running.
    ///
    /// # Safety
    /// The caller must ensure that the scheduler's queue lock is held.
    unsafe fn critical_deadline_queue(&self) -> *const RunQueue {
        // SAFETY: The caller must hold the scheduler's queue lock, ensuring
        // exclusive access to the run queues.
        unsafe { &raw const (*self.state.get()).critical_deadline_run_queue }
    }

    /// # Safety
    /// The caller must ensure that the scheduler's queue lock is held.
    unsafe fn critical_deadline_queue_mut(&self) -> *mut RunQueue {
        // SAFETY: The caller must hold the scheduler's queue lock, ensuring
        // exclusive access to the run queues.
        unsafe { &raw mut (*self.state.get()).critical_deadline_run_queue }
    }

    /// The run queue of deadline scheduled threads ready to run, but not currently running.
    ///
    /// # Safety
    /// The caller must ensure that the scheduler's queue lock is held.
    unsafe fn deadline_queue(&self) -> *const RunQueue {
        // SAFETY: The caller must hold the scheduler's queue lock, ensuring
        // exclusive access to the run queues.
        unsafe { &raw const (*self.state.get()).deadline_run_queue }
    }

    /// # Safety
    /// The caller must ensure that the scheduler's queue lock is held.
    unsafe fn deadline_queue_mut(&self) -> *mut RunQueue {
        // SAFETY: The caller must hold the scheduler's queue lock, ensuring
        // exclusive access to the run queues.
        unsafe { &raw mut (*self.state.get()).deadline_run_queue }
    }

    /// The run queue of fair scheduled threads ready to run, but not currently running.
    ///
    /// # Safety
    /// The caller must ensure that the scheduler's queue lock is held.
    unsafe fn fair_run_queue(&self) -> *const RunQueue {
        // SAFETY: The caller must hold the scheduler's queue lock, ensuring
        // exclusive access to the run queues.
        unsafe { &raw const (*self.state.get()).fair_run_queue }
    }

    /// # Safety
    /// The caller must ensure that the scheduler's queue lock is held.
    unsafe fn fair_run_queue_mut(&self) -> *mut RunQueue {
        // SAFETY: The caller must hold the scheduler's queue lock, ensuring
        // exclusive access to the run queues.
        unsafe { &raw mut (*self.state.get()).fair_run_queue }
    }

    /// Returns the total critical deadline utilization of threads associated with this CPU.
    ///
    /// # Safety
    /// The caller must ensure that the scheduler's queue lock is held.
    unsafe fn critical_deadline_utilization(&self) -> SchedUtilization {
        // SAFETY: The caller holds `queue_lock_`, synchronizing access to
        // `critical_deadline_utilization`.
        unsafe { (*self.state.get()).critical_deadline_utilization }
    }

    /// # Safety
    /// The caller must ensure that the scheduler's queue lock is held.
    unsafe fn set_critical_deadline_utilization(&self, u: SchedUtilization) {
        // SAFETY: The caller holds `queue_lock_`, synchronizing access to
        // `critical_deadline_utilization`.
        unsafe { (*self.state.get()).critical_deadline_utilization = u };
    }

    /// Returns the normalized processing rate of the CPU this scheduler instance is
    /// associated with at its current active power level.
    ///
    /// # Safety
    /// The caller must ensure that the scheduler's queue lock is held.
    #[inline]
    unsafe fn processing_rate(&self) -> SchedProcessingRate {
        // SAFETY: The caller holds `queue_lock_`, synchronizing access to `power_level_control`.
        unsafe { (*self.state.get()).power_level_control.processing_rate }
    }

    /// Returns the reciprocal of the normalized processing rate of the CPU this
    /// scheduler instance is associated with.
    ///
    /// # Safety
    /// The caller must ensure that the scheduler's queue lock is held.
    #[inline]
    unsafe fn processing_rate_reciprocal(&self) -> SchedProcessingRate {
        // SAFETY: The caller holds `queue_lock_`, synchronizing access to `power_level_control`.
        unsafe { (*self.state.get()).power_level_control.processing_rate_reciprocal }
    }

    fn round_1000(v: FastFixed<i64, 31>) -> u64 {
        FastFixed::<i64, 0>::from(v * FastFixed::<i64, 0>::from_raw(1000)).raw_value() as u64
    }

    /// Updates trace counters which track the total number of runnable threads for a CPU.
    ///
    /// # Safety
    /// The caller must ensure that the scheduler's queue lock is held.
    unsafe fn trace_total_runnable_threads(&self) {
        // SAFETY: The caller holds `queue_lock_`, synchronizing access to `runnable_task_count`.
        let (this_cpu, runnable_task_count) = unsafe {
            let state = self.state.get();
            ((*state).this_cpu, (*state).runnable_task_count)
        };
        local_ktrace_counter!(
            COUNTER,
            "Queue Length",
            this_cpu as u64,
            "CPU" => runnable_task_count
        );
    }

    /// Returns the variable (fair) bandwidth demand of this processor: the expected runtime of
    /// its fair threads over the default fair period, plus any demand still reserved for fair
    /// threads that blocked within the last period.
    ///
    /// # Safety
    /// The caller must hold this scheduler's `queue_lock_`.
    #[inline]
    unsafe fn fair_demand(&self) -> SchedUtilization {
        // SAFETY: `queue_lock_` is held by the caller.
        unsafe {
            let state = self.state.get();
            SchedUtilization::from(
                K_RECIPROCAL_DEFAULT_FAIR_PERIOD * (*state).total_expected_runtime_ns,
            ) + (*state).variable_reservation_cache.total_deferred_utilization()
        }
    }

    /// # Safety
    /// The caller must ensure that the scheduler's queue lock is held.
    #[inline]
    unsafe fn normalized_utilization(&self) -> SchedUtilization {
        // SAFETY: `queue_lock_` is held by the caller, guarding `power_state`.
        unsafe { (*self.tail_ptr()).power_state.normalized_utilization() }
    }

    /// # Safety
    /// The caller must ensure that the scheduler's queue lock is held.
    unsafe fn trace_fair_demand(&self) {
        // SAFETY: The caller holds `queue_lock_`.
        let (this_cpu, fair_demand) = unsafe { ((*self.state.get()).this_cpu, self.fair_demand()) };
        // SAFETY: `self` is a valid `Scheduler` and `queue_lock_` is held.
        let deadline_util = unsafe { self.normalized_utilization() };
        let total_demand = deadline_util + fair_demand;

        // SAFETY: The caller holds `queue_lock_`, and no FFI calls occur while
        // accessing `power_level_control` or the `exported_*` atomics.
        unsafe {
            let state = self.state.get();
            let plc = &(*state).power_level_control;
            let clamped_fair = plc.clamp_demand(fair_demand);
            let clamped_total = plc.clamp_demand(total_demand);
            (*state).exported_fair_utilization.store(fair_demand.raw_value());
            (*state).exported_clamped_fair_utilization.store(clamped_fair.raw_value());
            (*state).exported_clamped_total_utilization.store(clamped_total.raw_value());
        }

        let latched_ts = core::cell::Cell::new(None);
        let get_ts = || {
            if let Some(ts) = latched_ts.get() {
                ts
            } else {
                let ts = ktrace::KTrace::timestamp();
                latched_ts.set(Some(ts));
                ts
            }
        };
        ktrace::cpu_counter_timestamp!(
            "kernel:sched-demand",
            "Demand:Variable",
            get_ts(),
            this_cpu as u64,
            "CPU" => Self::round_1000(fair_demand)
        );
        ktrace::cpu_counter_timestamp!(
            "kernel:sched-demand",
            "Demand:Total",
            get_ts(),
            this_cpu as u64,
            "CPU" => Self::round_1000(total_demand)
        );
    }

    /// # Safety
    /// The caller must ensure that the scheduler's queue lock is held.
    unsafe fn trace_deadline_utilization(&self, utilization: SchedUtilization) {
        // SAFETY: The caller holds `queue_lock_`, and no FFI calls occur while
        // reading `total_expected_runtime_ns` or `power_level_control` and storing
        // to `exported_clamped_total_utilization`.
        let (this_cpu, total_demand) = unsafe {
            let state = self.state.get();
            let total_demand = utilization + self.fair_demand();
            let clamped_total = (*state).power_level_control.clamp_demand(total_demand);
            (*state).exported_clamped_total_utilization.store(clamped_total.raw_value());
            ((*state).this_cpu, total_demand)
        };

        let latched_ts = core::cell::Cell::new(None);
        let get_ts = || {
            if let Some(ts) = latched_ts.get() {
                ts
            } else {
                let ts = ktrace::KTrace::timestamp();
                latched_ts.set(Some(ts));
                ts
            }
        };
        // Per-CPU constant (deadline) demand changes only when deadline utilization changes, so it
        // gets its own low-rate category that can be enabled without the high-rate variable and
        // total demand counters in `kernel:sched-demand`.
        ktrace::cpu_counter_timestamp!(
            "kernel:sched-demand-deadline",
            "Demand:Constant",
            get_ts(),
            this_cpu as u64,
            "CPU" => Self::round_1000(utilization)
        );
        ktrace::cpu_counter_timestamp!(
            "kernel:sched-demand",
            "Demand:Total",
            get_ts(),
            this_cpu as u64,
            "CPU" => Self::round_1000(total_demand)
        );

        if local_ktrace_level_enabled!(BANDWIDTH) {
            // SAFETY: `self` is a valid `Scheduler` and `queue_lock_` is held.
            let power_state = unsafe { &(*self.tail_ptr()).power_state };
            if let Some(domain) = power_state.domain() {
                local_ktrace_counter_timestamp!(
                    BANDWIDTH,
                    "Demand:Constant",
                    get_ts(),
                    domain.id() as u64,
                    "Domain" => Self::round_1000(domain.total_normalized_utilization())
                );
            }
        }
    }

    fn trace_processing_rate_now(&self, rate: SchedProcessingRate) {
        let cpu = self.this_cpu();
        ktrace::cpu_counter!(
            "kernel:power",
            "Rate",
            cpu as u64,
            "CPU" => Self::round_1000(rate)
        );
    }

    /// Constructs a default `Scheduler` instance in place.
    #[inline]
    pub fn init() -> impl pin_init::PinInit<Self, core::convert::Infallible> {
        // SAFETY:
        // - `pin_init_from_closure` provides a non-null, properly aligned, exclusively writable
        //   `slot` for one `Scheduler` that remains pinned after initialization
        //   (`Scheduler: !Unpin` via `RunQueue` = `WavlTree`). `MaybeUninit<Scheduler>` is
        //   `#[repr(transparent)]` and layout-compatible with `ffi::Uninitialized<Scheduler>`,
        //   discharging `cpp_scheduler_init`'s safety preconditions.
        // - `cpp_scheduler_init` initializes the C++-managed fields (`queue_lock_` and
        //   `rust_tail_.save_state_list`) in `slot`.
        // - `rust_state_` and `rust_tail_.power_state` are `OpaqueStorage` in C++, so we
        //   pin-initialize `state` in place with `RustSchedulerState::init()` (which is
        //   infallible and installs the self-referential `RunQueue` WAVL sentinels at their final
        //   pinned address) and write `PowerState::new()` into `tail.power_state` before
        //   returning `Ok(())`.
        // - `(&raw mut (*slot).state).cast::<RustSchedulerState>()` and
        //   `(&raw mut (*slot).tail).cast::<RustSchedulerTail>()` preserve write provenance and
        //   are valid because `UnsafeCell` and `ManuallyDrop` are `#[repr(transparent)]`,
        //   avoiding forming any Rust reference to `state` or `tail` before they are initialized
        //   (and avoiding `InPlaceWrite::write_pin_init`, which would fabricate `&'static mut`).
        unsafe {
            pin_init::pin_init_from_closure(move |slot: *mut Self| {
                cpp_scheduler_init(slot.cast());
                let state_ptr = (&raw mut (*slot).state).cast::<RustSchedulerState>();
                let Ok(()) =
                    pin_init::PinInit::__pinned_init(RustSchedulerState::init(), state_ptr);
                let tail_ptr = (&raw mut (*slot).tail).cast::<RustSchedulerTail>();
                (&raw mut (*tail_ptr).power_state).write(PowerState::new());
                Ok(())
            })
        }
    }

    /// Sets the logical CPU number associated with this `Scheduler` instance during construction.
    ///
    /// # Safety
    ///
    /// Must only be called once during per-CPU construction before concurrent access to `self`.
    #[inline]
    pub unsafe fn set_this_cpu(&self, this_cpu: CpuNum) {
        // SAFETY: Caller guarantees exclusive access during per-CPU construction.
        unsafe {
            (*self.state.get()).this_cpu = this_cpu;
        }
    }

    /// Sets the cluster index associated with this `Scheduler` instance during secondary CPU init.
    ///
    /// # Safety
    ///
    /// Must only be called during single-threaded early boot initialization before concurrent
    /// access to `self`.
    #[inline]
    pub unsafe fn set_cluster(&self, cluster: usize) {
        // SAFETY: Caller guarantees exclusive single-threaded boot access to `self.state`.
        unsafe {
            (*self.state.get()).cluster = cluster;
        }
    }

    /// Updates the total deadline utilization estimator with the given delta and
    /// traces/exports the atomic shadow variables for cross-CPU readers.
    ///
    /// # Safety
    ///
    /// The caller must ensure that the scheduler's queue lock is held before calling
    /// this method to guarantee consistent access to the power level control properties.
    unsafe fn update_total_deadline_utilization(&self, delta: SchedUtilization) {
        // Avoid unnecessary trace counter and atomic variable updates.
        if delta.raw_value() != 0 {
            // SAFETY: The queue lock is held by the caller, allowing safe mutable access to the
            // state.
            unsafe {
                let state = self.state.get();
                let utilization = (*self.tail_ptr()).power_state.update_utilization(delta);
                debug_assert!(utilization.raw_value() >= 0);
                (*state).exported_deadline_utilization.store(utilization.raw_value());
                let clamped = (*state).power_level_control.clamp_demand(utilization);
                (*state).exported_clamped_deadline_utilization.store(clamped.raw_value());
                self.trace_deadline_utilization(utilization);
            }
        }
    }

    /// Converts a time from the monotonic timeline to the variable timeline.
    ///
    /// # Safety
    /// The caller must ensure that the scheduler's queue lock is held.
    unsafe fn monotonic_to_variable(&self, monotonic: SchedTime) -> SchedTime {
        // SAFETY: The caller holds `queue_lock_`, synchronizing access to `fair_affine_transform`.
        unsafe { (*self.state.get()).fair_affine_transform.monotonic_to_variable(monotonic) }
    }

    /// Converts a time from the variable timeline to the monotonic timeline.
    ///
    /// # Safety
    /// The caller must ensure that the scheduler's queue lock is held.
    unsafe fn variable_to_monotonic(&self, variable: SchedTime) -> SchedTime {
        // SAFETY: The caller holds `queue_lock_`, synchronizing access to `fair_affine_transform`.
        unsafe { (*self.state.get()).fair_affine_transform.variable_to_monotonic(variable) }
    }

    /// Converts a time from the monotonic timeline to the variable timeline in place.
    ///
    /// # Safety
    /// The caller must ensure that the scheduler's queue lock is held.
    unsafe fn monotonic_to_variable_in_place(&self, ref_time: &mut SchedTime) {
        // SAFETY: The caller holds `queue_lock_`.
        *ref_time = unsafe { self.monotonic_to_variable(*ref_time) };
    }

    /// Converts a time from the variable timeline to the monotonic timeline in place.
    ///
    /// # Safety
    /// The caller must ensure that the scheduler's queue lock is held.
    unsafe fn variable_to_monotonic_in_place(&self, ref_time: &mut SchedTime) {
        // SAFETY: The caller holds `queue_lock_`.
        *ref_time = unsafe { self.variable_to_monotonic(*ref_time) };
    }

    /// The current fair scheduling period.
    ///
    /// # Safety
    /// The caller must ensure that the scheduler's queue lock is held.
    unsafe fn fair_period(&self) -> SchedDuration {
        // SAFETY: The caller holds `queue_lock_`, synchronizing access to `fair_period`.
        unsafe { (*self.state.get()).fair_period }
    }

    /// The cached reciprocal of the current fair scheduling period.
    ///
    /// # Safety
    /// The caller must ensure that the scheduler's queue lock is held.
    unsafe fn reciprocal_fair_period(&self) -> SchedUtilization {
        // SAFETY: The caller holds `queue_lock_`, synchronizing access to
        // `reciprocal_fair_period`.
        unsafe { (*self.state.get()).reciprocal_fair_period }
    }

    /// Sets the fair period and updates its cached reciprocal.
    ///
    /// # Safety
    /// The caller must ensure that the scheduler's queue lock is held.
    unsafe fn set_fair_period(&self, period: SchedDuration) {
        // SAFETY: The caller holds `queue_lock_`, synchronizing access to
        // `fair_period` and `reciprocal_fair_period`.
        unsafe {
            let state = self.state.get();
            (*state).fair_period = period;
            (*state).reciprocal_fair_period =
                SchedUtilization::from(SchedDuration::from_raw(1) / period);
        }
    }

    /// Scales a duration value by the reciprocal of the processing rate.
    ///
    /// # Safety
    ///
    /// The caller must ensure that the scheduler's queue lock is held before calling
    /// this method to guarantee consistent access to the power level control properties.
    unsafe fn scale_up(&self, value: SchedDuration) -> SchedDuration {
        // SAFETY: Forwarded from the caller.
        let reciprocal = unsafe { self.processing_rate_reciprocal() };
        SchedDuration::from(value * reciprocal)
    }

    /// Scales a duration value by the processing rate.
    ///
    /// # Safety
    ///
    /// The caller must ensure that the scheduler's queue lock is held before calling
    /// this method to guarantee consistent access to the power level control properties.
    unsafe fn scale_down(&self, value: SchedDuration) -> SchedDuration {
        // SAFETY: Forwarded from the caller.
        let rate = unsafe { self.processing_rate() };
        SchedDuration::from(value * rate)
    }

    /// Calculates the timeslice of the thread based on the current run queue
    /// state.
    ///
    /// # Safety
    /// `thread` must be valid, and the caller must hold the scheduler's
    /// `queue_lock_` and at least shared access to `thread`'s lock, which guard
    /// the run queue state and `thread`'s effective profile, respectively.
    unsafe fn calculate_timeslice(&self, thread: *const Thread) -> SchedDuration {
        let trace = local_ktrace_begin_scope!(DETAILED, "calculate_timeslice");
        // SAFETY: `thread` is valid and its lock is held at least shared, so its
        // `SchedulerState` is valid for shared access.
        let state = unsafe { &*Thread::scheduler_state_raw(thread) };
        let ep = state.effective_profile();
        debug_assert!(ep.is_fair());

        // SAFETY: `queue_lock_` is held.
        let weight_total = unsafe { self.weight_total() };
        let fair_utilization = SchedUtilization::from(ep.weight / weight_total);

        // SAFETY: `queue_lock_` is held.
        let fair_period = unsafe { self.fair_period() };
        let time_slice_ns = SchedDuration::from(fair_period * fair_utilization);

        ktrace::end_scope!(
            trace,
            "fair utilization" => fair_utilization,
            "time slice" => time_slice_ns,
            "weight" => ep.weight.raw_value(),
            "total weight" => weight_total.raw_value(),
        );

        time_slice_ns
    }
}

/// Reason [`QueueLockGuard::try_acquire_with_timeout`] returned without acquiring `queue_lock_`.
enum QueueLockBusy {
    SelfHeld,
    HeldBy(CpuNum),
    HolderUnknown,
}

impl QueueLockBusy {
    fn from_holder(holder: CpuNum, curr_cpu: CpuNum) -> Self {
        if holder == curr_cpu {
            Self::SelfHeld
        } else if holder != INVALID_CPU && (holder as usize) < PerCpu::processor_count() {
            Self::HeldBy(holder)
        } else {
            Self::HolderUnknown
        }
    }
}

// RAII lock helper
//
// TODO(https://fxbug.dev/537458631): The C++ shim acquires the underlying
// spinlock directly, bypassing lockdep validation. Route through `Guard` once
// cross-language inlining allows it.
struct QueueLockGuard {
    // Safety invariant: `scheduler` points to a valid `Scheduler` whose
    // `queue_lock_` is held by the current CPU for the lifetime of this guard.
    scheduler: *mut Scheduler,
}
impl QueueLockGuard {
    /// Acquires `scheduler`'s queue lock and returns an RAII guard that releases
    /// it on drop.
    ///
    /// # Safety
    /// `scheduler` must point to a valid `Scheduler` instance, interrupts must
    /// already be disabled, and `queue_lock_` must not already be held by the
    /// current CPU.
    unsafe fn acquire(scheduler: *mut Scheduler) -> Self {
        // SAFETY: `scheduler` is valid, interrupts are disabled, and `queue_lock_`
        // is not already held.
        unsafe {
            cpp_scheduler_lock_queue(scheduler);
        }
        Self { scheduler }
    }

    /// Attempts to acquire `scheduler`'s queue lock without blocking indefinitely,
    /// waiting up to `timeout` on the boot timeline before giving up.
    ///
    /// Always performs at least one acquisition attempt even if `timeout <= 0`; if
    /// that attempt fails, returns immediately without waiting when the calling CPU
    /// already holds `queue_lock_` or `timeout <= 0`. Returns `Ok(guard)` if acquired
    /// (with `scheduler`'s `queue_lock_` held by the calling CPU until `guard` is
    /// dropped), or `Err(QueueLockBusy)` describing the relaxed holder snapshot.
    ///
    /// # Safety
    ///
    /// - `scheduler` must be non-null, properly aligned, and point to a live, initialized
    ///   `Scheduler` instance with no conflicting `&mut Scheduler` references, remaining live
    ///   until any returned `Ok(guard)` is dropped.
    /// - Interrupts must already be disabled on the calling CPU and must remain
    ///   disabled until any returned `Ok(guard)` is dropped.
    /// - On `Ok(guard)`, the caller must not leak (`core::mem::forget`) `guard`
    ///   before re-enabling interrupts, blocking, or migrating, and must not
    ///   manually release `scheduler`'s `queue_lock_` while `guard` is alive.
    ///
    /// # Correctness
    ///
    /// The calling CPU must not hold any *other* scheduler's `queue_lock_` (holding
    /// `scheduler`'s own lock returns `Err(QueueLockBusy::SelfHeld)` immediately).
    unsafe fn try_acquire_with_timeout(
        scheduler: *mut Scheduler,
        timeout: crate::platform_rs::timer::DurationBoot,
        tag: ksync::SourceTag,
    ) -> Result<Self, QueueLockBusy> {
        debug_assert!(crate::arch_rs::ints_disabled());
        // SAFETY: By caller contract, `scheduler` is non-null, properly aligned, and points to a
        // live, initialized `Scheduler` with no conflicting `&mut Scheduler`, so calling
        // `cpp_scheduler_get_queue_lock(scheduler)` is sound and dereferencing its returned
        // pointer (`&*...`) yields a valid shared reference to the initialized, aligned
        // `queue_lock_` member (layout-compatible with `KMonitoredSpinlock`, without forming a
        // `&Scheduler` reference).
        let lock = unsafe { &*cpp_scheduler_get_queue_lock(scheduler) }.raw_mutex();
        // SAFETY: Interrupts are disabled per caller contract; if acquired, `Self` owns the lock
        // and releases it on drop via `cpp_scheduler_unlock_queue` (which invokes
        // `MonitoredSpinLock::Release` -> `release_raw` on the same underlying spinlock), while
        // the caller upholds the temporal and drop obligations until drop.
        if unsafe { lock.try_acquire(tag) }.is_acquired() {
            return Ok(Self { scheduler });
        }
        let holder = lock.holder_cpu();
        let curr_cpu = crate::arch_rs::curr_cpu_num();
        // With interrupts disabled, if this CPU already holds `queue_lock_` it
        // cannot be released while spinning here, so fail fast instead of waiting.
        if timeout.0 <= 0 || holder == curr_cpu {
            return Err(QueueLockBusy::from_holder(holder, curr_cpu));
        }
        // Convert the timeout once to boot ticks instead of scaling on every poll via
        // `current_boot_time()`. Boot ticks stay advancing even if the monotonic clock is paused,
        // unlike `LoopLimiter` (which reads `timer_current_mono_ticks()`).
        let relative_ticks = crate::platform_rs::timer::timer_get_ticks_to_time_ratio()
            .inverse()
            .scale::<{ affine::Round::DOWN }>(timeout.0);
        let deadline =
            crate::platform_rs::timer::timer_current_boot_ticks().0.saturating_add(relative_ticks);
        loop {
            loop {
                if crate::platform_rs::timer::timer_current_boot_ticks().0 >= deadline {
                    return Err(QueueLockBusy::from_holder(lock.holder_cpu(), curr_cpu));
                }
                libarch::r#yield();
                if lock.is_unlocked() {
                    break;
                }
            }
            // SAFETY: Interrupts remain disabled per caller contract; if acquired, `Self` owns the
            // lock and releases it on drop via `cpp_scheduler_unlock_queue`
            // (`MonitoredSpinLock::Release` -> `release_raw`), while the caller upholds the
            // temporal and drop obligations until drop.
            if unsafe { lock.try_acquire(tag) }.is_acquired() {
                return Ok(Self { scheduler });
            }
        }
    }

    /// Borrows the locked scheduler's `PowerState` for at most the lifetime of this guard.
    ///
    /// Mirrors [`Scheduler::power_state`].
    /// TODO(https://fxbug.dev/537458631): Fold into `Scheduler::power_state` once `QueueLockGuard`
    /// routes through `Guard` and yields a `LockToken`.
    ///
    /// # Safety
    /// The caller must ensure that no mutable access to `(*self.scheduler)`'s `power_state` and no
    /// temporary release of `queue_lock_` (e.g. `send_pending_power_level_request`) occurs for the
    /// lifetime of the returned reference.
    #[inline]
    unsafe fn power_state(&self) -> &PowerState {
        // SAFETY: By the type's safety invariant, `self.scheduler` is valid and its `queue_lock_`
        // is held; the caller guarantees no mutable access or temporary unlock occurs while the
        // returned shared reference is live.
        unsafe { &(*(*self.scheduler).tail_ptr()).power_state }
    }
}
impl Drop for QueueLockGuard {
    fn drop(&mut self) {
        // SAFETY: By the type's safety invariant, `self.scheduler` is valid and
        // its `queue_lock_` is held by the current CPU.
        unsafe {
            cpp_scheduler_unlock_queue(self.scheduler);
        }
    }
}

// RAII lock helper which also saves and restores the interrupt state, the
// equivalent of `Guard<MonitoredSpinLock, IrqSave>`.
//
// TODO(https://fxbug.dev/537458631): The C++ shim acquires the underlying
// spinlock directly, bypassing lockdep validation. Route through `Guard` once
// cross-language inlining allows it.
struct QueueLockIrqSaveGuard {
    // Safety invariant: `scheduler` points to a valid `Scheduler` whose
    // `queue_lock_` is held by the current CPU for the lifetime of this guard,
    // and `irq_state` is the interrupt state saved when it was acquired.
    scheduler: *mut Scheduler,
    irq_state: u64,
}
impl QueueLockIrqSaveGuard {
    /// Disables interrupts, acquires `scheduler`'s queue lock, and returns an
    /// RAII guard that releases the lock and restores the interrupt state on
    /// drop.
    ///
    /// # Safety
    /// `scheduler` must point to a valid `Scheduler` instance and `queue_lock_`
    /// must not already be held by the current CPU.
    unsafe fn acquire(scheduler: *mut Scheduler) -> Self {
        // SAFETY: `scheduler` is valid and `queue_lock_` is not already held.
        let irq_state = unsafe { cpp_scheduler_lock_queue_irq_save(scheduler) };
        Self { scheduler, irq_state }
    }
}
impl Drop for QueueLockIrqSaveGuard {
    fn drop(&mut self) {
        // SAFETY: By the type's safety invariant, `self.scheduler` is valid, its
        // `queue_lock_` is held by the current CPU, and `self.irq_state` is the
        // state saved on acquisition.
        unsafe {
            cpp_scheduler_unlock_queue_irq_restore(self.scheduler, self.irq_state);
        }
    }
}

/// Sample the current monotonic time and boot ticks out of line so `Scheduler::reschedule_common`
/// keeps a direct call boundary matching main's register/stack pressure.
#[inline(never)]
fn sample_mono_time_and_boot_ticks() -> SchedMonoTimeAndBootTicks {
    let s = crate::platform_rs::timer::current_mono_time_and_boot_ticks();
    SchedMonoTimeAndBootTicks {
        mono_time: SchedTime::from_raw(s.mono_time.0),
        boot_ticks: s.boot_ticks.0,
    }
}

/// Sample the current monotonic time out of line for `Scheduler::reschedule_common`.
#[inline(never)]
fn sample_mono_time() -> SchedTime {
    SchedTime::from_raw(crate::platform_rs::timer::current_mono_time().0)
}

/// Called when the preemption timer for a CPU has fired.
///
/// This function is logically private and should only be called by `timer.rs`.
///
/// # Safety
///
/// The caller must ensure that this is called from the preemption timer
/// interrupt handler on the current CPU with interrupts disabled, while the
/// current thread is valid.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
pub(crate) unsafe fn timer_tick() {
    let _trace = local_ktrace_begin_scope!(COMMON, "sched_timer_tick");
    // Called from the local CPU's preemption timer interrupt handler.
    super::thread::preempt_set_pending();
}

/// Indicates how to select the target CPU for the woken task. This flag is a
/// hint to enable more optimal CPU placement for "synchronous wake"
/// operations, but is not required for correctness. See `unblock_synchronous`
/// for more details.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum UnblockType {
    /// Indicates that the target CPU selection process should place the woken
    /// task based solely on its own scheduling properties and last CPU history.
    Normal = 0,

    /// Indicates that the target CPU selection process should place the task
    /// based on both the woken and current threads' scheduling properties,
    /// particularly the CPU and urgency of the current thread, such that, under
    /// compatible conditions, the woken thread can replace the current thread on
    /// a CPU as it blocks in the same reschedule operation.
    Synchronous = 1,
}

/// CPUs to reschedule after changes to active schedulers.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct RescheduleTargets {
    /// The CPU that the thread was scheduled on.
    pub target_cpu: CpuNum,
    /// Other CPUs that should be rescheduled. This is typically due to power
    /// level changes.
    pub cpus_to_reschedule: CpuMask,
}

// RescheduleTargets layout parity
zr::static_assert!(core::mem::size_of::<RescheduleTargets>() == 8);
zr::static_assert!(core::mem::align_of::<RescheduleTargets>() == 4);
zr::static_assert!(core::mem::offset_of!(RescheduleTargets, target_cpu) == 0);
zr::static_assert!(core::mem::offset_of!(RescheduleTargets, cpus_to_reschedule) == 4);

impl RescheduleTargets {
    pub fn mask(&self) -> CpuMask {
        cpu_num_to_mask(self.target_cpu) | self.cpus_to_reschedule
    }
}

/// Common logic for unblock API.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `thread` points to a valid, initialized non-idle `Thread` that is not
///   currently in any scheduler `RunQueue` or `SaveStateList`, and no Rust
///   references exist to `thread`, its `SchedulerState`, or its
///   `SchedulerQueueState`.
/// - `thread`'s lock is held exclusively (`TA_REQ(thread.get_lock())`), and no `ChainLockProof`
///   or guard for `thread` is used to access the state its lock protects during the call.
/// - Interrupts are disabled, no scheduler's `queue_lock_` is held
///   (`TA_EXCL(queue_lock_)`), and the current CPU has a valid current
///   `Thread` and initialized per-CPU `Scheduler`s.
unsafe fn unblock_common(thread: *mut Thread, unblock_type: UnblockType) -> RescheduleTargets {
    // Dominating alignment check folds subsequent raw-pointer dereference UB checks in debug
    // builds (including `assert_canary_ptr` and `has_migrate_fn_ptr`).
    debug_assert!(!thread.is_null() && thread.is_aligned());
    // SAFETY: `thread` is valid and its lock is held by the caller.
    unsafe { Thread::assert_canary_ptr(thread) };
    // SAFETY: `thread` is valid.
    let state_ptr = unsafe { Thread::scheduler_state_raw(thread) };

    let mut target_cpu;
    let mut cpus_to_reschedule = 0;
    let mut skip_migration_save = false;
    loop {
        // TODO(rudymathu): This target_cpu should be stashed in the thread prior to
        // adding it to the save_state_list, as that would allow us to bypass CPU
        // selection when processing the list so long as the CPU is still online.
        // SAFETY: `thread` is valid, not enqueued, and locked without aliasing
        // references, interrupts are disabled, no `queue_lock_` is held, and the
        // current CPU's scheduler is initialized.
        target_cpu = unsafe { Scheduler::find_target_cpu(thread, unblock_type) };
        // SAFETY: `thread` is valid and its lock is held, guarding `last_cpu` and the
        // migration function and pending flags, and no proof or guard for `thread` is used during
        // this call (caller's contract).
        let (last_cpu, needs_migration) = unsafe {
            let last_cpu = (*state_ptr).last_cpu;
            let needs_migration = !skip_migration_save
                && last_cpu != INVALID_CPU
                && target_cpu != last_cpu
                && Thread::has_migrate_fn_ptr(thread)
                && {
                    core::hint::cold_path();
                    !Thread::migrate_pending_ptr(thread)
                };
            (last_cpu, needs_migration)
        };

        if needs_migration {
            core::hint::cold_path();
            target_cpu = last_cpu;
        }
        // SAFETY: `target_cpu` is an initialized CPU index (either returned by
        // `find_target_cpu` or from a valid `last_cpu != INVALID_CPU`), interrupts
        // are disabled, and no `queue_lock_` is currently held.
        let (target, _target_queue_guard) = unsafe {
            let target = scheduler_get(target_cpu);
            (target, QueueLockGuard::acquire(target))
        };

        // SAFETY: `target` is an initialized per-CPU `Scheduler` and
        // `_target_queue_guard` holds its `queue_lock_`.
        let is_active = unsafe { (*target).is_scheduler_active_locked() };
        let can_queue_while_inactive = !is_active && {
            core::hint::cold_path();
            if needs_migration {
                // If `last_cpu` is currently deactivating in
                // `migrate_unpinned_threads`, queue onto its `save_state_list` so
                // `migrate_unpinned_threads` runs `MigrateStage::Save` on `last_cpu`
                // and forwards `thread` to an active CPU without spinning on
                // `thread`'s lock here. Otherwise `last_cpu` is already offline and
                // `Thread::call_migrate_fn_for_cpu` already ran prior to halting (so a migration
                // function installed while `last_cpu` was offline has no per-CPU
                // state to save there); skip `last_cpu` on retry and place `thread`
                // directly onto an active CPU.
                // SAFETY: `target` is initialized and `_target_queue_guard` holds its
                // `queue_lock_`.
                let is_deactivating = unsafe { (*target).is_cpu_deactivating_locked() };
                if !is_deactivating {
                    skip_migration_save = true;
                }
                is_deactivating
            } else {
                // SAFETY: `thread` is valid and its lock is held exclusively by the caller.
                unsafe { (*state_ptr).hard_affinity == cpu_num_to_mask(target_cpu) }
            }
        };
        if is_active || can_queue_while_inactive {
            // SAFETY: `thread` is valid, non-idle, and not in any `RunQueue` or
            // `SaveStateList`, with its lock held exclusively and no aliasing
            // references; `target` is an initialized `Scheduler` whose `queue_lock_`
            // is held by `_target_queue_guard` (and no other `queue_lock_` is held,
            // allowing `send_pending_power_level_request` to temporarily drop and
            // re-acquire `target`'s `queue_lock_`). Either `target` is active,
            // `needs_migration` is true while `target` is deactivating (so
            // `migrate_unpinned_threads` will drain `save_state_list`), or `thread`
            // is hard-pinned exclusively to `target_cpu` while offline (in which case
            // `needs_migration` is false and `Scheduler::insert` queues it until
            // `target_cpu` returns online). For `push_front_raw`, `thread` is non-null and cannot
            // be destroyed while it is in `save_state_list` (invariant 3 of
            // `RustSchedulerTail::save_state_list`).
            unsafe {
                sched_trace_wakeup(thread, target_cpu);
                (*state_ptr).state = ThreadState::Ready;
                Thread::update_runtime_stats_ptr(thread, (*state_ptr).state);
                if needs_migration {
                    core::hint::cold_path();
                    (*(*target).tail_ptr())
                        .save_state_list
                        .push_front_raw(core::ptr::NonNull::new_unchecked(thread));
                } else {
                    (*state_ptr).curr_cpu = target_cpu;
                    (*target).assert_in_scheduler(thread);
                    // Sample under `target`'s `queue_lock_` so `insert` cannot move
                    // `fair_affine_transform` backward.
                    let now = SchedTime::from_raw(crate::platform_rs::timer::current_mono_time().0);
                    (*target).insert(now, thread, Placement::Insertion);

                    if is_active {
                        // If a power level change was requested during insertion, attempt to
                        // handle it immediately with the fast path and update any affected
                        // CPUs. If the fast path is not supported, the request will be left
                        // pending on the target CPU and flushed during its reschedule.
                        cpus_to_reschedule = (*target).send_pending_power_level_request();
                    }
                }
            }
            if !is_active {
                target_cpu = INVALID_CPU;
            }
            break;
        }

        COUNTER_FIND_TARGET_CPU_RETRIES.add(1);
    }

    RescheduleTargets { target_cpu, cpus_to_reschedule }
}

const IDLE_WEIGHT: i32 = i32::MIN;

#[inline]
fn sched_user_thread_state(state: ThreadState) -> zx_types::zx_thread_state_t {
    match state {
        ThreadState::Initial | ThreadState::Ready => zx_types::ZX_THREAD_STATE_NEW,
        ThreadState::Running => zx_types::ZX_THREAD_STATE_RUNNING,
        ThreadState::Blocked | ThreadState::BlockedReadLock | ThreadState::Sleeping => {
            zx_types::ZX_THREAD_STATE_BLOCKED
        }
        ThreadState::Suspended => zx_types::ZX_THREAD_STATE_SUSPENDED,
        ThreadState::Death => zx_types::ZX_THREAD_STATE_DEAD,
    }
}

/// Writes a context switch record to the ktrace buffer. This is always enabled
/// so that user mode tracing can track which threads are running.
///
/// # Safety
///
/// `current_thread` and `next_thread` must point to valid `Thread` instances whose thread locks
/// are held exclusively.
unsafe fn sched_trace_context_switch(
    current_thread: *const Thread,
    next_thread: *const Thread,
    current_cpu: CpuNum,
) {
    // SAFETY: `current_thread` and `next_thread` are valid and their thread locks are held
    // exclusively, which excludes every writer of `state` and `profile`. Reading `state` through
    // a raw pointer and borrowing only `profile` via `SchedulerState::profile_ref` avoids forming
    // `&SchedulerState`, so concurrent `queue_lock_` writes to queue-guarded fields (after
    // `context_switch` releases `queue_lock_`) cannot alias.
    unsafe {
        ktrace::context_switch!(
            "kernel:sched",
            current_cpu,
            sched_user_thread_state((*Thread::scheduler_state_raw(current_thread)).state),
            Thread::tid_ptr(current_thread),
            Thread::tid_ptr(next_thread),
            "outgoing_weight" => if Thread::is_idle_ptr(current_thread) {
                IDLE_WEIGHT
            } else {
                SchedulerState::profile_ref(Thread::scheduler_state_raw(current_thread))
                    .effective_profile()
                    .get_weight_or_packed_deadline_params()
            },
            "incoming_weight" => if Thread::is_idle_ptr(next_thread) {
                IDLE_WEIGHT
            } else {
                SchedulerState::profile_ref(Thread::scheduler_state_raw(next_thread))
                    .effective_profile()
                    .get_weight_or_packed_deadline_params()
            },
        );
    }
}

/// Writes a thread wakeup record to the ktrace buffer. This is always enabled
/// so that user mode tracing can track which threads are waking.
///
/// # Safety
///
/// `thread` must point to a valid `Thread` whose thread lock is held exclusively, and the current
/// CPU must have a valid current thread.
unsafe fn sched_trace_wakeup(thread: *const Thread, target_cpu: CpuNum) {
    let current_thread = super::thread::current_get();
    // SAFETY: `thread` is valid and its thread lock is held exclusively, which excludes every
    // writer of `profile`, and `current_thread` is valid on the current CPU (`is_idle` and `tid`
    // are immutable after thread initialization). `SchedulerState::profile_ref` borrows only
    // `profile` without forming `&SchedulerState`.
    unsafe {
        if !Thread::is_idle_ptr(current_thread) {
            ktrace::thread_wakeup!(
                "kernel:sched",
                target_cpu,
                Thread::tid_ptr(thread),
                "weight" => if Thread::is_idle_ptr(thread) {
                    IDLE_WEIGHT
                } else {
                    SchedulerState::profile_ref(Thread::scheduler_state_raw(thread))
                        .effective_profile()
                        .get_weight_or_packed_deadline_params()
                },
                "waker" => ktrace::Koid(Thread::tid_ptr(current_thread)),
            );
        } else {
            ktrace::thread_wakeup!(
                "kernel:sched",
                target_cpu,
                Thread::tid_ptr(thread),
                "weight" => if Thread::is_idle_ptr(thread) {
                    IDLE_WEIGHT
                } else {
                    SchedulerState::profile_ref(Thread::scheduler_state_raw(thread))
                        .effective_profile()
                        .get_weight_or_packed_deadline_params()
                },
            );
        }
    }
}

impl Scheduler {
    /// Sets or clears this scheduler's bit in the global idle state mask; similar
    /// to the active state mask.
    ///
    /// Callers outside early boot should hold this scheduler's `queue_lock_` so that
    /// `IDLE_SCHEDULERS` stays coherent with `cpu_stats` and processing-rate updates.
    pub fn set_idle(&self, is_idle: bool) {
        let mask = cpu_num_to_mask(self.this_cpu());
        if is_idle {
            IDLE_SCHEDULERS.fetch_or(mask, core::sync::atomic::Ordering::Relaxed);
        } else {
            IDLE_SCHEDULERS.fetch_and(!mask, core::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Changes this scheduler's CPU's active state. We require that the scheduler's
    /// `queue_lock` be held during the operation. This enforces the invariant that
    /// "the scheduler's active bit only changes while holding the scheduler's
    /// queue lock".
    ///
    /// This means that things like `find_target_cpu` are free to check the global
    /// active mask to see whether or not we _think_ that a given scheduler is
    /// likely to be active for selection purposes, but when it comes time to
    /// actually add a thread to a scheduler's queues, we check the active state of
    /// the scheduler's assigned CPU from within the safety of the queue lock using
    /// `is_scheduler_active_locked()`.
    ///
    /// # Safety
    /// `self` must be the current CPU's scheduler (`set_blocking_disallowed`
    /// operates on the current CPU), and the caller must hold `queue_lock_`.
    unsafe fn set_is_active(&self, is_active: bool) {
        let this_cpu = self.this_cpu();
        debug_assert_eq!(this_cpu, crate::arch_rs::curr_cpu_num());
        let mask = cpu_num_to_mask(this_cpu);
        if is_active {
            ACTIVE_SCHEDULERS.fetch_or(mask, core::sync::atomic::Ordering::Relaxed);
        } else {
            ACTIVE_SCHEDULERS.fetch_and(!mask, core::sync::atomic::Ordering::Relaxed);
        }
        crate::arch_rs::set_blocking_disallowed(!is_active);
    }

    /// Sets/clears the current CPU's bit in the global active mask. Holds the
    /// scheduler's queue lock while the bit is changed, enforcing the invariant
    /// that a scheduler's active bit can only ever change while holding that
    /// scheduler's lock.
    ///
    /// # Safety
    /// The current CPU's `Scheduler` must be initialized and its `queue_lock_`
    /// must not already be held by the current CPU. Interrupts must be disabled,
    /// or the calling thread must otherwise be unable to migrate to another CPU,
    /// so that the scheduler looked up here is still the current CPU's when the
    /// queue lock is acquired.
    pub unsafe fn set_curr_cpu_active(is_active: bool) {
        // SAFETY: The current CPU's scheduler is initialized, so `scheduler_get`
        // returns a valid pointer.
        let scheduler = unsafe { scheduler_get(crate::arch_rs::curr_cpu_num()) };
        // SAFETY: `scheduler` is valid and `queue_lock_` is not already held.
        let _guard = unsafe { QueueLockIrqSaveGuard::acquire(scheduler) };
        // SAFETY: `scheduler` is valid and `_guard` holds its `queue_lock_`.
        unsafe { (*scheduler).set_is_active(is_active) };
    }

    /// Debug-only helper verifying that the calling CPU holds none of the
    /// `queue_lock_`s for the CPUs in `cpus`. Expects interrupts to already be
    /// disabled (checked by `Scheduler::reschedule_mask` and `is_held()`).
    ///
    /// # Safety
    /// The caller must ensure `PerCpu::initialize_boot` has completed, so
    /// `PerCpu::get(cpu)` is valid for every
    /// `(cpu as usize) < PerCpu::processor_count()`.
    #[cfg(debug_assertions)]
    #[cold]
    #[inline(never)]
    unsafe fn assert_queue_locks_not_held(cpus: CpuMask) {
        let processor_count = PerCpu::processor_count();
        let mut mask = cpus;
        while mask != 0 {
            let cpu = mask.trailing_zeros() as CpuNum;
            // `trailing_zeros` yields ascending CPU indices and
            // `processor_count <= SMP_MAX_CPUS <= CpuMask::BITS`, so breaking
            // here skips any out-of-range bits (such as `CPU_MASK_ALL` on
            // targets where `SMP_MAX_CPUS < CpuMask::BITS`).
            if (cpu as usize) >= processor_count {
                break;
            }
            mask &= mask - 1;
            // SAFETY: `(cpu as usize) < processor_count` was just checked,
            // `PerCpu::processor_count()` is written once during boot and
            // never shrinks, and `PerCpu::initialize_boot` has completed per
            // the caller's contract, so `PerCpu::get(cpu)` returns a live,
            // initialized `&'static PerCpu`.
            let lock = unsafe { PerCpu::get(cpu) }.scheduler.queue_lock().raw_mutex();
            assert!(
                !lock.is_held(),
                "Scheduler::reschedule_mask called while holding CPU {cpu}'s queue_lock_",
            );
        }
    }

    /// Triggers reschedules on the CPUs in `cpus_to_reschedule_mask`, deferring
    /// work to the current thread's pending preemption mask when eager
    /// rescheduling or local preemption is disabled.
    ///
    /// # Safety
    /// The caller must ensure that, for the duration of the call:
    /// - `PerCpu::initialize_boot` has completed, and the current CPU has a
    ///   valid, live current [`Thread`] with an initialized preemption state.
    /// - Interrupts are disabled on the calling CPU.
    /// - No scheduler `queue_lock_` is held by the current CPU
    ///   (`TA_EXCL(queue_lock_)`).
    /// - Unless local preemption is suppressed by a disable count
    ///   (`preempt_disable_count() > 0 || eager_resched_disable_count() > 0`)
    ///   or `cpus_to_reschedule_mask` does not include the current CPU:
    ///   - If a `ChainLockTransaction` is active, it is finalized and holds
    ///     either 0 locks or only `current_thread`'s lock; `current_thread` is
    ///     in `ThreadState::Running`; `!arch_rs::blocking_disallowed()` when
    ///     `num_spinlocks_held() == 0` (and
    ///     `peek_is_active(arch_rs::curr_cpu_num())` when
    ///     `num_spinlocks_held() > 0`); and no conflicting `ChainLockProof` or
    ///     live Rust reference to `current_thread` or its lock-protected state
    ///     exists across the call.
    ///   - If no `ChainLockTransaction` is active, [`preempt`]'s preconditions
    ///     hold (and `peek_is_active(arch_rs::curr_cpu_num())` when
    ///     `num_spinlocks_held() > 0`).
    unsafe fn reschedule_mask(cpus_to_reschedule_mask: CpuMask) {
        debug_assert!(ints_disabled(), "Scheduler::reschedule_mask called with interrupts enabled");
        // Does the local CPU need to be preempted?
        let local_mask = cpu_num_to_mask(crate::arch_rs::curr_cpu_num());
        let local_cpu = cpus_to_reschedule_mask & local_mask;

        #[cfg(debug_assertions)]
        if crate::arch_rs::ops::num_spinlocks_held() > 0 {
            // Best-effort subset: checks only the local and targeted CPUs to
            // avoid O(N) remote `queue_lock_` cache-line reads in debug builds
            // when a caller holds an unrelated spinlock (full lockdep tracking
            // awaits https://fxbug.dev/537458631).
            // SAFETY: `PerCpu::initialize_boot` has completed per the caller's
            // contract.
            unsafe { Self::assert_queue_locks_not_held(cpus_to_reschedule_mask | local_mask) };
        }

        let current_thread = super::thread::current_get();
        // SAFETY: `current_thread` is the current CPU's active thread.
        let ps = unsafe { &*Thread::preemption_state_ptr(current_thread) };

        // First deal with the remote CPUs.
        //
        // Can we reschedule them?
        if ps.eager_resched_disable_count() > 0 {
            // EagerReschedDisabled implies that local preemption is also disabled.
            debug_assert!(!super::thread::preempt_is_enabled());
            // Nope, save them for later.
            ps.preempts_pending_add(cpus_to_reschedule_mask);
            if local_cpu != 0 {
                ps.evaluate_timeslice_extension();
            }
            return;
        }

        // `mp::reschedule` will remove the local CPU from the mask for us.
        super::mp::reschedule(cpus_to_reschedule_mask, 0);

        // Now deal with the local CPU.
        if local_cpu == 0 {
            // Nothing to do.
            return;
        }
        let preempt_enabled = ps.evaluate_timeslice_extension();

        // Can we do it here and now?
        if !preempt_enabled {
            // Nope, can't do it now. Make a note for later.
            ps.preempts_pending_add(local_cpu);
            return;
        }

        // From a chain-lock requirement perspective, there are a few different
        // cases to consider.
        //
        // 1) We currently have no transaction in progress and hold no locks.
        //    In this case, we can simply call `preempt`, which will start a
        //    transaction, lock our current thread, and take care of preemption.
        // 2) We do currently have a transaction in progress, but we hold no
        //    locks. This can happen in the cases such as `unblock(thread)` or
        //    `unblock_list(list)`, where all of the unblocking thread's locks were
        //    dropped after adding them to the proper scheduler queue. We need
        //    to re-use our existing transaction by first restarting it, then
        //    obtaining our current thread's lock, and finally calling
        //    `preempt_locked`.
        // 3) We do currently have a transaction in progress, and we are holding
        //    exactly one lock which is the current thread's lock. In this case,
        //    we simply call `preempt_locked` directly.
        //
        // TODO(johngro): Determine if #1 and #3 are actual possibilities by the
        // time that we hit this stage. #2 may be the only legit case, but I'm
        // not quite sure yet.
        if ChainLockTransaction::active().is_none() {
            // SAFETY: No `ChainLockTransaction` is active on the current CPU.
            unsafe { preempt(PreemptType::Reschedule) };
            return;
        }

        // SAFETY: `ChainLockTransaction::active().is_some()` was verified above.
        let token = unsafe { ChainLockTransaction::mark_active() };
        let active_clt = ChainLockTransaction::active_ref(&token);
        // SAFETY: `current_thread` is the current CPU's active thread.
        let lock = unsafe { &*thread_get_lock(current_thread) };
        if !lock.is_held(&token) {
            active_clt.restart(clt_tag!("Scheduler::RescheduleMask"), &token);
            active_clt.assert_num_locks_held(0);
            let _guard = ChainLockGuard::new(lock, &token);
            ChainLockTransaction::finalize(&token);
            // SAFETY: `current_thread` is valid and `_guard` holds its lock as the
            // sole lock in the finalized `ChainLockTransaction` with no conflicting
            // `ChainLockProof` or live borrow of its lock-protected state.
            unsafe { preempt_locked(current_thread, PreemptType::Reschedule) };
            return;
        }

        active_clt.assert_num_locks_held(1);
        lock.assert_acquired(&token);
        // SAFETY: `current_thread` is valid and its lock is the sole lock held in
        // the active `ChainLockTransaction` with no conflicting `ChainLockProof` or
        // live borrow of its lock-protected state.
        unsafe { preempt_locked(current_thread, PreemptType::Reschedule) };
    }

    /// Checks to see if `self` scheduler is currently active while holding its
    /// `queue_lock`, ensuring that it will stay in its current state until after we
    /// drop the lock.
    ///
    /// # Safety
    /// The caller must hold `queue_lock_`.
    pub unsafe fn is_scheduler_active_locked(&self) -> bool {
        peek_is_active(self.this_cpu())
    }

    /// Returns whether `self`'s CPU is currently deactivating in
    /// `migrate_unpinned_threads` while holding `self`'s `queue_lock_`.
    ///
    /// # Safety
    /// `self` must be an initialized `Scheduler` and the caller must hold
    /// `self`'s `queue_lock_`.
    #[inline]
    unsafe fn is_cpu_deactivating_locked(&self) -> bool {
        // SAFETY: `self` is initialized and holding `queue_lock_` synchronizes all
        // reads and writes of `cpu_deactivating` alongside `ACTIVE_SCHEDULERS`.
        unsafe { (*self.state.get()).cpu_deactivating.load(core::sync::atomic::Ordering::Relaxed) }
    }

    /// Returns a reference to this scheduler's queue lock (`queue_lock_`).
    #[inline]
    pub fn queue_lock(&self) -> &crate::ksync_kernel::KMonitoredSpinlock<SchedulerQueueLockClass> {
        // SAFETY: `self` is a valid `Scheduler` and `cpp_scheduler_get_queue_lock` returns a
        // pointer to its `queue_lock_` member, which is layout-compatible with
        // `KMonitoredSpinlock`.
        unsafe { &*cpp_scheduler_get_queue_lock(self) }
    }

    /// Run the passed callable while holding this scheduler's lock.
    /// Currently used only by the threadload debug function in `kernel/debug.rs`.
    pub fn run_in_locked_scheduler<R, F: FnOnce(&Self) -> R>(&self, callable: F) -> R {
        ksync::lock!(let _queue_guard = self.queue_lock().lock_with(ksync::source_tag!()));
        callable(self)
    }

    /// Run the passed callable while holding the current CPU's scheduler's lock.
    ///
    /// Used by routines in `kernel/thread/` who need to change the current thread's state, but
    /// need to be holding the current scheduler's lock in order to do so.
    ///
    /// # Panics
    ///
    /// Panics if interrupts are not disabled (`!ints_disabled()`), or deadlocks / triggers a
    /// lockdep violation if the current CPU's `queue_lock_` is already held.
    #[inline]
    pub fn run_in_locked_current_scheduler<R, F: FnOnce(&Self) -> R>(callable: F) -> R {
        debug_assert!(crate::arch_rs::ints_disabled());
        let scheduler = &PerCpu::get_current().scheduler;
        ksync::lock!(
            let _queue_guard = scheduler
                .queue_lock()
                .lock_policy_with::<crate::ksync_kernel::NoIrqSavePolicy>(ksync::source_tag!())
        );
        callable(scheduler)
    }
}

/// Indicates the type of preemption for diagnostic/tracing purposes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PreemptType {
    Irq = 0,
    FlushPending = 1,
    Reschedule = 2,
}

/// Finishes unblocking a thread. This function expects the thread to be locked
/// when called. It will:
///
/// 1) Select a scheduler compatible with the thread.
/// 2) Place the thread into that scheduler's run queue.
/// 3) Drop the thread's lock.
/// 4) Reschedule if needed/permitted.
///
/// # Safety
/// The caller must ensure that:
/// - `PerCpu::initialize_boot` has completed, per-CPU `Scheduler`s are initialized, and the
///   current CPU has a valid, live current [`Thread`] with an initialized preemption state.
/// - `thread` satisfies all preconditions of [`unblock_common`] (points to a valid, initialized,
///   non-idle `Thread` not in any scheduler `RunQueue` or `SaveStateList`; no live Rust references
///   to `thread`, its `SchedulerState`, or its `SchedulerQueueState`), with its lock held by an
///   active, finalized `ChainLockTransaction` (`TA_REQ(chainlock_transaction_token)`,
///   `TA_REL(thread->get_lock())`) and no `ChainLockProof` or guard for it live. On return, this
///   function has released `thread`'s lock.
/// - Interrupts are disabled, and no scheduler's `queue_lock_` is held (`TA_EXCL(queue_lock_)`).
/// - Either local preemption is suppressed by a disable count
///   (`preempt_disable_count() > 0 || eager_resched_disable_count() > 0`), or `thread`'s lock is
///   the sole `ChainLock` held by the active transaction (or only `current_thread`'s lock remains
///   after releasing `thread`'s) and `Scheduler::reschedule_mask`'s active-transaction local
///   preemption preconditions hold (`ThreadState::Running`, `!arch_rs::blocking_disallowed()` when
///   `num_spinlocks_held() == 0`, `peek_is_active(arch_rs::curr_cpu_num())` when
///   `num_spinlocks_held() > 0`, and no conflicting `ChainLockProof` or live reference to
///   `current_thread` or its lock-protected state).
unsafe fn unblock_raw(thread: *mut Thread) {
    let trace = local_ktrace_begin_scope!(COMMON, "sched_unblock");
    // SAFETY: The caller guarantees an active `ChainLockTransaction` on the current CPU.
    let token = unsafe { ChainLockTransaction::assert_active() };
    ChainLockTransaction::active_ref(&token).assert_finalized();
    // SAFETY: All `unblock_common` preconditions (`thread` validity, non-idle, unqueued, no live
    // Rust references to `thread`/`SchedulerState`/`SchedulerQueueState`, exclusive lock with no
    // proof or guard live, interrupts disabled, `TA_EXCL(queue_lock_)`, valid current `Thread`,
    // and initialized per-CPU `Scheduler`s) are required by this function's `# Safety` contract.
    let targets = unsafe { unblock_common(thread, UnblockType::Normal) };
    // SAFETY: `thread` is a valid pointer to `Thread`.
    let lock = unsafe { thread_get_lock(thread) };
    // SAFETY: `lock` is a valid pointer to `ChainLock` and was held by the caller.
    unsafe { (*lock).release(&token) };
    drop(trace);
    // SAFETY: `thread`'s lock was just released and `unblock_common` released every `queue_lock_`
    // it acquired. Per the caller's contract, `PerCpu::initialize_boot` has completed, the current
    // CPU has a live current `Thread` with an initialized preemption state, interrupts are
    // disabled, no `queue_lock_` is held, and either a preemption disable count is non-zero or the
    // finalized transaction satisfies `Scheduler::reschedule_mask`'s local-preemption contract.
    unsafe { Scheduler::reschedule_mask(targets.mask()) };
}

/// Expects to receive a list of threads, all of whose locks are currently
/// held. It will drop each thread's lock after successfully assigning it to a
/// scheduler.
///
/// # Safety
/// The caller must ensure that:
/// - `PerCpu::initialize_boot` has completed, per-CPU `Scheduler`s are initialized, and the
///   current CPU has a valid, live current [`Thread`] with an initialized preemption state.
/// - Every thread in `list` satisfies all preconditions of [`unblock_common`] (valid, initialized,
///   non-idle `Thread` not in any `RunQueue` or `SaveStateList`; no live Rust references to the
///   thread, its `SchedulerState`, or its `SchedulerQueueState`), with its lock held by an active,
///   finalized `ChainLockTransaction` (`TA_REQ(chainlock_transaction_token)`) and no
///   `ChainLockProof` or guard for it live. On return, `list` is drained empty solely via
///   `pop_back` (without calling mutable element accessors) and every listed thread's lock has
///   been released.
/// - Interrupts are disabled, and no scheduler's `queue_lock_` is held (`TA_EXCL(queue_lock_)`).
/// - Either local preemption is suppressed by a disable count
///   (`preempt_disable_count() > 0 || eager_resched_disable_count() > 0`), or after releasing all
///   locks for threads in `list` the active finalized transaction satisfies
///   `Scheduler::reschedule_mask`'s active-transaction local-preemption preconditions.
unsafe fn unblock_list_raw(mut list: Pin<&mut UnblockList>) {
    let trace = local_ktrace_begin_scope!(COMMON, "sched_unblock_list");
    // SAFETY: The caller guarantees an active `ChainLockTransaction` on the current CPU.
    let token = unsafe { ChainLockTransaction::assert_active() };
    ChainLockTransaction::active_ref(&token).assert_finalized();
    let mut reschedule_mask = 0;
    while let Some(thread) = list.as_mut().pop_back() {
        let thread = thread.as_ptr();
        // SAFETY: `thread` is a valid `Thread` popped from `list`.
        debug_assert!(!unsafe { Thread::is_idle_ptr(thread) });
        // SAFETY: `thread` is valid and its lock is held in `token`.
        let lock = unsafe { thread_get_lock(thread) };
        unsafe { (*lock).assert_acquired(&token) };
        // SAFETY: `thread` was popped from `list`, and this function's `# Safety` contract
        // forwards every `unblock_common` precondition (valid, initialized, non-idle, unqueued, no
        // live Rust references, exclusive lock with no live proof/guard, interrupts disabled,
        // `TA_EXCL(queue_lock_)`, valid current `Thread`, and initialized per-CPU `Scheduler`s).
        let targets = unsafe { unblock_common(thread, UnblockType::Normal) };
        reschedule_mask |= targets.mask();
        // SAFETY: `lock` is valid and held in `token`.
        unsafe { (*lock).release(&token) };
    }
    drop(trace);
    // SAFETY: Every unblocked thread's lock and every `queue_lock_` acquired by `unblock_common`
    // has been released. Per the caller's contract, `PerCpu::initialize_boot` has completed, the
    // current CPU has a live current `Thread` with an initialized preemption state, interrupts are
    // disabled, no `queue_lock_` is held, and either a preemption disable count is non-zero or the
    // finalized transaction satisfies `Scheduler::reschedule_mask`'s local-preemption contract.
    unsafe { Scheduler::reschedule_mask(reschedule_mask) };
}

/// Similar to `unblock`, except that it uses different target CPU selection
/// criteria to enable a "synchronous wake", if possible.
///
/// A synchronous wake is a sequence of operations where the current thread
/// wakes another thread, updates the woken thread's scheduling parameters, and
/// then blocks, such that, under compatible conditions, the woken thread
/// replaces the current thread as the actively running thread on the CPU in
/// the _same reschedule operation_. A correctly executed synchronous wake
/// optimizes queuing latency in synchronous wake-and-wait operations, such as
/// channel calls.
///
/// Due to the structure of run queues and wait queues, and their respective
/// locking protocols, a synchronous wake cannot be implemented as a single
/// scheduler operation. Instead, some variation of the following sequence of
/// operations must be executed to achieve the same effect:
///
/// 1. Prevent immediate rescheduling in step 2 using an appropriate mechanism,
///    or combination of mechanisms, for the use case (i.e. spinlock + irq
///    disable, preempt disable, eager resched disable).
/// 2. Unblock the target thread and place it on the same CPU as the current
///    thread, if possible.
/// 3. Update the target thread's scheduling parameters to transfer bandwidth
///    and/or urgency from the current to the target thread, if possible.
/// 4. Block the current thread and reschedule the local CPU, and remote CPU if
///    applicable.
///
/// This function implements step 2 of the synchronous wake sequence. Note that
/// the normal `unblock` may be used in place of this function without impacting
/// correctness. However, suboptimal task placement can occur at step 2 and
/// multiple reschedules may be necessary in steps 3 and 4.
///
/// # Safety
/// The caller must ensure that:
/// - `PerCpu::initialize_boot` has completed, per-CPU `Scheduler`s are initialized, and the
///   current CPU has a valid, live current [`Thread`] with an initialized preemption state.
/// - `thread` satisfies all preconditions of [`unblock_common`] (points to a valid, initialized,
///   non-idle `Thread` not in any scheduler `RunQueue` or `SaveStateList`; no live Rust references
///   to `thread`, its `SchedulerState`, or its `SchedulerQueueState`), with its lock held by an
///   active, finalized `ChainLockTransaction` (`TA_REQ(chainlock_transaction_token)`,
///   `TA_REL(thread->get_lock())`) and no `ChainLockProof` or guard for it live. On return, this
///   function has released `thread`'s lock.
/// - Interrupts are disabled, and no scheduler's `queue_lock_` is held (`TA_EXCL(queue_lock_)`).
/// - Either local preemption is suppressed by a disable count
///   (`preempt_disable_count() > 0 || eager_resched_disable_count() > 0`), or after releasing
///   `thread`'s lock the active finalized transaction satisfies `Scheduler::reschedule_mask`'s
///   active-transaction local-preemption preconditions.
unsafe fn unblock_synchronous_raw(thread: *mut Thread) {
    let trace = local_ktrace_begin_scope!(COMMON, "sched_unblock_sync");
    // SAFETY: The caller guarantees an active `ChainLockTransaction` on the current CPU.
    let token = unsafe { ChainLockTransaction::assert_active() };
    ChainLockTransaction::active_ref(&token).assert_finalized();
    // SAFETY: All `unblock_common` preconditions (same as `unblock_raw`) are required by this
    // function's `# Safety` contract.
    let targets = unsafe { unblock_common(thread, UnblockType::Synchronous) };
    // SAFETY: `thread` is valid.
    let lock = unsafe { thread_get_lock(thread) };
    // SAFETY: `lock` is valid and held by the caller.
    unsafe { (*lock).release(&token) };
    drop(trace);

    // If there was a power level change we need to account for, reschedule those CPUs. But do not
    // reschedule the target CPU, if it is the current CPU.
    let current_cpu = crate::arch_rs::curr_cpu_num();
    if targets.target_cpu == current_cpu {
        // SAFETY: `thread`'s lock and any `queue_lock_` acquired by `unblock_common` have been
        // released. Per the caller's contract, `PerCpu::initialize_boot` has completed, the
        // current CPU has a live current `Thread` with an initialized preemption state, interrupts
        // are disabled, no `queue_lock_` is held, and either a preemption disable count is
        // non-zero or the finalized transaction satisfies `Scheduler::reschedule_mask`'s
        // local-preemption contract.
        unsafe { Scheduler::reschedule_mask(targets.cpus_to_reschedule) };
    } else {
        // SAFETY: Same as the branch above (all `Scheduler::reschedule_mask` obligations are
        // discharged after releasing `thread`'s lock).
        unsafe { Scheduler::reschedule_mask(targets.mask()) };
    }
}

/// Used in the process of creation of the idle thread. It simply asserts that
/// the thread is (in fact) flagged as the idle thread, and that it has hard
/// affinity for exactly one CPU (its CPU). It then sets the thread to be ready,
/// and ensures that its `curr_cpu` state is correct.
///
/// # Safety
/// - `thread` must point to a valid idle `Thread` whose lock is held by an
///   active `ChainLockTransaction` (`TA_REQ(chainlock_transaction_token, idle_thread->get_lock())`).
/// - Interrupts must be disabled and `target_scheduler`'s `queue_lock_` must not
///   be held.
pub unsafe fn unblock_idle(thread: *mut Thread) {
    // SAFETY: `thread` is valid.
    debug_assert!(unsafe { Thread::is_idle_ptr(thread) });
    // SAFETY: `thread` is valid and its lock is held by the caller.
    let state_ptr = unsafe { Thread::scheduler_state_raw(thread) };
    // SAFETY: `thread`'s lock is held.
    let hard_affinity = unsafe { (*state_ptr).hard_affinity };
    debug_assert!(hard_affinity.count_ones() == 1);
    let target_cpu = hard_affinity.trailing_zeros() as CpuNum;
    // SAFETY: `target_cpu` is a valid CPU number from `hard_affinity`.
    let target_scheduler = unsafe { scheduler_get(target_cpu) };

    // SAFETY: `target_scheduler` is valid, interrupts are disabled, and
    // `queue_lock_` is not already held.
    let _guard = unsafe { QueueLockGuard::acquire(target_scheduler) };
    // SAFETY: `thread` is valid and both `thread`'s lock and `target_scheduler`'s
    // `queue_lock_` are held.
    unsafe {
        (*state_ptr).state = ThreadState::Ready;
        (*state_ptr).curr_cpu = target_cpu;
        (*target_scheduler).assert_in_scheduler(thread);
        let queue_state = &mut *Thread::scheduler_queue_state_raw(thread);
        queue_state.on_insert();
    }
}

/// Yields the current thread's remaining time slice if it is a fair thread
/// running in an eligible activation.
///
/// # Safety
///
/// The caller must ensure that:
/// - `current_thread` is the valid, live, non-idle [`Thread`] currently executing on this CPU
///   (`current_get()`) in `ThreadState::Running`, and its lock is the sole lock held by an
///   active, finalized `ChainLockTransaction`
///   (`TA_REQ(chainlock_transaction_token, current_thread->get_lock())`).
/// - Interrupts are disabled, no spinlocks or local `queue_lock_` are held on the current CPU,
///   and blocking is permitted (`!arch_rs::blocking_disallowed()`).
/// - No conflicting `ChainLockProof` or live Rust references to `current_thread` or its
///   lock-protected state are active across the call.
pub unsafe fn yield_thread(current_thread: *mut Thread) {
    let mut trace = local_ktrace_begin_scope!(COMMON, "sched_yield");
    debug_assert_eq!(current_thread, super::thread::current_get());
    // SAFETY: `current_thread` is valid.
    debug_assert!(!unsafe { Thread::is_idle_ptr(current_thread) });

    // `current_thread` is running on this CPU with interrupts disabled and its lock held, so no
    // other CPU can write its `effective_profile` or `start_time`, while another CPU holding only
    // `queue_lock_` (for example, `dump_to`) may concurrently read them via raw pointers. Project
    // fields through the raw pointer rather than forming `&mut SchedulerState`, and defer expiring
    // `time_slice_used_ns` until `reschedule_common` holds `queue_lock_`.
    // SAFETY: `current_thread` is valid and its lock is held exclusively by the caller.
    let (is_fair, start_time) = unsafe {
        let state_ptr = Thread::scheduler_state_raw(current_thread);
        let is_fair = SchedulerState::profile_ref(state_ptr).effective_profile().is_fair();
        (is_fair, (*state_ptr).start_time)
    };
    if is_fair {
        // If the thread is running in an eligible activation, expire the time slice
        // to push it into the next activation, potentially allowing other eligible
        // threads to run. However, if the start time is in the future, this thread
        // is running because there were no other eligible fair threads to run and
        // the eligible time was snapped forward. In that case, avoid pushing the
        // activation further into the future.
        let now = SchedTime::from_raw(crate::platform_rs::timer::current_mono_time().0);
        if start_time < now {
            let current_cpu = crate::arch_rs::curr_cpu_num();
            // SAFETY: `current_cpu` is a valid CPU number.
            let sched = unsafe { scheduler_get(current_cpu) };
            // SAFETY: `sched` and `current_thread` are valid, and `current_thread`'s
            // lock is the sole lock held in the active `ChainLockTransaction` with no
            // conflicting `ChainLockProof` or live borrow of its lock-protected state.
            unsafe {
                (*sched).reschedule_common(
                    current_thread,
                    trace.as_erased(),
                    RescheduleTimeslice::Expire,
                );
            }
        }
    }
}

/// No chainlocks should be held when calling `preempt`. The thread's lock will
/// be obtained unconditionally in the process.
///
/// If holding a spinlock, the preemption will be deferred via self-IPI until
/// all spinlocks are released and interrupts are re-enabled.
///
/// # Safety
///
/// The caller must ensure that:
/// - The current CPU has a valid, live current [`Thread`] (`current_get()`) in
///   `ThreadState::Running`, and blocking is permitted (`!arch_rs::blocking_disallowed()`).
/// - No `ChainLockTransaction` (`TA_EXCL(chainlock_transaction_token)`), thread lock, or local
///   `queue_lock_` is held on the current CPU.
/// - No conflicting Rust references to the current `Thread` or its `SchedulerState` are live
///   across the call.
pub unsafe fn preempt(preempt_type: PreemptType) {
    let current_thread = super::thread::current_get();
    // SAFETY: `current_thread` is the current CPU's active thread.
    let lock = unsafe { &*thread_get_lock(current_thread) };
    single_chain_lock_guard!(_guard, IRQ_SAVE_OPTION, lock, clt_tag!("Scheduler::Preempt"));
    // SAFETY: `current_thread` is valid and `_guard` holds its lock as the sole
    // lock in the active `ChainLockTransaction` with no `ChainLockProof` live.
    unsafe {
        preempt_locked(current_thread, preempt_type);
    }
}

/// Preempts `current_thread` while its lock is already held.
///
/// # Safety
/// - `current_thread` must be the current CPU's active thread, and its lock
///   must be the sole lock held by an active, finalized `ChainLockTransaction`
///   (`TA_REQ(chainlock_transaction_token, current_thread->get_lock())`), with no
///   conflicting `ChainLockProof` or live borrow of `current_thread`'s
///   lock-protected state.
/// - Interrupts must be disabled and the current CPU's `queue_lock_` must not be held.
unsafe fn preempt_locked(current_thread: *mut Thread, preempt_type: PreemptType) {
    let mut trace = local_ktrace_begin_scope!(
        COMMON,
        "sched_preempt",
        "type" => preempt_type_to_str(preempt_type),
    );
    let current_cpu = crate::arch_rs::curr_cpu_num();
    // If any spinlocks are held, we can't immediately reschedule. Instead, send
    // this CPU a reschedule IPI that will fire once the last spinlock has been
    // released and interrupts have been re-enabled.
    if crate::arch_rs::ops::num_spinlocks_held() > 0 {
        // SAFETY: `current_thread` is valid.
        unsafe {
            (*Thread::preemption_state_ptr(current_thread))
                .preempts_pending_add(cpu_num_to_mask(current_cpu));
        }
        super::mp::reschedule_self();
        return;
    }

    #[cfg(debug_assertions)]
    {
        // SAFETY: `current_thread` is valid and running on this CPU with its lock held; project
        // individual fields through the raw pointer to avoid forming `&SchedulerState`.
        unsafe {
            let state_ptr = Thread::scheduler_state_raw(current_thread);
            debug_assert_eq!((*state_ptr).curr_cpu, current_cpu);
            debug_assert_eq!((*state_ptr).last_cpu, (*state_ptr).curr_cpu);
            debug_assert_eq!((*state_ptr).state, ThreadState::Running);
        }
    }

    // SAFETY: `current_cpu` is a valid CPU number.
    let sched = unsafe { scheduler_get(current_cpu) };
    // SAFETY: `sched` and `current_thread` are valid, and `current_thread`'s lock
    // is the sole lock held in the active `ChainLockTransaction` with no
    // conflicting `ChainLockProof` or live borrow of its lock-protected state.
    unsafe {
        (*sched).reschedule_common(current_thread, trace.as_erased(), RescheduleTimeslice::Keep);
    }
}

/// Reschedules the current CPU if preemption is enabled and no spinlocks are held.
///
/// # Safety
///
/// The caller must ensure that:
/// - `current_thread` is the valid, live [`Thread`] currently executing on this CPU
///   (`current_get()`) in `ThreadState::Running`, and its lock is the sole lock held by an
///   active, finalized `ChainLockTransaction`
///   (`TA_REQ(chainlock_transaction_token, current_thread->get_lock())`).
/// - Interrupts are disabled, the current CPU's `queue_lock_` is not held, and (when preemption is
///   enabled) blocking is permitted (`!arch_rs::blocking_disallowed()`).
/// - No conflicting `ChainLockProof` or live Rust references to `current_thread` or its
///   lock-protected state are active across the call.
pub unsafe fn reschedule(current_thread: *mut Thread) {
    let mut trace = local_ktrace_begin_scope!(COMMON, "sched_reschedule");
    debug_assert!(current_thread == super::thread::current_get());
    let current_cpu = crate::arch_rs::curr_cpu_num();
    // SAFETY: `current_thread` is valid.
    let ps = unsafe { &*Thread::preemption_state_ptr(current_thread) };
    let preempt_enabled = ps.evaluate_timeslice_extension();
    // Pend the preemption rather than rescheduling if preemption is disabled.
    if !preempt_enabled {
        ps.preempts_pending_add(cpu_num_to_mask(current_cpu));
        return;
    }

    // If any spinlocks are held, we can't immediately reschedule. Instead, send
    // this CPU a reschedule IPI that will fire once the last spinlock has been
    // released and interrupts have been re-enabled.
    if crate::arch_rs::ops::num_spinlocks_held() > 0 {
        ps.preempts_pending_add(cpu_num_to_mask(current_cpu));
        super::mp::reschedule_self();
        return;
    }

    #[cfg(debug_assertions)]
    {
        // SAFETY: `current_thread` is valid and running on this CPU with its lock held; project
        // individual fields through the raw pointer to avoid forming `&SchedulerState`.
        unsafe {
            let state_ptr = Thread::scheduler_state_raw(current_thread);
            debug_assert_eq!((*state_ptr).curr_cpu, current_cpu);
            debug_assert_eq!((*state_ptr).last_cpu, (*state_ptr).curr_cpu);
        }
    }

    // SAFETY: `current_cpu` is a valid CPU number.
    let sched = unsafe { scheduler_get(current_cpu) };
    // SAFETY: `sched` and `current_thread` are valid, and `current_thread`'s lock
    // is the sole lock held in the active `ChainLockTransaction` with no
    // conflicting `ChainLockProof` or live borrow of its lock-protected state.
    unsafe {
        (*sched).reschedule_common(current_thread, trace.as_erased(), RescheduleTimeslice::Keep);
    }
}

/// Internal reschedule entry point used for initial thread startup, suspension, and exit.
///
/// On return, `current_thread`'s lock has been re-acquired as the sole lock in the active,
/// finalized `clt_token`, with interrupts still disabled.
///
/// # Safety
///
/// - `current_thread` must be the current CPU's active thread (`current_get()`), in a valid
///   reschedule-entry [`ThreadStateKind`](crate::kernel::scheduler_state::ThreadStateKind)
///   (not `Initial` or `Ready`), and its lock must be the sole lock held by the active, finalized
///   `ChainLockTransaction` `clt_token`
///   (`TA_REQ(chainlock_transaction_token, current_thread->get_lock())`), with no conflicting
///   `ChainLockProof` or live borrow of `current_thread` or its lock-protected state.
/// - Interrupts must be disabled, `num_spinlocks_held() == 0` (including the current CPU's
///   `queue_lock_`), and `!blocking_disallowed()`.
#[inline]
pub unsafe fn reschedule_internal(
    current_thread: *mut Thread,
    clt_token: &ChainLockTransactionToken,
) {
    assert_transaction_active(clt_token);
    // SAFETY: Forwarded from the caller.
    unsafe { reschedule_internal_raw(current_thread) };
}

/// Internal reschedule entry point used for initial thread startup, suspension, and exit.
///
/// # Safety
/// - `current_thread` must be the current CPU's active thread (`current_get()`), in a valid
///   reschedule-entry state (not `Initial` or `Ready`), and its lock must be the sole lock held
///   by an active, finalized `ChainLockTransaction`
///   (`TA_REQ(chainlock_transaction_token, current_thread->get_lock())`), with no conflicting
///   `ChainLockProof` or live borrow of `current_thread`'s lock-protected state.
/// - Interrupts must be disabled, `num_spinlocks_held() == 0` (including the current CPU's
///   `queue_lock_`), and `!blocking_disallowed()`.
unsafe fn reschedule_internal_raw(current_thread: *mut Thread) {
    let mut trace = local_ktrace_begin_scope!(COMMON, "sched_resched_internal");
    let current_cpu = crate::arch_rs::curr_cpu_num();
    // SAFETY: `current_cpu` is a valid CPU number.
    let sched = unsafe { scheduler_get(current_cpu) };
    // SAFETY: `sched` and `current_thread` are valid, and `current_thread`'s lock
    // is the sole lock held in the active `ChainLockTransaction` with no
    // conflicting `ChainLockProof` or live borrow of its lock-protected state.
    unsafe {
        (*sched).reschedule_common(current_thread, trace.as_erased(), RescheduleTimeslice::Keep);
    }
}

impl Scheduler {
    /// Initializes a thread's scheduler state.
    ///
    /// See the comment in [`create_etc`](crate::kernel::thread::create_etc) for why
    /// `initialize_thread` does not take a stance on whether or not we should be in an
    /// active chain-lock transaction. On the surface, demanding that we hold a thread's
    /// lock without also demanding that we also be involved in an active chain-lock
    /// transaction is an apparent contradiction of some fundamental invariants (how can a
    /// chain lock be held without being in a transaction?), but when used from
    /// [`create_etc`](crate::kernel::thread::create_etc) (or `initialize_first_thread`),
    /// it is sound.
    ///
    /// # Safety
    /// - `thread` must point to a valid `Thread` to which the caller has exclusive access
    ///   before the thread is associated with any scheduler or wait queue: either it holds
    ///   the thread's lock (`TA_REQ(thread->get_lock())`), or it owns the thread while
    ///   constructing it, before the thread is published to any list, scheduler, or wait
    ///   queue (as [`create_etc`](crate::kernel::thread::create_etc) does).
    #[inline]
    pub unsafe fn initialize_thread(thread: *mut Thread, profile: &BaseProfile) {
        let expected_runtime_ns = if profile.is_fair() {
            K_MINIMUM_FAIR_CAPACITY
        } else {
            profile.deadline().capacity_ns
        };
        // SAFETY: `thread` is valid, so `state_ptr` points to its `SchedulerState`, and
        // the caller has exclusive access to `thread` before the thread is visible
        // elsewhere. Initializing in place avoids a stack temporary of the whole state.
        unsafe {
            let state_ptr = Thread::scheduler_state_raw(thread);
            state_ptr.write(SchedulerState::new(*profile));
            (*state_ptr).expected_runtime_ns = expected_runtime_ns;
        }
    }

    /// Initializes the first thread to run on the current CPU. Called from
    /// `construct_first_thread`, this function will initialize the thread's
    /// scheduler state, then mark the thread as being "active" in its CPU's
    /// scheduler.
    ///
    /// # Safety
    /// - `thread` must point to the current CPU's newly constructed initial
    ///   `Thread`, and either an active `ChainLockTransaction` holds its lock
    ///   exclusively (`TA_REQ(chainlock_transaction_token, thread->get_lock())`)
    ///   or this runs single-threaded on CPU 0 during early boot before global
    ///   constructors or secondary CPUs exist (matching [`Self::initialize_thread`]).
    /// - Interrupts must be disabled and the current CPU's `queue_lock_` must not
    ///   already be held (`TA_EXCL(queue_lock_)`).
    pub unsafe fn initialize_first_thread(thread: *mut Thread) {
        let current_cpu = crate::arch_rs::curr_cpu_num();

        // Construct our scheduler state and assign a "priority".
        let base_profile = BaseProfile::new_fair(HIGHEST_PRIORITY);
        // SAFETY: `thread` is valid and its lock is held exclusively by the caller.
        unsafe { Self::initialize_thread(thread, &base_profile) };

        // Fill out other details about the thread, making sure to assign it to the
        // current CPU with hard affinity.
        // SAFETY: `thread` is valid and `initialize_thread` initialized its
        // `SchedulerState` above under `thread`'s lock, which is still held.
        let (weight, expected_runtime_ns) = unsafe {
            let state_ptr = Thread::scheduler_state_raw(thread);
            (*state_ptr).state = ThreadState::Running;
            (*state_ptr).curr_cpu = current_cpu;
            (*state_ptr).last_cpu = current_cpu;
            (*state_ptr).hard_affinity = cpu_num_to_mask(current_cpu);
            (
                SchedulerState::profile_ref(state_ptr).effective_profile().weight,
                (*state_ptr).expected_runtime_ns,
            )
        };

        // Finally, make sure that the thread is the active thread for the scheduler,
        // and that the `weight_total` bookkeeping is accurate.
        // SAFETY: `current_cpu` is valid, interrupts are disabled, `queue_lock_` is
        // not already held, and `thread`'s lock is held exclusively.
        unsafe {
            let scheduler_ptr = scheduler_get(current_cpu);
            let _queue_guard = QueueLockGuard::acquire(scheduler_ptr);
            let scheduler = &*scheduler_ptr;

            scheduler.assert_in_scheduler(thread);

            let queue_state = &mut *Thread::scheduler_queue_state_raw(thread);
            queue_state.on_insert();
            scheduler.set_active_thread(thread);

            let mut weight_total = scheduler.weight_total();
            weight_total += weight;
            debug_assert!(weight_total.raw_value() > 0);
            scheduler.set_weight_total(weight_total);

            let runnable_task_count = scheduler.runnable_task_count();
            scheduler.set_runnable_task_count(runnable_task_count + 1);
            scheduler.update_total_expected_runtime(expected_runtime_ns);
        }
    }

    /// Removes the impact of a CPU's first thread from the scheduler's bookkeeping.
    ///
    /// During initial startup, threads are not _really_ being scheduled, yet they
    /// can still do things like obtain locks and block, resulting in profile
    /// inheritance. In order to hold the scheduler's bookkeeping invariants, we
    /// assign these threads a fair weight, and include it in the total fair weight
    /// tracked by the scheduler instance. When the thread either becomes the idle
    /// thread (as the boot CPU first thread does), or exits (as secondary CPU first
    /// threads do), it is important that we remove this weight from the total
    /// bookkeeping. However, this is not as simple as just changing the thread's
    /// weight via `change_weight`, as idle threads are special cases who contribute
    /// no weight to the total.
    ///
    /// So, this small function simply fixes up the bookkeeping before allowing the
    /// thread to move on to become the idle thread (boot CPU), or simply exiting
    /// (secondary CPU).
    ///
    /// # Safety
    /// - `thread` must point to the current CPU's active first `Thread`, and its
    ///   lock must be held in an active `ChainLockTransaction`
    ///   (`TA_REQ(chainlock_transaction_token, thread->get_lock())`).
    /// - Interrupts must be disabled and the current CPU's `queue_lock_` must not
    ///   already be held (`TA_EXCL(queue_lock_)`).
    pub unsafe fn remove_first_thread(thread: *mut Thread) {
        let current_cpu = crate::arch_rs::curr_cpu_num();
        // SAFETY: `current_cpu` and `thread` are valid, and `thread`'s lock is held.
        let (scheduler_ptr, state_ptr) =
            unsafe { (scheduler_get(current_cpu), Thread::scheduler_state_raw(thread)) };

        // Since this is becoming an idle thread, it must have been one of the CPU's
        // first threads. It should already be bound to this core with hard affinity.
        // Assert this.
        // SAFETY: `thread`'s lock is held exclusively by the caller.
        unsafe {
            debug_assert_eq!((*state_ptr).last_cpu, current_cpu);
            debug_assert_eq!((*state_ptr).curr_cpu, current_cpu);
            debug_assert_eq!((*state_ptr).hard_affinity, cpu_num_to_mask(current_cpu));
        }

        // SAFETY: `scheduler_ptr` is valid, interrupts are disabled, `queue_lock_` is
        // not already held, and `thread`'s lock is held exclusively. `queue_state`
        // (`SchedulerQueueState`) and `state` (`SchedulerState`) are disjoint fields
        // of `Thread`.
        unsafe {
            let _queue_guard = QueueLockGuard::acquire(scheduler_ptr);
            let scheduler = &*scheduler_ptr;

            scheduler.assert_in_scheduler(thread);

            let idle_profile = {
                let queue_state = &mut *Thread::scheduler_queue_state_raw(thread);
                let state = &*state_ptr;
                // We are becoming the idle thread. We should currently be running with a
                // fair (not deadline) profile, and we should not be holding any locks
                // (therefore, we should not be inheriting any profile pressure).
                debug_assert!(state.base_profile().is_fair());
                debug_assert_eq!(state.inherited_profile_values().total_weight.raw_value(), 0);
                debug_assert_eq!(
                    state.inherited_profile_values().uncapped_utilization.raw_value(),
                    0
                );

                // We should also be the currently active thread on this core, but no
                // longer. We are about to either exit, or `unblock_idle`.
                debug_assert_eq!((*scheduler.state.get()).active_thread, thread);
                debug_assert!(scheduler.runnable_task_count() > 0);

                queue_state.on_remove(INVALID_CPU); // Set active to false.
                scheduler.set_active_thread(core::ptr::null_mut());

                let mut weight_total = scheduler.weight_total();
                weight_total -= state.effective_profile().weight;
                debug_assert!(weight_total.raw_value() >= 0);
                scheduler.set_weight_total(weight_total);

                let runnable_task_count = scheduler.runnable_task_count();
                scheduler.set_runnable_task_count(runnable_task_count - 1);

                let delta = SchedDuration::from_raw(-state.expected_runtime_ns.raw_value());
                scheduler.update_total_expected_runtime(delta);

                BaseProfile::new_fair_with_weight(
                    SchedulerState::convert_priority_to_weight(IDLE_PRIORITY),
                    state.base_profile().inheritable,
                )
            };
            // SAFETY: `thread`'s lock and `scheduler`'s `queue_lock_` are held, `thread` is
            // unlinked, and `queue_state` and `state` above have been dropped.
            SchedulerState::apply_thread_profile_update(thread, ProfileUpdate::Base(&idle_profile));
        }
    }
}

/// `fmt::Write` adapter around a `*mut libc::stdio::FILE` that invokes [`libc::stdio::FILE::write_raw`]
/// without forming an exclusive `&mut FILE` reference over globally shared `FILE`s like `gStdout`.
struct RawFileWriter(*mut libc::stdio::FILE);

impl core::fmt::Write for RawFileWriter {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        // SAFETY: Construction of `RawFileWriter` in `dump_header`, `dump_thread`,
        // `dump_active_thread_locked`, and `dump_fair_starvation` requires `self.0` to point to a
        // valid, initialized `FILE` whose `write` callback is sound to invoke for the duration of
        // the call.
        if unsafe { libc::stdio::FILE::write_raw(self.0, s.as_bytes()) } < 0 {
            Err(core::fmt::Error)
        } else {
            Ok(())
        }
    }
}

/// Emits the starting per-domain power counters (`kernel:power` `CpuMask`), legacy per-CPU
/// processing rate (`kernel:power` `Rate`), and constant (deadline) demand
/// (`kernel:sched-demand-deadline` `Demand:Constant`) of every active CPU.
///
/// The scheduler otherwise emits these counters only when they change, so a trace would have no
/// value for a domain or CPU until its first change. KTrace calls this when a trace session starts
/// or changes categories, so each counter has a known value from the start of the trace.
///
/// Must be called with interrupts enabled and no scheduler `queue_lock_` held.
pub fn report_starting_cpu_counters() {
    let trace_power = ktrace::category_enabled!("kernel:power");
    let trace_demand = ktrace::category_enabled!("kernel:sched-demand-deadline");
    if !(trace_power || trace_demand) {
        return;
    }

    if trace_power {
        power::report_starting_power_domains();
    }

    // This runs `report` on each CPU in an IPI. It emits that CPU's `Rate` and `Demand:Constant`
    // trace events, timestamped before the values are read. This protects against a value that
    // changes concurrently being emitted with a later timestamp than the change's own event,
    // making the old value look current:
    //
    // - `Rate` changes either during the CPU's own reschedule (`update_processing_rate`, which
    //   timestamps its event after storing `exported_processing_rate`, with interrupts disabled so
    //   the IPI runs strictly before or after) or remotely in `update_active_power_level_inner`
    //   while this CPU is idle (which timestamps its `Rate` event after storing
    //   `exported_processing_rate`, so in practice it sorts after an event emitted here with the
    //   old value).
    // - `Demand:Constant` can change from another CPU, but its event is timestamped after the new
    //   value is stored, so in practice it sorts after an event emitted here with the old value.
    let report = || {
        let ts = ktrace::KTrace::timestamp();
        let cpu = crate::arch_rs::curr_cpu_num();
        // SAFETY: `cpu` is the current CPU, so it is less than `PerCpu::processor_count()`, and
        // the `exported_*` fields are atomic shadow values that are safe to read without the
        // scheduler's lock.
        let (rate, utilization) = unsafe {
            let state = (*scheduler_get(cpu)).state.get();
            (
                SchedProcessingRate::from_raw((*state).exported_processing_rate.load()),
                SchedUtilization::from_raw((*state).exported_deadline_utilization.load()),
            )
        };
        ktrace::cpu_counter_timestamp!(
            "kernel:power",
            "Rate",
            ts,
            cpu as u64,
            "CPU" => Scheduler::round_1000(rate)
        );
        ktrace::cpu_counter_timestamp!(
            "kernel:sched-demand-deadline",
            "Demand:Constant",
            ts,
            cpu as u64,
            "CPU" => Scheduler::round_1000(utilization)
        );
    };
    // SAFETY: `MpIpiTarget::Mask` does not require interrupts to be disabled on the calling CPU.
    unsafe { super::mp::sync_exec(super::mp::MpIpiTarget::Mask, peek_active_mask(), report) };
}

/// Blocks `current_thread` in the scheduler.
///
/// The scheduler drops `current_thread`'s lock during the context switch and reacquires it
/// before returning when `current_thread` becomes runnable again.
///
/// # Safety
///
/// The caller must ensure that (as required by `Scheduler::reschedule_common`):
/// - `current_thread.owner()` is the currently executing [`Thread`] on the current CPU in a
///   blocked state (`Blocked`, `BlockedReadLock`, or `Sleeping`), with no conflicting mutable
///   references to its `SchedulerState`, and blocking is permitted in the current context (no
///   spinlocks held and blocking not disallowed).
/// - Interrupts are disabled, and no scheduler's `queue_lock_` is held (`TA_EXCL(queue_lock_)`).
/// - The active transaction `clt_token` is finalized with `current_thread.owner().lock()` as the
///   only held chain lock (`TA_REQ(chainlock_transaction_token, current_thread->get_lock())`).
#[inline]
pub unsafe fn block(
    current_thread: &mut ChainLockProof<'_, Thread>,
    clt_token: &ChainLockTransactionToken,
) {
    assert_transaction_active(clt_token);
    let mut trace = local_ktrace_begin_scope!(COMMON, "sched_block");
    let current_thread_ptr = current_thread.owner().as_raw();
    debug_assert_eq!(current_thread_ptr, super::thread::current_get());
    current_thread.owner().assert_canary();
    debug_assert!(current_thread.state() != ThreadState::Running);
    // SAFETY: Interrupts are disabled and `current_thread_ptr` is the locked current thread on
    // this CPU with `queue_lock_` not held, `clt_token` finalized with its lock as the only
    // held chain lock, and the `&mut ChainLockProof` borrow ensuring no conflicting
    // `ChainLockProof` or `KCell` borrow is live across the call.
    unsafe {
        let sched = scheduler_get(crate::arch_rs::curr_cpu_num());
        (*sched).reschedule_common(
            current_thread_ptr,
            trace.as_erased(),
            RescheduleTimeslice::Keep,
        );
    }
}

/// Finishes unblocking `thread`, placing it into a compatible scheduler's run queue, releasing
/// its lock, and rescheduling if needed/permitted.
///
/// Takes `thread` by raw pointer so that no reference to it need be live across the release of its
/// lock, after which a woken thread may exit and be freed by another CPU before this call
/// returns.
///
/// # Safety
///
/// The caller must ensure that:
/// - `thread` points to a live, non-idle `Thread` whose lock is held by the active, finalized
///   transaction, with no `&mut Thread`, guard, or proof for it live, and no `&Thread` live unless
///   the caller otherwise keeps the thread alive; this call takes over releasing `thread`'s lock.
/// - The thread is not running and is in no run queue or wait queue (an initial or suspended
///   thread, or a blocked thread that has been dequeued from its wait queue).
/// - `thread` is not dereferenced after this call unless the caller otherwise keeps the thread
///   alive.
/// - `PerCpu::initialize_boot` has completed and the current CPU has a valid, live current
///   [`Thread`] with an initialized preemption state.
/// - Interrupts are disabled, and either local preemption is disabled via a disable count
///   (`preempt_disable_count() > 0 || eager_resched_disable_count() > 0`) or `thread`'s lock is
///   the sole `ChainLock` held by the active transaction (with `current_thread` in
///   `ThreadState::Running`, `!arch_rs::blocking_disallowed()` when `num_spinlocks_held() == 0`,
///   `peek_is_active(arch_rs::curr_cpu_num())` when `num_spinlocks_held() > 0`, and no conflicting
///   `ChainLockProof` or live reference to `current_thread` or its lock-protected state).
/// - No scheduler's `queue_lock_` is held (`TA_EXCL(queue_lock_)`).
#[inline(always)]
pub unsafe fn unblock(thread: ThreadPtr, clt_token: &ChainLockTransactionToken) {
    assert_transaction_active(clt_token);
    // SAFETY: Forwarded from the caller (valid non-idle `thread`, held lock in a finalized
    // transaction with no conflicting reference/guard/proof, live current thread after
    // `PerCpu::initialize_boot`, disabled interrupts, no `queue_lock_`, and either a non-zero
    // preemption disable count or `reschedule_mask`'s local-preemption preconditions).
    unsafe {
        unblock_raw(thread.as_raw());
    }
}

/// Like [`unblock`] (places `thread` into a scheduler's run queue and releases its lock), but
/// uses target CPU selection criteria that enable a "synchronous wake", if possible; local
/// rescheduling is deferred rather than performed here.
///
/// # Safety
///
/// As [`unblock`].
#[inline(always)]
pub unsafe fn unblock_synchronous(thread: ThreadPtr, clt_token: &ChainLockTransactionToken) {
    assert_transaction_active(clt_token);
    // SAFETY: Forwarded from the caller (same `unblock` preconditions as `unblock_raw`).
    unsafe {
        unblock_synchronous_raw(thread.as_raw());
    }
}

/// Finishes unblocking all threads in `list`, placing each into a compatible scheduler's run
/// queue, releasing its lock, and rescheduling if needed/permitted.
///
/// `list` is drained and left empty on return.
///
/// # Safety
///
/// The caller must ensure that:
/// - Every [`Thread`] in `list` is a non-idle blocked thread that has been dequeued from its wait
///   queue, has its lock held in the active transaction (marked as needing release via
///   `mark_released` / `assert_acquired`), and is ready to be placed into a scheduler run queue
///   (passing ownership of releasing each thread's lock to the scheduler), with no
///   `ChainLockProof` or guard for it live.
/// - `PerCpu::initialize_boot` has completed and the current CPU has a valid, live current
///   [`Thread`] with an initialized preemption state.
/// - The active transaction is finalized.
/// - Interrupts are disabled, and no scheduler's `queue_lock_` is held (`TA_EXCL(queue_lock_)`).
/// - Either local preemption is disabled via a disable count
///   (`preempt_disable_count() > 0 || eager_resched_disable_count() > 0`), or after releasing all
///   locks for threads in `list` the active transaction holds 0 locks (or only `current_thread`'s)
///   and `current_thread` is in `ThreadState::Running` with `!arch_rs::blocking_disallowed()` when
///   `num_spinlocks_held() == 0` (`peek_is_active(arch_rs::curr_cpu_num())` when
///   `num_spinlocks_held() > 0`) and no conflicting `ChainLockProof` or live reference to
///   `current_thread` or its lock-protected state.
#[inline]
pub unsafe fn unblock_list(
    list: Pin<&mut ThreadUnblockList>,
    clt_token: &ChainLockTransactionToken,
) {
    assert_transaction_active(clt_token);
    // SAFETY:
    // - `unblock_list_raw` only pops elements via `pop_back`; it neither inserts elements nor
    //   calls mutable element accessors (`front_mut`, `iter_mut`, etc.) on the underlying
    //   `UnblockList`.
    // - Forwarded from the caller: every thread in `list` is a valid, non-idle `Thread` with its
    //   lock held in the finalized active transaction, `PerCpu::initialize_boot` has completed
    //   with a live current thread, interrupts are disabled, no `queue_lock_` is held, and either
    //   a non-zero preemption disable count or `reschedule_mask`'s local-preemption preconditions
    //   hold.
    unsafe {
        unblock_list_raw(list.as_list());
    }
}
