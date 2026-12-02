// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::idle_power_thread::State as IdlePowerThreadState;
use super::owned_wait_queue::{OwnedWaitQueue, ThreadUnblockList};
use super::percpu::PerCpu;
use super::relaxed_atomic::{RelaxedAtomicI64, RelaxedAtomicU64};
use super::scheduler_state::{
    HIGHEST_PRIORITY, IDLE_PRIORITY, LOWEST_PRIORITY, ThreadStateKind as ThreadState,
};
use super::stats::CpuStats;
use super::thread::{MigrateStage, SaveStateList, Thread, ThreadName, ThreadPtr, UnblockList};
use super::types::{
    AtomicCpuMask, CPU_MASK_ALL, INVALID_CPU, cpu_mask_t as CpuMask, cpu_num_t as CpuNum,
    cpu_num_to_mask, remove_cpu_from_mask,
};
use super::wait_queue::WaitQueueBase;
use crate::counters::define_kcounter;
use crate::kconcurrent::{
    Action, AllowFinalized, ChainLock, ChainLockGuard, ChainLockProof, ChainLockTransaction,
    ChainLockTransactionToken, DONE, IRQ_SAVE_OPTION, NO_IRQ_SAVE_OPTION, RecordBackoff,
    SavedState, TransactionResult, assert_transaction_active, clt_tag, single_chain_lock_guard,
};
use crate::ktrace::OptionalKTraceScope;
use crate::platform_rs::timer::InstantMono;
#[cfg(ktest)]
use crate::power_management::PowerDomain;
use crate::power_management::{
    ControlInterface, PowerDomainSet, PowerLevelUpdateRequest, PowerState,
};
use crate::{flow_id, ktrace};
use core::fmt::Write;
use core::mem::MaybeUninit;
use core::pin::Pin;
use core::ptr::NonNull;
#[cfg(ktest)]
use fbl::RefPtr;
use fbl::{
    Cursor, DefaultObjectTag, TrackingSize, WavlTree, WavlTreeAugmentedInvariantObserver,
    WavlTreeAugmentedInvariantObserverTraits, WavlTreeContainable, WavlTreeKeyable, WavlTreeNode,
};
use ffl::{FastFixed, Fixed};
use zx_status::Status;

/// Logs the critical deadline utilization warning emitted by `Scheduler::insert`.
///
/// Kept out of line and cold so that the formatting state does not occupy the
/// stack frame of the hot insert path.
#[cold]
#[inline(never)]
fn warn_critical_deadline_utilization_exceeded(utilization: SchedUtilization, cpu: CpuNum) {
    debug::dprintf!(
        CRITICAL,
        "SCHEDULER WARNING: Critical deadline utilization ({}) exceeds limit ({}) on CPU {}\n",
        utilization,
        K_CPU_UTILIZATION_LIMIT,
        cpu,
    );
}

/// Reports a fair thread whose activation window is empty or inverted when its
/// bandwidth is adjusted (https://fxbug.dev/578020457); see
/// `Scheduler::adjust_fair_bandwidth`. Rate limited to one report per second so
/// a recurring corruption cannot flood the log.
///
/// # Safety
/// `thread` must point to a valid `Thread`.
#[cold]
#[inline(never)]
unsafe fn warn_fair_invalid_period(
    thread: *const Thread,
    state: &SchedulerState,
    cpu: CpuNum,
    now: SchedTime,
) {
    // Relaxed suffices: `LAST_LOG_TIME_NS` only gates the diagnostic rate limit
    // and does not synchronize any other memory access. Zero means no report has
    // been made yet, so a report in the first second after boot is not suppressed.
    static LAST_LOG_TIME_NS: core::sync::atomic::AtomicI64 = core::sync::atomic::AtomicI64::new(0);
    let last_ns = LAST_LOG_TIME_NS.load(core::sync::atomic::Ordering::Relaxed);
    if (last_ns != 0 && now.raw_value() - last_ns < sched_s(1).raw_value())
        || LAST_LOG_TIME_NS
            .compare_exchange(
                last_ns,
                now.raw_value(),
                core::sync::atomic::Ordering::Relaxed,
                core::sync::atomic::Ordering::Relaxed,
            )
            .is_err()
    {
        return;
    }
    // SAFETY: `thread` is valid per the caller's contract.
    let (name, tid) = unsafe { (thread_name(thread), Thread::tid_ptr(thread)) };
    debug::dprintf!(
        CRITICAL,
        "SCHEDULER WARNING: fair thread {} (tid {}) has an invalid activation window on CPU {} \
         (start {} finish {} slice {} used {} last_cpu {} now {}); starting a new activation\n",
        name,
        tid,
        cpu,
        state.start_time.raw_value(),
        state.finish_time.raw_value(),
        state.time_slice_ns.raw_value(),
        state.time_slice_used_ns.raw_value(),
        state.last_cpu,
        now.raw_value(),
    );
}

/// Reports a thread with no CPU available to run on; see `Scheduler::find_target_cpu`.
///
/// Kept out of line and cold so that the formatting state does not occupy the
/// stack frame of the hot wakeup path.
///
/// # Safety
/// `thread` must point to a valid `Thread`.
#[cold]
#[inline(never)]
unsafe fn panic_no_available_cpu(
    thread: *const Thread,
    hard_affinity: CpuMask,
    soft_affinity: CpuMask,
    active_mask: CpuMask,
) -> ! {
    panic!(
        "thread={} affinity={:#x} soft_affinity={:#x} active={:#x} idle={:#x} \
         arch_ints_disabled={}",
        // SAFETY: `thread` is valid per the caller's contract.
        unsafe { thread_name(thread) },
        hard_affinity,
        soft_affinity,
        active_mask,
        peek_idle_mask(),
        crate::arch_rs::ints_disabled(),
    );
}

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
        ThreadName::empty()
    } else {
        // SAFETY: `thread` is non-null and valid per the caller's contract.
        unsafe { Thread::name_copy_ptr(thread) }
    }
}

// Counts the number of times we set the preemption timer to fire at a point
// that's prior to the time at which the CPU last entered the scheduler.  See
// also the comment where this counter is used.
define_kcounter!(COUNTER_PREEMPT_PAST, "scheduler.preempt_past", Sum);

// Counts the number of times we dequeue a deadline thread whose finish_time is
// earlier than its eligible_time.
define_kcounter!(COUNTER_DEADLINE_PAST, "scheduler.deadline_past", Sum);

// Counts the number of times a thread's effective profile or affinity changed
// while transitioning from READY to RUNNING.
define_kcounter!(COUNTER_UPDATE_IN_TRANSITION, "scheduler.update_in_transition", Sum);

// Counts the number of times we had to run FindTargetCpu again because our
// selected Target became in-active after we chose it.
define_kcounter!(COUNTER_FIND_TARGET_CPU_RETRIES, "scheduler.find_target_cpu.retries", Sum);

// Counts the number of times the fair timeline was snapped forward to make a
// fair thread eligible to run.
define_kcounter!(COUNTER_FAIR_TIMELINE_SNAP_COUNT, "scheduler.fair-timeline-snap.count", Sum);
// Counts the number of times a fair thread's activation window was found empty or
// inverted when its bandwidth was adjusted and a new activation was started in
// its place (https://fxbug.dev/578020457).
define_kcounter!(
    COUNTER_FAIR_INVALID_PERIOD_COUNT,
    "scheduler.fair-invalid-period-recovered.count",
    Sum
);

// Counts the amount of variable time the fair timeline was snapped forward to
// make a fair thread eligible to run.
define_kcounter!(COUNTER_FAIR_TIMELINE_SNAP_TIME, "scheduler.fair-timeline-snap.time", Sum);

// Counts the number of times a task wakes up normally and is placed on the last
// CPU it ran on.
define_kcounter!(COUNTER_WAKEUP_NORMAL_LOCAL, "scheduler.wakeup.normal-local", Sum);

// Counts the number of times a task wakes up normally and is placed on a
// different CPU than the last CPU it ran on.
define_kcounter!(COUNTER_WAKEUP_NORMAL_MIGRATED, "scheduler.wakeup.normal-migrated", Sum);

// Counts the number of times a task wakes up synchronously and is placed on the
// CPU the waker ran on.
define_kcounter!(COUNTER_WAKEUP_SYNCHRONOUS_LOCAL, "scheduler.wakeup.synchronous-local", Sum);

// Counts the number of times a task wakes up synchronously and is placed on a
// different CPU than the CPU the waker ran on.
define_kcounter!(COUNTER_WAKEUP_SYNCHRONOUS_MIGRATED, "scheduler.wakeup.synchronous-migrated", Sum);

// Counts the number of deadline PI joins in which the lag equation left the
// target with less remaining time slice than it had before the join and the
// target's remaining time slice was preserved instead. See
// `join_deadline_pi_nodes`.
define_kcounter!(
    COUNTER_PI_JOIN_SLICE_PRESERVED_COUNT,
    "scheduler.pi.join-slice-preserved.count",
    Sum
);

// Counts the total time slice (ns) granted by `join_deadline_pi_nodes` beyond
// what the lag equation produced, i.e. the positive lag injected to keep PI
// targets eligible.
define_kcounter!(
    COUNTER_PI_JOIN_SLICE_PRESERVED_TIME,
    "scheduler.pi.join-slice-preserved.time",
    Sum
);

#[inline]
fn counter_wakeup_add(is_sync: bool, is_local: bool) {
    match (is_sync, is_local) {
        (false, true) => COUNTER_WAKEUP_NORMAL_LOCAL.add(1),
        (false, false) => COUNTER_WAKEUP_NORMAL_MIGRATED.add(1),
        (true, true) => COUNTER_WAKEUP_SYNCHRONOUS_LOCAL.add(1),
        (true, false) => COUNTER_WAKEUP_SYNCHRONOUS_MIGRATED.add(1),
    }
}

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
/// Matches C++ `SchedUtilization{kMinimumFairCapacity} / kDefaultFairPeriod` (truncated).
pub const K_MIN_FAIR_UTILIZATION: SchedUtilization = SchedUtilization::from_raw(214_748_364);

/// The adjustment rates of the exponential moving averages tracking the
/// expected runtimes of each thread.
pub const K_EXPECTED_RUNTIME_ALPHA: FastFixed<i64, 2> = FastFixed::from_raw(1);
pub const K_EXPECTED_RUNTIME_BETA: FastFixed<i64, 0> = FastFixed::from_raw(1);

/// Minimum fair time slice. Set to avoid excessive reschedule overhead.
// TODO(eieio): This needs to be revised and/or scaled for lower OPPs.
pub const K_MINIMUM_FAIR_CAPACITY: SchedDuration = sched_ms(1); // 1ms

/// Table of fixed-point constants converting from kernel priority to fair
/// scheduler weight. Scales the integer value to a fixed-point weight in the
/// interval (0.0, 1.0].
const K_PRIORITY_TO_WEIGHT_TABLE: [SchedWeight; 32] = [
    SchedWeight::from_raw(53),
    SchedWeight::from_raw(58),
    SchedWeight::from_raw(64),
    SchedWeight::from_raw(71),
    SchedWeight::from_raw(78),
    SchedWeight::from_raw(85),
    SchedWeight::from_raw(94),
    SchedWeight::from_raw(103),
    SchedWeight::from_raw(114),
    SchedWeight::from_raw(125),
    SchedWeight::from_raw(138),
    SchedWeight::from_raw(152),
    SchedWeight::from_raw(167),
    SchedWeight::from_raw(184),
    SchedWeight::from_raw(202),
    SchedWeight::from_raw(222),
    SchedWeight::from_raw(245),
    SchedWeight::from_raw(269),
    SchedWeight::from_raw(296),
    SchedWeight::from_raw(326),
    SchedWeight::from_raw(358),
    SchedWeight::from_raw(394),
    SchedWeight::from_raw(434),
    SchedWeight::from_raw(477),
    SchedWeight::from_raw(525),
    SchedWeight::from_raw(578),
    SchedWeight::from_raw(635),
    SchedWeight::from_raw(699),
    SchedWeight::from_raw(769),
    SchedWeight::from_raw(846),
    SchedWeight::from_raw(930),
    SchedWeight::from_raw(1024),
];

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

/// Minimum weight applied to the decay of a fair thread's expected runtime estimate when
/// weighted decay is enabled, as a right shift of the full rate (1/16). Ensures that a thread
/// which has become mostly idle still sheds a stale estimate within a few dozen samples.
const K_EXPECTED_RUNTIME_MIN_DECAY_WEIGHT_SHIFT: u32 = 4;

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

/// Demand assumed for a fair thread whose demand is not yet known when deciding whether a busy
/// candidate's projected headroom makes it available under the `headroom` placement policy:
/// a tenth of a CPU (0.1 in Q31).
const PLACEMENT_UNKNOWN_DEMAND_FLOOR: SchedUtilization = SchedUtilization::from_raw(214_748_365);

/// Under the `queue-time` placement policy, a candidate whose estimated queue time (the scaled
/// sum of the expected runtimes of its runnable fair threads) is at or below this value is
/// unloaded enough to stop the search: it approximates the cost of an intra-cluster migration
/// for a thread with warm caches on its last CPU.
const INTRA_CLUSTER_THRESHOLD: SchedDuration = sched_us(25);

/// Under the `queue-time` placement policy, a fair thread crosses clusters (in placement and in
/// work stealing) only when the CPU it would otherwise stay on has more than this much estimated
/// queue time: a few times the cost of refilling a core's private caches on current
/// heterogeneous SoCs. The 2 ms this once was let a thread woken in a small cluster wait most of
/// a frame before an idle larger core would take it.
const INTER_CLUSTER_THRESHOLD: SchedDuration = sched_us(250);

/// Estimated queue time of a CPU: its exported fair utilization (the runtime estimates of its
/// runnable fair threads over the default fair period) turned back into wall time at the CPU's
/// current processing rate. Lock-free: both inputs are exported shadows.
fn queue_time_from_load(
    fair_utilization: SchedUtilization,
    processing_rate: SchedProcessingRate,
) -> SchedDuration {
    // `util` and `rate` share the same fixed-point scale, so the scale cancels in the quotient.
    // Clamp the utilization (Q31, so 2^39 is 256 CPUs' worth) to keep the product in i64; the
    // kernel has no 128-bit division.
    const UTIL_LIMIT: i64 = 1 << 39;
    let util = fair_utilization.raw_value().clamp(0, UTIL_LIMIT);
    let rate = processing_rate.raw_value().max(1);
    SchedDuration::from_raw(util * K_DEFAULT_FAIR_PERIOD.raw_value() / rate)
}

/// Returns true if fair threads that saturate a CPU's capacity are periodically re-placed
/// on CPUs with a higher maximum processing rate. Requires variable demand placement.
#[inline]
pub fn variable_demand_migration_enabled() -> bool {
    variable_demand_placement_enabled()
        && boot_options::BootOptions::get().scheduler_variable_demand_migration
}

/// Minimum interval between evaluations of a thread for demand-driven migration. Bounds
/// re-placement churn for a thread that remains CPU-bound, independent of how long its time
/// slices happen to be on the CPU it is on.
const DEMAND_MIGRATION_EVAL_INTERVAL: SchedDuration = sched_ms(100);

/// Upper bound (exclusive) on the per-evaluation jitter added to
/// `DEMAND_MIGRATION_EVAL_INTERVAL`, in milliseconds. Threads that started together would
/// otherwise re-evaluate in lockstep and race for the same idle CPU.
const DEMAND_MIGRATION_EVAL_JITTER_MS: i64 = 64;

/// Amount by which the placement demand of a thread pending demand-driven migration exceeds
/// the maximum processing rate of the CPU it saturated (2^-6, about 1.6%). Any CPU with a
/// maximum rate no greater than that CPU's is thereby infeasible for the thread, while a larger
/// CPU with headroom is not. The margin must exceed the truncation error of
/// `K_RECIPROCAL_DEFAULT_FAIR_PERIOD` (about 0.35%), since the floor is stored as an expected
/// runtime and converted back to a utilization by `ThreadDemand::variable_utilization`, and
/// must exceed `PLACEMENT_DEFICIT_MARGIN` so the resulting deficit is not dismissed as noise.
const DEMAND_MIGRATION_EPSILON: SchedUtilization = SchedUtilization::from_raw(1 << 25);

/// A CPU is considered saturated when its total demand is at least its maximum processing
/// rate less this fraction of that rate (expressed as a right shift, i.e. 1/16).
const DEMAND_MIGRATION_SATURATION_MARGIN_SHIFT: u32 = 4;

/// Returns the CPU stats for the given CPU number, forward projected to account for idle or
/// normalized busy time elapsed since the last relevant state change.
pub fn get_projected_cpu_stats(cpu_num: CpuNum) -> CpuStats {
    assert!((cpu_num as usize) < PerCpu::processor_count());
    let mut stats = MaybeUninit::uninit();
    // SAFETY: `cpu_num` is bounds-checked to be in `0..PerCpu::processor_count()`, `queue_lock_`
    // is not held by this (safe, public) entry point, and `stats.as_mut_ptr()` is a valid stack
    // pointer to uninitialized storage that `project_cpu_stats` fully initializes.
    unsafe {
        Scheduler::project_cpu_stats(cpu_num, stats.as_mut_ptr());
        stats.assume_init()
    }
}

/// Updates the current power level with the value reported by the power level controller for the
/// power domain identified by `domain_id`.
pub fn update_power_level(
    domain_id: u32,
    controller_id: u64,
    interface: ControlInterface,
    arg: u64,
) -> Result<CpuMask, Status> {
    // Resolve the power level and CPU mask from the current CPU's power domain set while holding
    // `queue_lock_`, without cloning `RefPtr<PowerDomain>` (dropping the final reference while
    // the caller holds `PostLock` with interrupts disabled would attempt to acquire `TheHeapLock`).
    let result: Result<(u8, CpuMask), Status> = {
        let scheduler = &PerCpu::get_current().scheduler;
        ksync::lock!(let guard = scheduler.queue_lock().lock_with(ksync::source_tag!()));
        // SAFETY: `guard.token()` was obtained from `scheduler.queue_lock()`, and no mutable
        // access to `power_state` occurs while the shared reference is live.
        let power_domain_set = unsafe { scheduler.power_state(guard.token()) }.power_domain_set();
        if let Some(domain) = power_domain_set.find_by_domain_id(domain_id)
            && domain.controller().id() == controller_id
            && domain.controller().control_interface() == interface
            && let Some(power_level) = domain.model().find_active_power_level(interface, arg)
        {
            Ok((power_level, domain.cpus() as CpuMask))
        } else {
            core::hint::cold_path();
            Err(Status::NOT_FOUND)
        }
    };
    let (power_level, mut domain_cpus) = result?;

    // Release check required for soundness of `PerCpu::get(cpu_num)` below, since `PowerDomain`
    // validates `cpus <= cpu_mask_t::MAX` rather than `< PerCpu::processor_count()`. Checking the
    // highest set bit once before the loop avoids reloading atomic `PROCESSOR_COUNT` per CPU.
    let processor_count = PerCpu::processor_count();
    assert!(domain_cpus == 0 || (domain_cpus.ilog2() as usize) < processor_count);

    let mut cpus_to_reschedule_mask: CpuMask = 0;
    while domain_cpus != 0 {
        let cpu_num = remove_cpu_from_mask(&mut domain_cpus);
        // SAFETY: Every set bit in `domain_cpus` is `< processor_count` per the assertion above.
        let scheduler = unsafe { &PerCpu::get(cpu_num).scheduler };
        if scheduler.update_active_power_level(power_level).is_ok() {
            cpus_to_reschedule_mask |= cpu_num_to_mask(cpu_num);
        }
    }

    Ok(cpus_to_reschedule_mask)
}

/// Indicates whether the CPU stats being updated is for a busy or idle time
/// segment.
#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CpuStatsSegmentType {
    Busy = 0,
    Idle = 1,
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

#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvaluateStatus {
    Selected = 0,
    Idle = 1,
    StealWork = 2,
}

/// Values computed by `reschedule_common_helper` and consumed by the remainder
/// of `reschedule_common`.
///
/// The idle flags are latched once so that the reschedule path does not repeat
/// loads of `Thread::flags_` (which cannot be CSE'd across the intervening
/// calls) for values that are invariant for the duration of the operation.
#[derive(Debug, Clone, Copy)]
pub struct RustRescheduleResult {
    pub need_context_switch: bool,
    pub timeslice_expired: bool,
    pub current_is_migrating: bool,
    pub next_thread: *mut Thread,
    /// Whether `current_thread` is the idle thread.
    pub curr_is_idle: bool,
    /// Whether `next_thread` is the idle thread.
    pub next_is_idle: bool,
}

/// A utility result type to help avoid missing updates to a thread's
/// start/finish times when dequeuing from a run queue with a variable
/// timeline.
#[repr(C)]
#[derive(Debug)]
pub struct EvaluateResult {
    pub status: EvaluateStatus,
    pub thread: *mut Thread,
    pub mono_start_time_ns: SchedTime,
    pub mono_finish_time_ns: SchedTime,
}

impl EvaluateResult {
    /// Constructs an empty result.
    pub fn empty() -> Self {
        Self {
            status: EvaluateStatus::Idle,
            thread: core::ptr::null_mut(),
            mono_start_time_ns: SchedTime::from_raw(0),
            mono_finish_time_ns: SchedTime::from_raw(0),
        }
    }

    /// Constructs a selected result from a `DequeueResult`, preserving any
    /// pending update to start/finish times.
    pub fn selected(mut res: DequeueResult) -> Self {
        let out = Self {
            status: EvaluateStatus::Selected,
            thread: res.thread,
            mono_start_time_ns: res.mono_start_time_ns,
            mono_finish_time_ns: res.mono_finish_time_ns,
        };
        res.mono_start_time_ns = SchedTime::from_raw(0);
        res.mono_finish_time_ns = SchedTime::from_raw(0);
        out
    }

    /// Updates the thread's start/finish times while holding the thread's lock.
    /// May be called unconditionally and more than once, whether or not there
    /// are pending updates.
    ///
    /// If the thread transitioned from fair to deadline while `queue_lock_` was
    /// temporarily dropped to acquire the thread's lock, its start/finish times
    /// were already updated to monotonic deadline parameters and must not be
    /// overwritten with stale fair times.
    ///
    /// # Safety
    ///
    /// When `self.is_updated_pending()` is true, the caller must ensure that:
    ///
    /// - `self.thread` points to a valid, initialized `Thread` whose lock is
    ///   held exclusively.
    /// - Either `self.thread` is not associated with any scheduler or is
    ///   in-transition `ThreadState::Ready` (neither `ThreadState::Running` nor
    ///   enqueued in any `RunQueue`), or its owning scheduler's `queue_lock_` is
    ///   also held alongside `self.thread`'s lock.
    /// - No live Rust reference (`&` or `&mut`) aliases `self.thread`'s
    ///   `SchedulerState` or its `effective_profile`, `start_time`, or
    ///   `finish_time` fields for the duration of the call.
    pub unsafe fn update_thread_timeline(&mut self) {
        if self.is_updated_pending() {
            // SAFETY: When `is_updated_pending()` is true, the caller guarantees
            // `self.thread` is valid, its lock is held exclusively, concurrent
            // `queue_lock_` readers of `effective_profile`, `start_time`, and
            // `finish_time` are excluded (either because `self.thread` is not
            // associated with any scheduler or is in-transition `ThreadState::Ready`
            // (neither `Running` nor in a `RunQueue`), or because its owning
            // scheduler's `queue_lock_` is also held), and no live references alias
            // `SchedulerState` or those fields.
            unsafe {
                let state_ptr = Thread::scheduler_state_raw(self.thread);
                SchedulerState::apply_pending_fair_timeline_update(
                    state_ptr,
                    self.mono_start_time_ns,
                    self.mono_finish_time_ns,
                );
            }
            self.mono_start_time_ns = SchedTime::from_raw(0);
            self.mono_finish_time_ns = SchedTime::from_raw(0);
        }
    }

    /// Returns true if the thread's timeline needs to be updated by calling
    /// `update_thread_timeline`.
    pub fn is_updated_pending(&self) -> bool {
        self.mono_start_time_ns.raw_value() != 0 || self.mono_finish_time_ns.raw_value() != 0
    }

    pub fn steal_work() -> Self {
        Self {
            status: EvaluateStatus::StealWork,
            thread: core::ptr::null_mut(),
            mono_start_time_ns: SchedTime::from_raw(0),
            mono_finish_time_ns: SchedTime::from_raw(0),
        }
    }
}

impl Drop for EvaluateResult {
    fn drop(&mut self) {
        debug_assert!(
            !self.is_updated_pending(),
            "Destroyed an EvaluateResult with a pending timeline update!"
        );
    }
}

/// A utility result type to help avoid missing updates to a thread's
/// start/finish times when dequeuing from a run queue with a variable
/// timeline.
#[repr(C)]
#[derive(Debug)]
pub struct DequeueResult {
    pub thread: *mut Thread,
    pub mono_start_time_ns: SchedTime,
    pub mono_finish_time_ns: SchedTime,
}

impl DequeueResult {
    /// Constructs an empty result.
    pub fn empty() -> Self {
        Self {
            thread: core::ptr::null_mut(),
            mono_start_time_ns: SchedTime::from_raw(0),
            mono_finish_time_ns: SchedTime::from_raw(0),
        }
    }

    /// Constructs a result without a pending timeline update. If `thread` is
    /// null, an empty result is constructed.
    pub fn from_thread(thread: *mut Thread) -> Self {
        Self {
            thread,
            mono_start_time_ns: SchedTime::from_raw(0),
            mono_finish_time_ns: SchedTime::from_raw(0),
        }
    }

    /// Constructs a result with a pending timeline update.
    pub fn with_pending_update(
        thread: *mut Thread,
        mono_start_time_ns: SchedTime,
        mono_finish_time_ns: SchedTime,
    ) -> Self {
        debug_assert!(!thread.is_null());
        debug_assert!(mono_start_time_ns.raw_value() != 0 || mono_finish_time_ns.raw_value() != 0);
        Self { thread, mono_start_time_ns, mono_finish_time_ns }
    }

    /// Updates the thread's start/finish times while holding the thread's lock.
    /// May be called unconditionally and more than once, whether or not there
    /// are pending updates.
    ///
    /// If the thread transitioned from fair to deadline while `queue_lock_` was
    /// temporarily dropped to acquire the thread's lock, its start/finish times
    /// were already updated to monotonic deadline parameters and must not be
    /// overwritten with stale fair times.
    ///
    /// # Safety
    ///
    /// When `self.is_updated_pending()` is true, the caller must ensure that:
    ///
    /// - `self.thread` points to a valid, initialized `Thread` whose lock is
    ///   held exclusively.
    /// - Either `self.thread` is not associated with any scheduler or is
    ///   in-transition `ThreadState::Ready` (neither `ThreadState::Running` nor
    ///   enqueued in any `RunQueue`), or its owning scheduler's `queue_lock_` is
    ///   also held alongside `self.thread`'s lock.
    /// - No live Rust reference (`&` or `&mut`) aliases `self.thread`'s
    ///   `SchedulerState` or its `effective_profile`, `start_time`, or
    ///   `finish_time` fields for the duration of the call.
    pub unsafe fn update_thread_timeline(&mut self) {
        if self.is_updated_pending() {
            // SAFETY: When `is_updated_pending()` is true, the caller guarantees
            // `self.thread` is valid, its lock is held exclusively, concurrent
            // `queue_lock_` readers of `effective_profile`, `start_time`, and
            // `finish_time` are excluded (either because `self.thread` is not
            // associated with any scheduler or is in-transition `ThreadState::Ready`
            // (neither `Running` nor in a `RunQueue`), or because its owning
            // scheduler's `queue_lock_` is also held), and no live references alias
            // `SchedulerState` or those fields.
            unsafe {
                let state_ptr = Thread::scheduler_state_raw(self.thread);
                SchedulerState::apply_pending_fair_timeline_update(
                    state_ptr,
                    self.mono_start_time_ns,
                    self.mono_finish_time_ns,
                );
            }
            self.mono_start_time_ns = SchedTime::from_raw(0);
            self.mono_finish_time_ns = SchedTime::from_raw(0);
        }
    }

    /// Returns true if the thread's timeline needs to be updated by calling
    /// `update_thread_timeline`.
    pub fn is_updated_pending(&self) -> bool {
        self.mono_start_time_ns.raw_value() != 0 || self.mono_finish_time_ns.raw_value() != 0
    }
}

impl Drop for DequeueResult {
    fn drop(&mut self) {
        debug_assert!(
            !self.is_updated_pending(),
            "Destroyed a DequeueResult with a pending timeline update!"
        );
    }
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
    /// Number of fractional bits in `slope`. The C++ `kPrecision` is the
    /// corresponding power of two, `1 << K_PRECISION_BITS`.
    pub const K_PRECISION_BITS: usize = 10;
    pub const K_MIN_SLOPE: Slope = Slope::from_raw(1);
    pub const K_MAX_SLOPE: Slope = Slope::from_raw(1 << Self::K_PRECISION_BITS);

    pub fn monotonic_to_variable(&self, monotonic: SchedTime) -> SchedTime {
        self.multiply(monotonic - self.monotonic_reference_time) + self.variable_reference_time
    }

    pub fn variable_to_monotonic(&self, variable: SchedTime) -> SchedTime {
        self.divide(variable - self.variable_reference_time) + self.monotonic_reference_time
    }

    pub fn monotonic_to_variable_in_place(&self, val: &mut SchedTime) {
        *val = self.monotonic_to_variable(*val);
    }

    pub fn variable_to_monotonic_in_place(&self, val: &mut SchedTime) {
        *val = self.variable_to_monotonic(*val);
    }

    pub fn change_slope_at_monotonic_time(&mut self, monotonic: SchedTime, slope: Slope) {
        debug_assert!(slope >= Self::K_MIN_SLOPE && slope <= Self::K_MAX_SLOPE);
        self.variable_reference_time = self.monotonic_to_variable(monotonic);
        self.monotonic_reference_time = monotonic;
        self.slope = slope;
    }

    pub fn snap(&mut self, monotonic: SchedTime, variable: SchedTime) {
        self.monotonic_reference_time = core::cmp::max(monotonic, self.monotonic_reference_time);
        self.variable_reference_time = core::cmp::max(variable, self.variable_reference_time);
    }

    fn multiply(&self, delta: SchedTime) -> SchedTime {
        if self.slope != Self::K_MAX_SLOPE {
            let shifted = delta.raw_value() / (1 << Self::K_PRECISION_BITS);
            // Saturate like the `ffl` multiplication used by the C++ implementation.
            let scaled = shifted.saturating_mul(self.slope.raw_value());
            return SchedTime::from_raw(scaled);
        }
        delta
    }

    fn divide(&self, delta: SchedTime) -> SchedTime {
        if self.slope != Self::K_MAX_SLOPE {
            let scaled = delta.raw_value() / self.slope.raw_value();
            // Saturate like the `ffl` multiplication used by the C++ implementation.
            let shifted = scaled.saturating_mul(1 << Self::K_PRECISION_BITS);
            return SchedTime::from_raw(shifted);
        }
        delta
    }
}

/// Represents the key deadline scheduler parameters using fixed-point types.
/// This is a fixed-point version of the ABI type `zx_sched_deadline_params_t` that
/// makes expressions in the scheduler logic less verbose.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchedDeadlineParams {
    pub capacity_ns: SchedDuration,
    pub deadline_ns: SchedDuration,
    pub utilization: SchedUtilization,
}

impl SchedDeadlineParams {
    /// Constructs a new [`SchedDeadlineParams`] from `capacity_ns` and `deadline_ns`.
    ///
    /// # Panics
    ///
    /// Panics if `deadline_ns` is zero, and asserts in debug builds that
    /// `0 < capacity_ns <= deadline_ns`.
    #[inline]
    pub fn new(capacity_ns: SchedDuration, deadline_ns: SchedDuration) -> Self {
        debug_assert!(SchedDuration::from_raw(0) < capacity_ns);
        debug_assert!(capacity_ns <= deadline_ns);
        Self {
            capacity_ns,
            deadline_ns,
            utilization: SchedUtilization::from(capacity_ns / deadline_ns),
        }
    }

    /// Creates a `SchedDeadlineParams` with explicit `utilization`, matching C++
    /// `SchedDeadlineParams(capacity_ns, deadline_ns, utilization)`.
    #[inline]
    pub fn with_utilization(
        capacity_ns: SchedDuration,
        deadline_ns: SchedDuration,
        utilization: SchedUtilization,
    ) -> Self {
        debug_assert!(SchedDuration::from_raw(0) < capacity_ns);
        debug_assert!(capacity_ns <= deadline_ns);
        // Because different code paths either use capacity and deadline to derive
        // utilization or utilization and deadline to derive capacity, there can be
        // small differences, due to rounding, between the resulting utilization
        // values, even when the capacity and deadline values are the same here.
        // Checking consistency requires verifying that at least one relationship is
        // valid.
        debug_assert!(
            utilization == SchedUtilization::from(capacity_ns / deadline_ns)
                || capacity_ns == SchedDuration::from(utilization * deadline_ns),
            "{} = {}/{} ; {} = {}*{}",
            SchedUtilization::from(capacity_ns / deadline_ns).raw_value(),
            capacity_ns.raw_value(),
            deadline_ns.raw_value(),
            SchedDuration::from(utilization * deadline_ns).raw_value(),
            utilization.raw_value(),
            deadline_ns.raw_value(),
        );
        Self { capacity_ns, deadline_ns, utilization }
    }
}

impl Default for SchedDeadlineParams {
    #[inline]
    fn default() -> Self {
        Self {
            capacity_ns: SchedDuration::from_raw(0),
            deadline_ns: SchedDuration::from_raw(0),
            utilization: SchedUtilization::from_raw(0),
        }
    }
}

/// Specifies the type of scheduling algorithm applied to a thread.
#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchedDiscipline {
    Fair = 0,
    Deadline = 1,
}

mod base_profile {
    use super::{SchedDeadlineParams, SchedDiscipline, SchedWeight, SchedulerState};

    #[repr(C)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct FairProfile {
        pub weight: SchedWeight,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub union BaseProfileUnion {
        pub fair: FairProfile,
        pub deadline: SchedDeadlineParams,
    }

    /// Specifies the base scheduling profile of a thread.
    ///
    /// # Safety Invariant
    ///
    /// - When `self.discipline == SchedDiscipline::Fair`, the active variant of `self.u` is `fair`.
    /// - When `self.discipline == SchedDiscipline::Deadline`, the active variant of `self.u` is
    ///   `deadline`.
    #[repr(C)]
    pub struct BaseProfile {
        discipline: SchedDiscipline,
        pub inheritable: bool,
        pub critical: bool,
        u: BaseProfileUnion,
    }

    // We need to implement Clone and Copy for BaseProfile manually because of the union.
    impl Clone for BaseProfile {
        fn clone(&self) -> Self {
            *self
        }
    }
    impl Copy for BaseProfile {}

    impl BaseProfile {
        pub fn new_fair(priority: i32) -> Self {
            Self::new_fair_with_weight(SchedulerState::convert_priority_to_weight(priority), true)
        }

        pub const fn new_fair_with_weight(weight: SchedWeight, inheritable: bool) -> Self {
            Self {
                discipline: SchedDiscipline::Fair,
                inheritable,
                critical: false,
                u: BaseProfileUnion { fair: FairProfile { weight } },
            }
        }

        pub const fn new_deadline(deadline: SchedDeadlineParams, critical: bool) -> Self {
            Self {
                discipline: SchedDiscipline::Deadline,
                inheritable: true,
                critical,
                u: BaseProfileUnion { deadline },
            }
        }

        #[inline]
        pub const fn discipline(&self) -> SchedDiscipline {
            self.discipline
        }

        #[inline]
        pub fn is_deadline(&self) -> bool {
            self.discipline == SchedDiscipline::Deadline
        }

        #[inline]
        pub fn is_fair(&self) -> bool {
            self.discipline == SchedDiscipline::Fair
        }

        #[inline]
        pub fn fair_weight(&self) -> SchedWeight {
            assert!(self.is_fair());
            // SAFETY: `self.is_fair()` is asserted above, so `u.fair` is the active variant.
            unsafe { self.u.fair.weight }
        }

        #[inline]
        pub fn set_fair_weight(&mut self, weight: SchedWeight) {
            self.discipline = SchedDiscipline::Fair;
            self.u = BaseProfileUnion { fair: FairProfile { weight } };
        }

        #[inline]
        pub fn deadline(&self) -> SchedDeadlineParams {
            assert!(self.is_deadline());
            // SAFETY: `self.is_deadline()` is asserted above, so `u.deadline` is the active
            // variant.
            unsafe { self.u.deadline }
        }

        #[inline]
        pub fn set_deadline(&mut self, deadline: SchedDeadlineParams) {
            self.discipline = SchedDiscipline::Deadline;
            self.u = BaseProfileUnion { deadline };
        }
    }

    // BaseProfile layout assertions
    zr::static_assert!(core::mem::size_of::<BaseProfile>() == 32);
    zr::static_assert!(core::mem::align_of::<BaseProfile>() == 8);
    zr::static_assert!(core::mem::offset_of!(BaseProfile, discipline) == 0);
    zr::static_assert!(core::mem::offset_of!(BaseProfile, inheritable) == 4);
    zr::static_assert!(core::mem::offset_of!(BaseProfile, critical) == 5);
    zr::static_assert!(core::mem::offset_of!(BaseProfile, u) == 8);
}

pub use base_profile::{BaseProfile, BaseProfileUnion, FairProfile};

/// Values stored in the `SchedulerState` of `Thread` instances which track the
/// aggregate profile values inherited from upstream contributors.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InheritedProfileValues {
    /// Inherited from fair threads.
    pub total_weight: SchedWeight,
    /// Inherited from deadline threads.
    pub uncapped_utilization: SchedUtilization,
    pub min_deadline: SchedDuration,
    pub critical_count: i32,
}

impl InheritedProfileValues {
    /// Returns `true` if these values carry either some fair weight, some deadline utilization,
    /// or both.
    #[inline]
    pub fn is_consequential(&self) -> bool {
        self.total_weight != SchedWeight::from_raw(0)
            || self.uncapped_utilization != SchedUtilization::from_raw(0)
    }

    #[inline(always)]
    pub fn assert_consistency(&self) {
        debug_assert!(
            self.total_weight >= SchedWeight::from_raw(0)
                && self.uncapped_utilization >= SchedUtilization::from_raw(0)
                && self.min_deadline > SchedDuration::from_raw(0)
                && (self.uncapped_utilization == SchedUtilization::from_raw(0)
                    || self.min_deadline < SchedDuration::from_raw(i64::MAX)),
            "inconsistent InheritedProfileValues"
        );
    }
}

impl Default for InheritedProfileValues {
    #[inline]
    fn default() -> Self {
        Self {
            total_weight: SchedWeight::from_raw(0),
            uncapped_utilization: SchedUtilization::from_raw(0),
            min_deadline: SchedDuration::from_raw(i64::MAX),
            critical_count: 0,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct EffectiveProfile {
    /// Internal weight values greater than or equal to zero indicate a fair
    /// profile with that weight. The internal deadline parameter values are
    /// arbitrary and reading them is not allowed.
    ///
    /// Negative weight values indicate a deadline profile; see
    /// `K_MAX_DEADLINE_WEIGHT` and `K_MAX_DIAGNOSTIC_WEIGHT`.
    pub weight: SchedWeight,
    pub capacity_ns: SchedCompactDuration,
    pub deadline_ns: SchedCompactDuration,
    pub utilization: SchedUtilization,
    pub critical: bool,
    #[cfg(scheduler_extra_invariant_validation)]
    pub dirty_flags: u32,
}

impl EffectiveProfile {
    pub const DIRTY_FLAG_CLEAN: u32 = 0;
    pub const DIRTY_FLAG_BASE_DIRTY: u32 = 1 << 0;
    pub const DIRTY_FLAG_INHERITED_DIRTY: u32 = 1 << 1;

    pub fn discipline(&self) -> SchedDiscipline {
        if self.weight.raw_value() >= 0 { SchedDiscipline::Fair } else { SchedDiscipline::Deadline }
    }

    /// Returns the discipline of the effective profile at `this` without forming a
    /// reference to it, for use when only the owning scheduler's `queue_lock_` is
    /// held and other fields (such as the dirty flags) may be concurrently written
    /// by a CPU holding the thread's lock.
    ///
    /// # Safety
    /// `this` must point to a valid `EffectiveProfile` whose `weight` is stable
    /// for the duration of the call.
    pub unsafe fn discipline_raw(this: *const Self) -> SchedDiscipline {
        // SAFETY: Reading the `weight` field through the raw pointer per the
        // caller's contract does not create a reference to the whole profile.
        if unsafe { (*this).weight }.raw_value() >= 0 {
            SchedDiscipline::Fair
        } else {
            SchedDiscipline::Deadline
        }
    }

    /// Returns the deadline parameters of the effective profile at `this` without
    /// forming a reference to it, for use when only the owning scheduler's
    /// `queue_lock_` is held and other fields (such as the dirty flags) may be
    /// concurrently written by a CPU holding the thread's lock.
    ///
    /// # Safety
    /// `this` must point to a valid deadline `EffectiveProfile` whose deadline
    /// fields are stable for the duration of the call.
    pub unsafe fn deadline_raw(this: *const Self) -> SchedDeadlineParams {
        // SAFETY: Reading the deadline fields through the raw pointer per the
        // caller's contract does not create a reference to the whole profile.
        unsafe {
            debug_assert!(Self::discipline_raw(this) == SchedDiscipline::Deadline);
            let cap_fixed = Fixed::<i64, 0>::from_fixed((*this).capacity_ns.into_fixed());
            let dead_fixed = Fixed::<i64, 0>::from_fixed((*this).deadline_ns.into_fixed());
            SchedDeadlineParams {
                capacity_ns: SchedDuration::from(cap_fixed),
                deadline_ns: SchedDuration::from(dead_fixed),
                utilization: (*this).utilization,
            }
        }
    }

    pub fn is_fair(&self) -> bool {
        self.discipline() == SchedDiscipline::Fair
    }

    pub fn is_deadline(&self) -> bool {
        !self.is_fair()
    }

    pub fn weight_or(&self, alternative: SchedWeight) -> SchedWeight {
        if self.is_fair() { self.weight } else { alternative }
    }

    /// Like [`Self::weight_or`], for the effective profile at `this`, without forming a
    /// reference to it, for use when only the owning scheduler's `queue_lock_` is held and other
    /// fields (such as the dirty flags) may be concurrently written by a CPU holding the thread's
    /// lock.
    ///
    /// # Safety
    /// `this` must point to a valid `EffectiveProfile` whose `weight` is stable for the duration
    /// of the call.
    pub unsafe fn weight_or_raw(this: *const Self, alternative: SchedWeight) -> SchedWeight {
        // SAFETY: Reading the `weight` field through the raw pointer per the caller's contract
        // does not create a reference to the whole profile.
        unsafe {
            if Self::discipline_raw(this) == SchedDiscipline::Fair {
                (*this).weight
            } else {
                alternative
            }
        }
    }

    pub fn deadline(&self) -> SchedDeadlineParams {
        debug_assert!(self.is_deadline());
        let cap_fixed = Fixed::<i64, 0>::from_fixed(self.capacity_ns.into_fixed());
        let dead_fixed = Fixed::<i64, 0>::from_fixed(self.deadline_ns.into_fixed());
        SchedDeadlineParams {
            capacity_ns: SchedDuration::from(cap_fixed),
            deadline_ns: SchedDuration::from(dead_fixed),
            utilization: self.utilization,
        }
    }

    #[inline]
    pub fn mark_base_profile_changed(&mut self) {
        #[cfg(scheduler_extra_invariant_validation)]
        {
            self.dirty_flags |= Self::DIRTY_FLAG_BASE_DIRTY;
        }
    }

    #[inline]
    pub fn mark_inherited_profile_changed(&mut self) {
        #[cfg(scheduler_extra_invariant_validation)]
        {
            self.dirty_flags |= Self::DIRTY_FLAG_INHERITED_DIRTY;
        }
    }

    #[inline]
    pub fn clean(&mut self) {
        #[cfg(scheduler_extra_invariant_validation)]
        {
            self.dirty_flags = Self::DIRTY_FLAG_CLEAN;
        }
    }

    #[inline]
    pub fn assert_dirty_state(&self, expected: u32) {
        #[cfg(scheduler_extra_invariant_validation)]
        {
            assert!(
                self.dirty_flags == expected,
                "EffectiveProfile::dirty_flags ({:#x}) != expected ({:#x})",
                self.dirty_flags,
                expected
            );
        }
        #[cfg(not(scheduler_extra_invariant_validation))]
        let _ = expected;
    }

    #[inline]
    pub fn assert_dirty(&self) {
        #[cfg(scheduler_extra_invariant_validation)]
        {
            assert!(
                self.dirty_flags != Self::DIRTY_FLAG_CLEAN,
                "EffectiveProfile::dirty_flags is clean when expected dirty"
            );
        }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubtreeInvariants {
    /// Minimum finish time of all the descendants of this node in the run queue.
    /// Used to perform a partition search in O(log n) time, to find the thread
    /// with the earliest finish time that also has an eligible start time.
    pub min_finish_time: SchedTime,

    /// Minimum weight of all the descendants of this node in the run queue. Used
    /// to determine when period expansion is required to ensure that time slices
    /// are not too small.
    pub min_weight: SchedWeight,
}

/// Per-thread state used by the unified version of `Scheduler`.
///
/// Locking: the queue-related fields (`start_time`, `finish_time`,
/// `time_slice_ns`, `time_slice_used_ns`, `activation_count`, the run queue
/// node, and `subtree_invariants`) are guarded by the owning scheduler's
/// `queue_lock_`, while `base_profile`, `inherited_profile_values`, and the
/// `effective_profile` dirty flags are written under the thread's lock (not `queue_lock_`).
/// A `&SchedulerState` (or `&EffectiveProfile`) may therefore only be formed
/// while the thread's lock is held; with only `queue_lock_` held, read the
/// queue-guarded fields and the stable `effective_profile` parameters through
/// a raw pointer (`(*state_ptr).field`, `EffectiveProfile::discipline_raw`,
/// `EffectiveProfile::deadline_raw`, `SchedulerState::get_effective_cpu_mask_raw`),
/// since another CPU holding the thread's lock may concurrently write the
/// thread-locked fields of the same object. This is the Rust counterpart of
/// the C++ `MarkHasOwnedThreadAccess` idiom, with the reference restriction
/// that Rust's aliasing rules additionally require.
#[pin_init::pin_data]
#[repr(C)]
pub struct SchedulerState {
    /// The start time of the thread's current bandwidth request. This is the
    /// virtual start time for fair tasks and the period start for deadline tasks.
    pub start_time: SchedTime,

    /// The finish time of the thread's current bandwidth request. This is the
    /// virtual finish time for fair tasks and the absolute deadline for deadline
    /// tasks.
    pub finish_time: SchedTime,

    /// Counts how many times this thread has been activated since it was created.
    pub activation_count: u64,

    /// Subtree invariants for the augmented binary search tree implemented by the
    /// run queue WAVLTrees. The WAVLTree observer hooks maintain these per-node
    /// values that describe properties of the node's subtree when the node is in
    /// the tree.
    pub subtree_invariants: SubtreeInvariants,

    /// The scheduling state of the thread.
    pub state: ThreadState,

    /// Set when the thread was removed from its CPU for demand-driven migration (see
    /// `Scheduler::should_migrate_for_demand`) and has not yet been placed. While set, CPU
    /// selection treats the thread as demanding more than its last CPU can supply at its maximum
    /// processing rate. Cleared on insertion into a run queue. Guarded by the thread's lock.
    pub demand_migration_pending: bool,

    /// The CPU `Scheduler::should_migrate_for_demand` found room on when it set
    /// `demand_migration_pending`. CPU selection starts its search there so that, if it is still
    /// feasible, the thread lands on it rather than on whichever CPU the generic search from the
    /// last CPU reaches first. Valid only while `demand_migration_pending` is set. Guarded by the
    /// thread's lock.
    pub demand_migration_target: u8,

    /// CPU on which this thread's variable demand is currently reserved (see
    /// `Scheduler::remove` and `kernel.scheduler.variable-demand-reservation`), or
    /// `NO_RESERVATION_CPU` if none was made the last time it blocked. Only a reservation that
    /// was actually added is recorded, so CPU selection does not infer one for a thread that
    /// left its CPU ready (migration, steal). Valid together with `variable_reservation_until`.
    /// Guarded by the thread's lock together with the owning scheduler's `queue_lock_`.
    pub variable_reservation_cpu: u8,

    /// CPU holding this thread's deadline bandwidth reservation (see `Scheduler::remove` and
    /// `BandwidthReservationCache`), or `NO_RESERVATION_CPU` if none was added the last time
    /// it blocked, together with the cache slot it occupies. CPU selection checks the slot's
    /// exported tid to learn whether the reservation is still present, rather than inferring
    /// it from the finish time: the cache is cleared when its CPU idles and entries are
    /// evicted under pressure. Guarded by the thread's lock together with the owning
    /// scheduler's `queue_lock_`. Cleared whenever the thread is inserted or removed without
    /// adding a reservation, so a thread that changed discipline while blocked carries no
    /// stale record.
    pub deadline_reservation_cpu: u8,
    /// Slot of `deadline_reservation_cpu`'s `bandwidth_reservation_cache` holding the
    /// reservation; meaningful only when `deadline_reservation_cpu != NO_RESERVATION_CPU`.
    pub deadline_reservation_slot: u8,

    pub base_profile: BaseProfile,
    pub inherited_profile_values: InheritedProfileValues,
    pub effective_profile: EffectiveProfile,

    /// The current timeslice allocated to the thread.
    pub time_slice_ns: SchedDuration,

    /// The runtime used in the current period.
    pub time_slice_used_ns: SchedDuration,

    /// The total time in `ThreadState::Running` state. If the thread is currently in
    /// `ThreadState::Running` state, this excludes the time accrued since it last left the
    /// scheduler.
    pub runtime_ns: SchedDuration,

    /// Tracks the exponential moving average of the runtime of the thread.
    pub expected_runtime_ns: SchedDuration,

    /// Tracks runtime accumulated until voluntarily blocking or exhausting the
    /// allocated time slice. Used to exclude involuntary preemption when updating
    /// the expected runtime estimate to improve accuracy.
    pub banked_runtime_ns: SchedDuration,

    /// Tracks the accumulated energy consumption of the thread, as estimated by
    /// the processor energy model. This counter can accumulate ~580 watt years
    /// (e.g. 1W continuously for ~580 years, 10W continuously for ~58 years, ...)
    /// before overflowing.
    pub estimated_energy_consumption_nj: u64,

    /// The time the thread last ran. The exact point in time this value represents
    /// depends on the thread state:
    ///   * `ThreadState::Running`: The time of the last reschedule that selected the thread.
    ///   * `ThreadState::Ready`: The time the thread entered the run queue.
    ///   * Otherwise: The time the thread last ran.
    pub last_started_running: SchedTime,

    /// The current sched_latency flow id for this thread.
    pub flow_id: u64,

    /// The current CPU the thread is `Ready` or `Running` on, `INVALID_CPU` otherwise.
    pub curr_cpu: CpuNum,

    /// The last CPU the thread ran on. `INVALID_CPU` before it first runs.
    pub last_cpu: CpuNum,

    /// The set of CPUs the thread is permitted to run on. The thread is never
    /// assigned to CPUs outside of this set.
    pub hard_affinity: CpuMask,

    /// The set of CPUs the thread should run on if possible. The thread may be
    /// assigned to CPUs outside of this set if necessary.
    pub soft_affinity: CpuMask,

    /// Earliest time at which the thread is next evaluated for demand-driven migration (see
    /// `Scheduler::should_migrate_for_demand`). Guarded by the thread's lock together with the
    /// owning scheduler's `queue_lock_`.
    pub demand_migration_next_eval_time: SchedTime,

    /// Time until which the reservation recorded by `variable_reservation_cpu` lasts. The
    /// reservation cache may still drop it earlier under pressure, in which case readers
    /// over-count that CPU by this thread's demand for the remainder of the period, which is
    /// the conservative direction.
    pub variable_reservation_until: SchedTime,

    /// Utilization recorded in the reservation at `deadline_reservation_cpu/slot` when the
    /// thread blocked. The thread's effective utilization can change while it is blocked
    /// (bandwidth inheritance, a profile change), but the reservation, and what `insert` will
    /// withdraw, is this amount; CPU selection takes this amount, not the current utilization,
    /// out of the last CPU's competing load. Meaningful only when `deadline_reservation_cpu !=
    /// NO_RESERVATION_CPU`. Guarded like `deadline_reservation_cpu`.
    pub deadline_reservation_utilization: SchedUtilization,

    /// Preserves `!Unpin` to match C++ deleted copy/move constructors on `SchedulerState`.
    #[pin]
    _pin: core::marker::PhantomData<core::marker::PhantomPinned>,
}

/// Marker for `SchedulerState::variable_reservation_cpu` and
/// `SchedulerState::deadline_reservation_cpu` when no reservation is recorded.
pub const NO_RESERVATION_CPU: u8 = u8::MAX;

impl SchedulerState {
    /// Returns an in-place initializer for a default `SchedulerState`, matching C++
    /// `SchedulerState::SchedulerState()`'s member initializers.
    #[inline]
    pub fn init() -> impl pin_init::PinInit<Self, core::convert::Infallible> {
        pin_init::pin_init!(Self {
            start_time: SchedTime::from_raw(0),
            finish_time: SchedTime::from_raw(0),
            activation_count: 0,
            subtree_invariants: SubtreeInvariants {
                min_finish_time: SchedTime::from_raw(0),
                min_weight: SchedWeight::from_raw(0),
            },
            state: ThreadState::Initial,
            demand_migration_pending: false,
            demand_migration_target: 0,
            variable_reservation_cpu: NO_RESERVATION_CPU,
            deadline_reservation_cpu: NO_RESERVATION_CPU,
            deadline_reservation_slot: 0,
            base_profile: BaseProfile::new_fair_with_weight(SchedWeight::from_raw(0), true),
            inherited_profile_values: InheritedProfileValues::default(),
            effective_profile: EffectiveProfile::default(),
            time_slice_ns: SchedDuration::from_raw(0),
            time_slice_used_ns: SchedDuration::from_raw(0),
            runtime_ns: SchedDuration::from_raw(0),
            expected_runtime_ns: SchedDuration::from_raw(0),
            banked_runtime_ns: SchedDuration::from_raw(0),
            estimated_energy_consumption_nj: 0,
            last_started_running: SchedTime::from_raw(0),
            flow_id: 0,
            curr_cpu: INVALID_CPU,
            last_cpu: INVALID_CPU,
            hard_affinity: CPU_MASK_ALL,
            soft_affinity: CPU_MASK_ALL,
            demand_migration_next_eval_time: SchedTime::from_raw(0),
            variable_reservation_until: SchedTime::from_raw(0),
            deadline_reservation_utilization: SchedUtilization::from_raw(0),
            _pin: core::marker::PhantomData,
        })
    }
}

/// Internal weight values greater than or equal to zero indicate a fair
/// profile. The internal values of the deadline parameters are invalid and may
/// not be accessed.
pub const K_MIN_FAIR_WEIGHT: SchedWeight = SchedWeight::from_raw(0);

/// Weight values in the range (-10,001, -1] indicate a deadline profile that
/// has not been memoized into a packed diagnostic value. The internal values
/// of the deadline parameters are valid. Directly reading the weight is not
/// allowed.
pub const K_MAX_DEADLINE_WEIGHT: SchedWeight = SchedWeight::from_raw(-1);

/// Weight values less than or equal to -10,001 indicate a deadline profile
/// that has been memoized into a packed diagnostic value. The internal
/// values of the deadline parameters are valid. Directly reading the weight
/// is not allowed.
pub const K_MAX_DIAGNOSTIC_WEIGHT: SchedWeight = SchedWeight::from_raw(-10_001);

impl Default for EffectiveProfile {
    #[inline]
    fn default() -> Self {
        Self {
            weight: SchedWeight::from_raw(0),
            capacity_ns: SchedCompactDuration::from_raw(0),
            deadline_ns: SchedCompactDuration::from_raw(0),
            utilization: SchedUtilization::from_raw(0),
            critical: false,
            #[cfg(scheduler_extra_invariant_validation)]
            dirty_flags: Self::DIRTY_FLAG_CLEAN,
        }
    }
}

impl EffectiveProfile {
    pub fn new(base_profile: &BaseProfile) -> Self {
        let mut ep = Self {
            weight: SchedWeight::from_raw(0),
            capacity_ns: SchedCompactDuration::from_raw(0),
            deadline_ns: SchedCompactDuration::from_raw(0),
            utilization: SchedUtilization::from_raw(0),
            critical: false,
            #[cfg(scheduler_extra_invariant_validation)]
            dirty_flags: Self::DIRTY_FLAG_CLEAN,
        };
        if base_profile.is_fair() {
            let weight = base_profile.fair_weight();
            debug_assert!(weight >= K_MIN_FAIR_WEIGHT);
            ep.weight = weight;
        } else {
            let deadline = base_profile.deadline();
            debug_assert!(deadline.capacity_ns.raw_value() <= i32::MAX as i64);
            debug_assert!(deadline.deadline_ns.raw_value() <= i32::MAX as i64);
            ep.weight = K_MAX_DEADLINE_WEIGHT;
            let cap_fixed = ffl::Fixed::<i32, 0>::from_fixed(deadline.capacity_ns.into_fixed());
            let dead_fixed = ffl::Fixed::<i32, 0>::from_fixed(deadline.deadline_ns.into_fixed());
            ep.capacity_ns = SchedCompactDuration::from(cap_fixed);
            ep.deadline_ns = SchedCompactDuration::from(dead_fixed);
            ep.utilization = deadline.utilization;
            ep.critical = base_profile.critical;
        }
        ep
    }
    pub fn set_deadline(&mut self, deadline_params: SchedDeadlineParams, is_critical: bool) {
        self.weight = K_MAX_DEADLINE_WEIGHT;
        let cap_i32 = Fixed::<i32, 0>::from_fixed(deadline_params.capacity_ns.into_fixed());
        let dead_i32 = Fixed::<i32, 0>::from_fixed(deadline_params.deadline_ns.into_fixed());
        self.capacity_ns = SchedCompactDuration::from(cap_i32);
        self.deadline_ns = SchedCompactDuration::from(dead_i32);
        self.utilization = deadline_params.utilization;
        self.critical = is_critical;
    }
    pub fn set_fair(&mut self, weight: SchedWeight) {
        debug_assert!(weight.raw_value() >= 0);
        self.weight = weight;
    }

    /// Returns a signed 32-bit diagnostic value representing the effective
    /// profile state. Returns either the positive weight or the negative packed
    /// version of the deadline parameters. Memoizes the packed deadline
    /// parameters in a reserved range of the weight to avoid unnecessary
    /// overhead during context switches when parameters remain constant.
    ///
    /// The packed deadline parameter format renders in decimal as -CCCCDDDD,
    /// where CCCC is the capacity and DDDD is the relative deadline (period),
    /// with a precision of 10us. This is useful for visualization in Perfetto,
    /// which only supports 32-bit signed priority values.
    pub fn get_weight_or_packed_deadline_params(&mut self) -> i32 {
        if self.weight >= K_MIN_FAIR_WEIGHT || self.weight <= K_MAX_DIAGNOSTIC_WEIGHT {
            return self.weight.raw_value() as i32;
        }

        let clamped_scaled_capacity = (self.capacity_ns.raw_value() / 10_000).clamp(1, 9_999);
        let clamped_scaled_deadline = (self.deadline_ns.raw_value() / 10_000).clamp(1, 9_999);

        let diagnostic_value = -((clamped_scaled_capacity * 10_000) + clamped_scaled_deadline);
        self.weight = SchedWeight::from_raw(diagnostic_value as i64);

        diagnostic_value
    }

    /// Recomputes `self` from `bp` and `ipv`.
    /// This should only ever be called while holding the thread's lock.
    pub fn recompute(&mut self, bp: &BaseProfile, ipv: &InheritedProfileValues) {
        self.assert_dirty();
        ipv.assert_consistency();

        if bp.is_deadline() {
            let bp_deadline = bp.deadline();
            let total_util = ipv.uncapped_utilization + bp_deadline.utilization;
            let new_util = core::cmp::min(total_util, K_THREAD_UTILIZATION_MAX);
            let new_deadline = core::cmp::min(ipv.min_deadline, bp_deadline.deadline_ns);
            let new_capacity = SchedDuration::from(new_util * new_deadline);

            self.set_deadline(
                SchedDeadlineParams {
                    capacity_ns: new_capacity,
                    deadline_ns: new_deadline,
                    utilization: new_util,
                },
                bp.critical || ipv.critical_count > 0,
            );
        } else if ipv.uncapped_utilization > SchedUtilization::from_raw(0) {
            let new_util = core::cmp::min(ipv.uncapped_utilization, K_THREAD_UTILIZATION_MAX);
            let capacity = SchedDuration::from(new_util * ipv.min_deadline);
            self.set_deadline(
                SchedDeadlineParams {
                    capacity_ns: capacity,
                    deadline_ns: ipv.min_deadline,
                    utilization: new_util,
                },
                ipv.critical_count > 0,
            );
        } else {
            // Our thread is fair. We simply end up inheriting the total weight of the
            // threads blocked behind us.
            self.set_fair(bp.fair_weight() + ipv.total_weight);
        }

        self.clean();
    }
}

impl SchedulerState {
    /// This value requires the thread's lock to be held, since it may need to
    /// memoize the packed deadline parameters.
    pub fn get_weight_or_packed_deadline_params(&mut self) -> i32 {
        self.effective_profile.get_weight_or_packed_deadline_params()
    }

    /// Converts from kernel priority value in the interval [0, 31] to weight in
    /// the interval (0.0, 1.0]. See the definition of `SchedWeight` for an
    /// explanation of the weight distribution.
    pub const fn convert_priority_to_weight(priority: i32) -> SchedWeight {
        debug_assert!(priority >= LOWEST_PRIORITY && priority <= HIGHEST_PRIORITY);
        K_PRIORITY_TO_WEIGHT_TABLE[priority as usize]
    }

    pub fn new(base_profile: BaseProfile) -> Self {
        Self {
            start_time: SchedTime::from_raw(0),
            finish_time: SchedTime::from_raw(0),
            activation_count: 0,
            subtree_invariants: SubtreeInvariants {
                min_finish_time: SchedTime::from_raw(0),
                min_weight: SchedWeight::from_raw(0),
            },
            state: ThreadState::Initial,
            demand_migration_pending: false,
            demand_migration_target: 0,
            variable_reservation_cpu: NO_RESERVATION_CPU,
            base_profile,
            inherited_profile_values: InheritedProfileValues {
                total_weight: SchedWeight::from_raw(0),
                uncapped_utilization: SchedUtilization::from_raw(0),
                min_deadline: SchedDuration::from_raw(i64::MAX),
                critical_count: 0,
            },
            effective_profile: EffectiveProfile::new(&base_profile),
            time_slice_ns: SchedDuration::from_raw(0),
            time_slice_used_ns: SchedDuration::from_raw(0),
            runtime_ns: SchedDuration::from_raw(0),
            expected_runtime_ns: SchedDuration::from_raw(0),
            banked_runtime_ns: SchedDuration::from_raw(0),
            estimated_energy_consumption_nj: 0,
            last_started_running: SchedTime::from_raw(0),
            flow_id: 0,
            curr_cpu: INVALID_CPU,
            last_cpu: INVALID_CPU,
            hard_affinity: CPU_MASK_ALL,
            soft_affinity: CPU_MASK_ALL,
            demand_migration_next_eval_time: SchedTime::from_raw(0),
            variable_reservation_until: SchedTime::from_raw(0),
            deadline_reservation_cpu: NO_RESERVATION_CPU,
            deadline_reservation_slot: 0,
            deadline_reservation_utilization: SchedUtilization::from_raw(0),
            _pin: core::marker::PhantomData,
        }
    }

    /// Recomputes the effective profile from `base_profile` and `inherited_profile_values`.
    /// This should only ever be called while holding the thread's lock.
    pub fn recompute_effective_profile(&mut self) {
        self.effective_profile.recompute(&self.base_profile, &self.inherited_profile_values);
    }

    pub fn remaining_time_slice_ns(&self) -> SchedDuration {
        self.time_slice_ns - self.time_slice_used_ns
    }
    pub fn effective_period(&self) -> SchedDuration {
        self.finish_time - self.start_time
    }

    /// Returns the effective mask of CPUs a thread may run on, based on the
    /// thread's affinity masks and CPUs currently active on the system.
    pub fn get_effective_cpu_mask(&self, active_mask: CpuMask) -> CpuMask {
        // SAFETY: `self` is a valid reference, so the affinity fields are stable.
        unsafe { Self::get_effective_cpu_mask_raw(self, active_mask) }
    }

    /// Returns the effective CPU mask of the state at `this` without forming a
    /// reference to it, for use when only the owning scheduler's `queue_lock_` is
    /// held and other fields may be concurrently written by a CPU holding the
    /// thread's lock (see `EffectiveProfile::discipline_raw`).
    ///
    /// # Safety
    /// `this` must point to a valid `SchedulerState` whose `hard_affinity` and
    /// `soft_affinity` are stable for the duration of the call.
    pub unsafe fn get_effective_cpu_mask_raw(this: *const Self, active_mask: CpuMask) -> CpuMask {
        // SAFETY: Reading the affinity fields through the raw pointer per the
        // caller's contract does not create a reference to the whole state.
        let (hard_affinity, soft_affinity) =
            unsafe { ((*this).hard_affinity, (*this).soft_affinity) };

        // The thread may run on any active CPU allowed by both its hard and
        // soft CPU affinity.
        let available_mask = hard_affinity & soft_affinity & active_mask;

        // Return the mask honoring soft affinity if it is viable, otherwise ignore
        // soft affinity and honor only hard affinity.
        if available_mask != 0 { available_mask } else { hard_affinity & active_mask }
    }

    /// Applies a pending fair variable-to-monotonic timeline update to the state
    /// at `state_ptr` without forming a whole-struct `&mut SchedulerState`,
    /// unless `state_ptr` has since transitioned to a deadline effective profile
    /// (for example, via priority inheritance or a base-profile update while
    /// `queue_lock_` was dropped).
    ///
    /// # Safety
    ///
    /// - `state_ptr` must point to a valid, initialized `SchedulerState` whose
    ///   `effective_profile` weight is stable for reading and whose `start_time`
    ///   and `finish_time` fields are exclusively writable for the duration of
    ///   the call.
    /// - No live Rust reference (`&` or `&mut`) may alias `state_ptr` or its
    ///   `effective_profile`, `start_time`, or `finish_time` fields for the
    ///   duration of the call.
    #[inline]
    unsafe fn apply_pending_fair_timeline_update(
        state_ptr: *mut Self,
        mono_start_time_ns: SchedTime,
        mono_finish_time_ns: SchedTime,
    ) {
        // SAFETY: Projecting `effective_profile`, `start_time`, and `finish_time`
        // through `state_ptr` per the caller's contract avoids forming a
        // whole-struct `&mut SchedulerState` on a live `Thread`.
        unsafe {
            if EffectiveProfile::discipline_raw(&raw const (*state_ptr).effective_profile)
                == SchedDiscipline::Fair
            {
                (*state_ptr).start_time = mono_start_time_ns;
                (*state_ptr).finish_time = mono_finish_time_ns;
            } else {
                core::hint::cold_path();
            }
        }
    }

    /// Returns the candidate target CPU mask for `find_target_cpu` and
    /// `set_cpu_affinity`.
    ///
    /// Prefers active CPUs in `active_mask`. If no active CPU satisfies hard
    /// affinity and the thread is hard-pinned to a single CPU
    /// (`hard_affinity.is_power_of_two()`), falls back to initialized CPUs in
    /// `0..processor_count` so per-CPU pinned threads can be queued on their
    /// inactive CPU until it returns online.
    fn get_target_cpu_mask(&self, active_mask: CpuMask, processor_count: usize) -> CpuMask {
        let available_mask = self.get_effective_cpu_mask(active_mask);
        if available_mask != 0 {
            return available_mask;
        }
        core::hint::cold_path();
        if !self.hard_affinity.is_power_of_two() {
            return 0;
        }
        let valid_mask: CpuMask = if processor_count >= CpuMask::BITS as usize {
            CPU_MASK_ALL
        } else {
            (1 << processor_count) - 1
        };
        self.hard_affinity & valid_mask
    }
}

/// The disposition is a concise representation of the valid combinations of
/// states of the members of `SchedulerQueueState`. It is used in conjunction with the
/// thread state to determine which operations are valid on a thread and its
/// associated scheduler, if any.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueDisposition {
    /// Corresponds to `active=false`, `in_queue=false`, `stolen_by=INVALID_CPU`.
    Unassociated = 0,
    /// Corresponds to `active=true`, `in_queue=false`, `stolen_by=INVALID_CPU`.
    Associated = 1,
    /// Corresponds to `active=true`, `in_queue=true`, `stolen_by=INVALID_CPU`.
    Enqueued = 2,
    /// Corresponds to `active=false`, `in_queue=false`, `stolen_by=<CPU num>`.
    Stolen = 3,
}

/// The types of affinity the scheduler understands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum AffinityType {
    Hard = 0,
    Soft = 1,
}

/// `SchedulerQueueState` tracks the association with a scheduler and run queue. To
/// accommodate the different ways a thread can be accessed (i.e. starting from a
/// thread vs. starting from a run queue), specific locking rules apply to this
/// member of `Thread` (i.e. `Thread::scheduler_queue_state`).
///
/// There are two locks that apply to interactions with the queue state:
///
///  1. `Thread::lock` (or the thread's lock): Protects most of a thread's data
///     members, including the scheduling state (i.e. `SchedulerState`).
///     `SchedulerState::curr_cpu` indicates which CPU and scheduler
///     the thread is currently associated with.
///
///  2. `Scheduler::queue_lock` (or the queue lock): Protects a scheduler's data
///     members, including the run queue and associated bookkeeping. This lock
///     also protects the thread's scheduler queue state member while the thread
///     is associated with a particular scheduler.
///
/// When both a thread's lock and a scheduler's queue lock must be held at
/// the same time, commonly needed during rescheduling and PI operations,
/// the defined lock order is to acquire the thread's lock before the queue
/// lock. Fortunately, most operations start from a thread and proceed to
/// interact with a scheduler (e.g. blocking, unblocking, PI operations),
/// naturally conforming to the required lock order. However, several
/// operations start from a scheduler (e.g. finding the next thread to run,
/// stealing a thread from another CPU), and require some lock juggling to
/// complete their operations.
///
/// Operations that start from a scheduler typically dequeue a thread from a
/// run queue while holding the queue lock protecting that run queue.
/// Locking the thread to complete the operation involves releasing the
/// currently held queue lock, acquiring the thread's lock, and then
/// acquiring either the same queue lock or a different queue lock.
///
/// For example, selecting the next thread to run during a reschedule
/// involves the following lock juggling sequence:
/// 1. With the local queue lock held, dequeue the next thread to run.
/// 2. Release the queue lock.
/// 3. Acquire the next thread's lock.
/// 4. Re-acquire the local queue lock and continue the reschedule.
///
/// Stealing a thread from another CPU involves a similar lock juggling
/// sequence:
/// 1. With the source queue lock held, dequeue the thread to steal and
///    (mostly) disassociate it with the source scheduler.
/// 2. Release the source queue lock.
/// 3. Acquire the stolen thread's lock.
/// 4. Acquire the local queue lock, associate the thread with the local
///    scheduler, and continue the reschedule.
///
/// In both cases, since the thread is no longer in a queue after step 1,
/// it cannot be selected or stolen by another CPU after the queue lock is
/// released. However, because the thread is not yet locked between steps 2 and
/// 3, an operation starting at the thread and holding the thread's lock could
/// interleave with the locking sequence. If such an interleaved operation
/// involves updating the thread's run queue position and/or the associated
/// scheduler's bookkeeping, care must be taken to avoid double-dequeuing the
/// thread, updating the wrong scheduler's bookkeeping, or rescheduling the
/// wrong CPU.
///
/// `QueueDisposition` is an enumeration of the valid combinations
/// of a thread's scheduler queue states that may be used in conjunction with the
/// thread state (i.e. `SchedulerState::state`) to determine how the thread and the
/// associated scheduler can be updated.
///
/// The following state combinations may be observed by operations that start at
/// a thread and hold both the thread's lock and the queue lock:
///
/// 1. `state=Running`, `disposition=Associated`:
///
///    Observable when a thread is running. Because the currently running
///    thread's lock is held over a reschedule, there are no observable
///    transitional states to deal with in PI and affinity change operations.
///
///    Holding the thread lock delays rescheduling and transitioning from `Running`
///    to any other state. The thread's scheduling state and scheduler
///    bookkeeping may be updated by a PI operation or affinity change. The CPU
///    performing the update is obligated to reschedule the CPU the thread is
///    running on when the update is complete.
///
/// 2. `state=Ready`, `disposition=Enqueued`:
///
///    Observable when a thread is waiting in the run queue and is not in the
///    process of rescheduling.
///
///    Holding the queue lock delays the thread from transitioning to `Running`,
///    being stolen, or migrated by another CPU. The thread's scheduling state,
///    scheduler bookkeeping, and scheduler queue state may be updated by a PI
///    operation or affinity change. The CPU performing the update is obligated
///    to reschedule the CPU the thread is associated with if the change might
///    affect the currently running thread.
///
/// 3. `state=Ready`, `disposition=Associated`:
///
///    Observable when a thread is rescheduling and transitioning from `Ready` to
///    `Running` and the lock juggling of the rescheduling CPU races with an
///    update.
///
///    During the reschedule, when the next thread has been dequeued it is
///    expected to be the next thread to run on the CPU. To complete the
///    transition, the scheduler releases the queue lock (allowing this
///    observation from another CPU), acquires the thread lock, and re-acquires
///    the queue lock.
///
///    Holding the thread lock on another CPU delays the completion of the
///    transition, allowing the effective profile, dynamic parameters, and
///    scheduler bookkeeping or affinity to be updated.
///
///    Note: An update of the thread's effective profile and dynamic parameters
///    can invalidate the thread as the correct/best choice to run. The CPU
///    performing the update is obligated to reschedule the CPU the thread is
///    running on, either unconditionally (current behavior) or conditionally if
///    another thread should run instead (future optimization).
///
///    Likewise, a change to the thread's affinity mask may invalidate the CPU
///    the thread is about to run on as a viable option. The CPU performing the
///    update is obligated to reschedule the CPU to cause it to migrate the
///    thread to a viable target.
///
/// 4. `state=Ready`, `disposition=Stolen`:
///
///    Observable when a thread is being stolen and the lock juggling of
///    the stealing CPU races with an update from another CPU.
///
///    When the thread is being stolen, it is dequeued and removed from the
///    previous scheduler's bookkeeping. To complete the steal, the source
///    queue lock is released (allowing this observation from another CPU),
///    the thread lock is acquired, and the destination queue lock is
///    acquired. Since the stolen thread will become the currently running
///    thread on the stealing CPU, rescheduling is unnecessary and can be
///    omitted in a future optimization.
///
///    Holding the thread lock on another CPU delays the steal, allowing the
///    effective profile and dynamic parameters or affinity mask to be updated.
///    In this state, the thread is not associated with any scheduler
///    bookkeeping, but the current CPU of the thread is stale. However, holding the
///    queue lock of the stale CPU allows the CPU performing the update to make a
///    coherent observation of the `stolen_by` member, which can be used to
///    determine if an affinity mask change has invalidated the stealing CPU as a
///    viable option. The updating CPU is obligated to reschedule the stealing
///    CPU if it became an invalid option due to the update.
///
/// 5. `state=Initial,Blocked*,Sleeping,Suspended,Death`,
///    `disposition=Unassociated`:
///
///    Observable only by the CPU performing a reschedule that transitions the
///    current thread from `Running` to one of the non-runnable states. Since a
///    reschedule of the current thread occurs with the thread lock held, and
///    transitioning to a non-runnable state clears the current CPU for the
///    thread, no other CPU can observe this state while holding the thread's
///    lock and a queue lock.
#[pin_init::pin_data]
#[repr(C)]
pub struct SchedulerQueueState {
    /// The WAVLTree node for enqueuing the thread in a run queue.
    #[pin]
    pub run_queue_node: WavlTreeNode<Thread>,

    /// The id of the CPU currently in the process of stealing the thread, or
    /// `INVALID_CPU` if the thread is not being stolen.
    pub stolen_by: CpuNum,

    /// Flag indicating whether this thread is associated with a specific CPU's
    /// scheduler and bookkeeping.
    pub active: bool,

    /// Preserves `!Unpin` because `run_queue_node` holds intrusive links to the owning `Thread`.
    #[pin]
    _pin: core::marker::PhantomData<core::marker::PhantomPinned>,
}

impl SchedulerQueueState {
    /// Returns an in-place initializer for a default `SchedulerQueueState`, matching C++
    /// `SchedulerQueueState`'s member initializers.
    #[inline]
    pub fn init() -> impl pin_init::PinInit<Self, core::convert::Infallible> {
        pin_init::pin_init!(Self {
            run_queue_node: WavlTreeNode::new(),
            stolen_by: INVALID_CPU,
            active: false,
            _pin: core::marker::PhantomData,
        })
    }

    /// Sets the thread state to active (i.e. associated with a specific CPU's
    /// scheduler and bookkeeping).
    ///
    /// Returns true if the thread was not previously active.
    pub fn on_insert(&mut self) -> bool {
        let was_active = self.active;
        self.active = true;
        self.stolen_by = INVALID_CPU;
        !was_active
    }

    /// Sets the thread state to inactive (i.e. not associated with a CPU's
    /// scheduler or bookkeeping). If the thread is being stolen from another CPU's
    /// run queue, `stolen_by` must be the CPU id of the stealing CPU, otherwise it
    /// must be `INVALID_CPU`.
    ///
    /// Returns true if the task was previously active.
    pub fn on_remove(&mut self, stolen_by: CpuNum) -> bool {
        let was_active = self.active;
        self.active = false;
        self.stolen_by = stolen_by;
        was_active
    }

    /// Returns true if the thread is currently enqueued in a run queue.
    pub fn in_queue(&self) -> bool {
        self.run_queue_node.in_container()
    }

    /// Returns the disposition of this scheduler queue state. Asserts on invalid
    /// combinations.
    pub fn disposition(&self) -> QueueDisposition {
        if self.active {
            debug_assert_eq!(self.stolen_by, INVALID_CPU);
            if self.in_queue() { QueueDisposition::Enqueued } else { QueueDisposition::Associated }
        } else {
            debug_assert!(!self.in_queue());
            if self.stolen_by == INVALID_CPU {
                QueueDisposition::Unassociated
            } else {
                QueueDisposition::Stolen
            }
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct WaitQueueInheritedSchedulerState {
    pub ipvs: InheritedProfileValues,
    pub start_time: SchedTime, // TODO(johngro): Do we need this?
    pub finish_time: SchedTime,
    pub time_slice_ns: SchedDuration,
    pub time_slice_used_ns: SchedDuration,
}

impl Default for WaitQueueInheritedSchedulerState {
    #[inline]
    fn default() -> Self {
        Self {
            ipvs: InheritedProfileValues::default(),
            start_time: SchedTime::from_raw(0),
            finish_time: SchedTime::from_raw(0),
            time_slice_ns: SchedDuration::from_raw(0),
            time_slice_used_ns: SchedDuration::from_raw(0),
        }
    }
}

impl WaitQueueInheritedSchedulerState {
    /// Resets this state to its default (newly constructed) values.
    #[inline]
    pub fn reset(&mut self) {
        self.ipvs = InheritedProfileValues::default();
        self.start_time = SchedTime::from_raw(0);
        self.finish_time = SchedTime::from_raw(0);
        self.time_slice_ns = SchedDuration::from_raw(0);
        self.time_slice_used_ns = SchedDuration::from_raw(0);
    }

    /// If we have extra validation enabled, and this queue is no longer
    /// inheriting any deadline pressure (even if there are still waiters),
    /// then reset the dynamic parameters as well.
    ///
    /// The dynamic parameters (start time, finish time, time slice) are
    /// technically undefined when we are not inheriting any utilization.  Fair
    /// thread do not have defined dynamic parameters when they are blocked.
    ///
    /// In a production build with no extra validation checks, it should not be
    /// necessary to ever touch them once they become undefined. Their values
    /// will be overwritten later on if/when they do finally become defined
    /// again.  In a build with extra checks enabled, however, it can be
    /// beneficial to reset them to known default values when they are in the
    /// "undefined" state, in order to make it easier to catch an accidental use
    /// of the parameters when they have no defined meaning.
    #[inline]
    pub fn reset_dynamic_parameters(&mut self) {
        if cfg!(scheduler_extra_invariant_validation) {
            assert!(self.ipvs.uncapped_utilization == SchedUtilization::from_raw(0));
            assert!(self.ipvs.min_deadline == SchedDuration::from_raw(i64::MAX));
            self.start_time = SchedTime::from_raw(0);
            self.finish_time = SchedTime::from_raw(0);
            self.time_slice_ns = SchedDuration::from_raw(0);
            self.time_slice_used_ns = SchedDuration::from_raw(0);
        }
    }

    /// Asserts (when extra validation is enabled) that the dynamic parameters are reset.
    #[inline]
    pub fn assert_dynamic_parameters_are_reset(&self) {
        if cfg!(scheduler_extra_invariant_validation) {
            assert!(self.ipvs.uncapped_utilization == SchedUtilization::from_raw(0));
            assert!(self.ipvs.min_deadline == SchedDuration::from_raw(i64::MAX));
            assert!(self.start_time == SchedTime::from_raw(0));
            assert!(self.finish_time == SchedTime::from_raw(0));
            assert!(self.time_slice_ns == SchedDuration::from_raw(0));
            assert!(self.time_slice_used_ns == SchedDuration::from_raw(0));
        }
    }

    /// Asserts (when extra validation is enabled) that this state is reset.
    #[inline]
    pub fn assert_is_reset(&self) {
        if cfg!(scheduler_extra_invariant_validation) {
            assert!(self.ipvs.total_weight == SchedWeight::from_raw(0));
            self.assert_dynamic_parameters_are_reset();
        }
    }

    /// Get the effective profile of an `OwnedWaitQueue`. The effective profile of an
    /// `OwnedWaitQueue` is the composition of the effective profiles of all the
    /// threads currently waiting in that queue. As such, the effective profile may
    /// change as threads are added to or removed from the queue or when the
    /// effective profile of any thread in the queue changes, either due to base
    /// profile changes or transitive propagation of upstream profile changes from
    /// owned wait queues that they own.
    #[inline]
    pub fn get_effective_profile(&self) -> EffectiveProfile {
        let mut ep = EffectiveProfile {
            weight: SchedWeight::from_raw(0),
            capacity_ns: SchedCompactDuration::from_raw(0),
            deadline_ns: SchedCompactDuration::from_raw(0),
            utilization: SchedUtilization::from_raw(0),
            critical: false,
            #[cfg(scheduler_extra_invariant_validation)]
            dirty_flags: EffectiveProfile::DIRTY_FLAG_CLEAN,
        };
        self.ipvs.assert_consistency();
        if self.ipvs.uncapped_utilization > SchedUtilization::from_raw(0) {
            let utilization =
                core::cmp::min(K_THREAD_UTILIZATION_MAX, self.ipvs.uncapped_utilization);
            let capacity = SchedDuration::from(utilization * self.ipvs.min_deadline);
            ep.set_deadline(
                SchedDeadlineParams {
                    capacity_ns: capacity,
                    deadline_ns: self.ipvs.min_deadline,
                    utilization,
                },
                self.ipvs.critical_count > 0,
            );
        } else {
            ep.set_fair(self.ipvs.total_weight);
        }
        ep
    }
}

// SubtreeInvariants layout assertions
zr::static_assert!(core::mem::size_of::<SubtreeInvariants>() == 16);
zr::static_assert!(core::mem::align_of::<SubtreeInvariants>() == 8);
zr::static_assert!(core::mem::offset_of!(SubtreeInvariants, min_finish_time) == 0);
zr::static_assert!(core::mem::offset_of!(SubtreeInvariants, min_weight) == 8);

// InheritedProfileValues layout assertions
zr::static_assert!(core::mem::size_of::<InheritedProfileValues>() == 32);
zr::static_assert!(core::mem::align_of::<InheritedProfileValues>() == 8);
zr::static_assert!(core::mem::offset_of!(InheritedProfileValues, total_weight) == 0);
zr::static_assert!(core::mem::offset_of!(InheritedProfileValues, uncapped_utilization) == 8);
zr::static_assert!(core::mem::offset_of!(InheritedProfileValues, min_deadline) == 16);
zr::static_assert!(core::mem::offset_of!(InheritedProfileValues, critical_count) == 24);

// EffectiveProfile layout assertions
zr::static_assert!(core::mem::size_of::<EffectiveProfile>() == 32);
zr::static_assert!(core::mem::align_of::<EffectiveProfile>() == 8);
zr::static_assert!(core::mem::offset_of!(EffectiveProfile, weight) == 0);
zr::static_assert!(core::mem::offset_of!(EffectiveProfile, capacity_ns) == 8);
zr::static_assert!(core::mem::offset_of!(EffectiveProfile, deadline_ns) == 12);
zr::static_assert!(core::mem::offset_of!(EffectiveProfile, utilization) == 16);
zr::static_assert!(core::mem::offset_of!(EffectiveProfile, critical) == 24);
#[cfg(scheduler_extra_invariant_validation)]
zr::static_assert!(core::mem::offset_of!(EffectiveProfile, dirty_flags) == 28);

// SchedulerState layout assertions
zr::static_assert!(core::mem::size_of::<SchedulerState>() == 248);
zr::static_assert!(core::mem::align_of::<SchedulerState>() == 8);
zr::static_assert!(core::mem::offset_of!(SchedulerState, start_time) == 0);
zr::static_assert!(core::mem::offset_of!(SchedulerState, finish_time) == 8);
zr::static_assert!(core::mem::offset_of!(SchedulerState, activation_count) == 16);
zr::static_assert!(core::mem::offset_of!(SchedulerState, subtree_invariants) == 24);
zr::static_assert!(core::mem::offset_of!(SchedulerState, state) == 40);
zr::static_assert!(core::mem::offset_of!(SchedulerState, demand_migration_pending) == 41);
zr::static_assert!(core::mem::offset_of!(SchedulerState, demand_migration_target) == 42);
zr::static_assert!(core::mem::offset_of!(SchedulerState, variable_reservation_cpu) == 43);
zr::static_assert!(core::mem::offset_of!(SchedulerState, deadline_reservation_cpu) == 44);
zr::static_assert!(core::mem::offset_of!(SchedulerState, deadline_reservation_slot) == 45);
zr::static_assert!(core::mem::offset_of!(SchedulerState, base_profile) == 48);
zr::static_assert!(core::mem::offset_of!(SchedulerState, inherited_profile_values) == 80);
zr::static_assert!(core::mem::offset_of!(SchedulerState, effective_profile) == 112);
zr::static_assert!(core::mem::offset_of!(SchedulerState, time_slice_ns) == 144);
zr::static_assert!(core::mem::offset_of!(SchedulerState, time_slice_used_ns) == 152);
zr::static_assert!(core::mem::offset_of!(SchedulerState, runtime_ns) == 160);
zr::static_assert!(core::mem::offset_of!(SchedulerState, expected_runtime_ns) == 168);
zr::static_assert!(core::mem::offset_of!(SchedulerState, banked_runtime_ns) == 176);
zr::static_assert!(core::mem::offset_of!(SchedulerState, estimated_energy_consumption_nj) == 184);
zr::static_assert!(core::mem::offset_of!(SchedulerState, last_started_running) == 192);
zr::static_assert!(core::mem::offset_of!(SchedulerState, flow_id) == 200);
zr::static_assert!(core::mem::offset_of!(SchedulerState, curr_cpu) == 208);
zr::static_assert!(core::mem::offset_of!(SchedulerState, last_cpu) == 212);
zr::static_assert!(core::mem::offset_of!(SchedulerState, hard_affinity) == 216);
zr::static_assert!(core::mem::offset_of!(SchedulerState, soft_affinity) == 220);
zr::static_assert!(core::mem::offset_of!(SchedulerState, demand_migration_next_eval_time) == 224);
zr::static_assert!(core::mem::offset_of!(SchedulerState, variable_reservation_until) == 232);
zr::static_assert!(core::mem::offset_of!(SchedulerState, deadline_reservation_utilization) == 240);

// SchedulerQueueState layout assertions
zr::static_assert!(core::mem::size_of::<SchedulerQueueState>() == 40);
zr::static_assert!(core::mem::align_of::<SchedulerQueueState>() == 8);
zr::static_assert!(core::mem::offset_of!(SchedulerQueueState, run_queue_node) == 0);
zr::static_assert!(core::mem::offset_of!(SchedulerQueueState, stolen_by) == 32);
zr::static_assert!(core::mem::offset_of!(SchedulerQueueState, active) == 36);

// WaitQueueInheritedSchedulerState layout assertions
zr::static_assert!(core::mem::size_of::<WaitQueueInheritedSchedulerState>() == 64);
zr::static_assert!(core::mem::align_of::<WaitQueueInheritedSchedulerState>() == 8);
zr::static_assert!(core::mem::offset_of!(WaitQueueInheritedSchedulerState, ipvs) == 0);
zr::static_assert!(core::mem::offset_of!(WaitQueueInheritedSchedulerState, start_time) == 32);
zr::static_assert!(core::mem::offset_of!(WaitQueueInheritedSchedulerState, finish_time) == 40);
zr::static_assert!(core::mem::offset_of!(WaitQueueInheritedSchedulerState, time_slice_ns) == 48);
zr::static_assert!(
    core::mem::offset_of!(WaitQueueInheritedSchedulerState, time_slice_used_ns) == 56
);

// RunQueue layout assertions
zr::static_assert!(core::mem::size_of::<RunQueue>() == 32);
zr::static_assert!(core::mem::align_of::<RunQueue>() == 8);

/// A coherent pair of corresponding time/ticks values in the monotonic and
/// boot timelines.
#[derive(Debug, Clone, Copy)]
pub struct SchedMonoTimeAndBootTicks {
    pub mono_time: SchedTime,
    pub boot_ticks: zx_types::zx_instant_boot_ticks_t,
}

/// Consistent snapshot of a [`Scheduler`]'s power domain and power level state.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct SchedulerPowerStateSnapshot {
    /// ID of the associated power domain, if any.
    pub domain_id: Option<u32>,
    /// Currently active power level index, if any.
    pub active_power_level: Option<u8>,
    /// Current 0-based idle state index, if any.
    pub idle_state_index: Option<u8>,
    /// Active power consumption coefficient in nanowatts.
    pub active_power_coefficient_nw: u64,
    /// Steady-state idle power consumption in nanowatts.
    pub idle_power_nw: u64,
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

    /// Initializes the C++-managed fields of a `Scheduler` in place (`rust_state_`, `queue_lock_`,
    /// and `rust_tail_.save_state_list`).
    ///
    /// # Safety
    ///
    /// - `out` must be non-null, properly aligned for `Scheduler`, point to writable storage for
    ///   one `Scheduler`, and be exclusively accessed for the duration of this call.
    /// - `*out` must remain pinned in memory after initialization because `RunQueue()` installs
    ///   self-referential WAVL-tree sentinel pointers.
    /// - `cpp_scheduler_init` leaves `rust_tail_.power_state` as zero-initialized `OpaqueStorage`;
    ///   the caller must explicitly write `PowerState::new()` into `tail.power_state` before
    ///   forming any `&Scheduler` reference or accessing `power_state`.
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

/// Returns the power cost of `cpu` at `rate` in `power_domain_set`
/// (`PowerDomainSet::lookup_power_cost`).
#[inline(never)]
fn lookup_power_cost(
    power_domain_set: &PowerDomainSet,
    cpu: CpuNum,
    rate: SchedProcessingRate,
) -> u64 {
    // Out of line: inlining the lookup into `Scheduler::find_target_cpu` grows it (x64).
    power_domain_set.lookup_power_cost(cpu, rate)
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
pub const USER_PROCESSING_RATE_SCALE: u64 = 1000;

/// Number of fractional bits in the userspace CPU performance scale format.
const USER_SCALE_FRACTIONAL_BITS: usize = u32::BITS as usize;

/// The fixed-point format of the userspace CPU performance scale.
type UserScale = Fixed<u64, USER_SCALE_FRACTIONAL_BITS>;

/// Converts a userspace CPU performance scale to a `SchedProcessingRate` value.
///
/// The returned value will always be greater than zero.
#[inline]
pub fn to_sched_processing_rate(
    value: zx_types::zx_cpu_performance_scale_t,
) -> SchedProcessingRate {
    let raw = ((value.integer_part as u64) << USER_SCALE_FRACTIONAL_BITS)
        | (value.fractional_part as u64);
    let user_scale = UserScale::from_raw(raw);
    let performance_scale = SchedProcessingRate::from(Fixed::<i64, 31>::from_fixed(user_scale));
    performance_scale.clamp(
        SchedProcessingRate::from(Fixed::epsilon()),
        SchedProcessingRate::from(Fixed::from_integer(1)),
    )
}

/// Converts a `SchedProcessingRate` value to a userspace CPU performance scale.
#[inline]
pub fn to_user_performance_scale(
    value: SchedProcessingRate,
) -> zx_types::zx_cpu_performance_scale_t {
    let user_scale = UserScale::from_fixed(value.into_fixed());
    let integral = user_scale.integral().raw_value() >> USER_SCALE_FRACTIONAL_BITS;
    let fractional = user_scale.fraction().raw_value();
    zx_types::zx_cpu_performance_scale_t {
        integer_part: integral as u32,
        fractional_part: fractional as u32,
    }
}

/// `PowerLevelControlState` encapsulates the CPU energy model and power level control interface
/// state for energy aware scheduling.
///
/// Instances of `PowerLevelControlState` are protected by the scheduler's `queue_lock`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct PowerLevelControlState {
    /// The normalized processing rate of this processor at its current active power level.
    pub processing_rate: SchedProcessingRate,
    /// The reciprocal of the normalized processing rate.
    pub processing_rate_reciprocal: SchedProcessingRate,
    /// The potentially pending update to the normalized processing rate. This value is set
    /// whenever the power level controller acknowledges completion of a power level change request.
    pub updated_processing_rate: SchedProcessingRate,
    pub default_processing_rate: SchedProcessingRate,
    /// The maximum processing rate of this processor. Initially set from the CPU topology
    /// data and updated whenever the energy model is set/updated by userspace.
    pub max_processing_rate: SchedProcessingRate,
    /// The min and max effective processing rate for this processor. These
    /// values influence both the actual processing rate of the power domain the
    /// processor belongs to and the effective processing rate of this specific
    /// processor.
    ///
    /// Initially set to 0.0 and updated by userspace to effect performance limits policy.
    pub processing_rate_limit_min: SchedProcessingRate,
    /// Initially set to 1.0 and updated by userspace to effect performance limits policy.
    pub processing_rate_limit_max: SchedProcessingRate,
    /// The power coefficient for the current active power level.
    pub active_power_coefficient_nw: u64,
    /// The steady-state idle power consumption in nanowatts for the current idle state and active
    /// OPP.
    pub idle_power_nw: u64,
    pub pending_update_request: PowerLevelUpdateRequest,
    /// True if there is a pending request to change the active power level.
    pub has_pending_update_request: bool,
    /// True if an active power level update succeeded and `active_power_coefficient_nw` and
    /// `idle_power_nw` must be re-latched on the next `update_processing_rate` even if
    /// `updated_processing_rate == processing_rate`.
    pub has_pending_power_coefficient_update: bool,
}

impl PowerLevelControlState {
    /// Returns the given demand clamped to the current rate limits.
    ///
    /// Note that the minimum limit can be greater than the maximum limit, in
    /// which case the maximum limit takes precedence to correctly support using
    /// the maximum for thermal mitigation.
    #[inline]
    pub fn clamp_demand(&self, demand: SchedUtilization) -> SchedUtilization {
        let min_limit =
            core::cmp::min(self.processing_rate_limit_min, self.processing_rate_limit_max);
        demand.clamp(min_limit, self.processing_rate_limit_max)
    }

    /// Returns the maximum processing rate of this processor, clamped to the
    /// current performance limits.
    #[inline]
    pub fn clamped_max_processing_rate(&self) -> SchedProcessingRate {
        core::cmp::min(self.max_processing_rate, self.processing_rate_limit_max)
    }

    /// Returns true if there is a pending update to the processing rate or power coefficients that
    /// has not yet been processed by the scheduler. Checked by `reschedule_common` after
    /// accounting has been updated for the runtime segment covering the previous OPP.
    #[inline]
    pub fn is_processing_rate_update_pending(&self) -> bool {
        self.processing_rate != self.updated_processing_rate
            || self.has_pending_power_coefficient_update
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct BandwidthReservationEntry {
    pub finish_time: SchedTime,
    pub utilization: SchedUtilization,
    pub tid: zx_types::zx_koid_t,
}

impl BandwidthReservationEntry {
    /// Creates an empty, invalid reservation entry.
    #[inline]
    pub const fn new() -> Self {
        Self {
            finish_time: SchedTime::from_raw(0),
            utilization: SchedUtilization::from_raw(0),
            tid: zx_types::ZX_KOID_INVALID,
        }
    }

    /// Returns whether this entry currently holds a valid thread reservation.
    #[inline]
    pub const fn is_valid(&self) -> bool {
        self.tid != zx_types::ZX_KOID_INVALID
    }

    /// Marks this entry as invalid.
    #[inline]
    pub fn reset(&mut self) {
        self.tid = zx_types::ZX_KOID_INVALID;
    }
}

impl Default for BandwidthReservationEntry {
    fn default() -> Self {
        Self::new()
    }
}

/// # Bandwidth Reservation Cache
///
/// Bandwidth Reservation Cache (BRC) is an approximation of the robust Bandwidth
/// Reservation (BR) algorithm that trades off temporary inaccuracy, compared to
/// BR, for increased efficiency and scalability when determining processor
/// execution rates from workload bandwidth demands.
///
/// ## Instantaneous vs. Reserved Demand
///
/// The execution rate R_{p,\omega} of processor p must be sufficient to meet the
/// bandwidth demand U_{p,A} of the set of active tasks A running on the
/// processor:
///
///   U_{p,A} = \sum_{i \in A} U_i \le R_{p,\omega}
///
/// Where the execution rate R_{p,\omega} is in the set of operating points
/// available to processor p:
///
///   R_{p,\omega} \in \{ R_{p,1}, R_{p,2}, ..., R_{p,n} \} : 0 \le R_{p,\omega} \le 1
///
/// While it is correct to raise the execution rate to the minimum viable
/// operating point when instantaneous demand on the processor increases, naively
/// decreasing the execution rate when instantaneous demand decreases can result
/// in missed deadlines. When task i blocks, the scheduler is still obligated to
/// complete the task's remaining work for its pending job J_{i,k} by its finish
/// time f_{i,k}. Reducing the execution rate prevents other tasks from getting
/// sufficiently ahead using the slack time created by the blocking task, which
/// could cause the other tasks to miss their deadlines if the blocking task
/// unblocks before its pending job expires.
///
/// Instead of immediately removing a blocking task's demand from the processor's
/// total demand, the task's demand removal is deferred. The demand is reserved
/// until it is certain that the commitment to the pending job has expired or
/// migrated to a different processor.
///
/// ## Bandwidth Reservation
///
/// The robust BR algorithm splits total processor demand into two demand pools:
///
///   U_{p,A}: The sum of demands for the set A of actively runnable tasks.
///   U_{p,D}: The sum of demands for the set D of recently blocked tasks whose
///   pending jobs have not yet expired or migrated to a different processor.
///
/// The required processing rate is then determined by the sum of both pools:
///
///   U_{p,A} + U_{p,D} \le R_{p,\omega}
///
/// Scheduling and power management operations are modified to manage the demand
/// pools:
///
/// ### On Task Block
///
/// Move the demand U_i of task i from the active pool to the deferred pool:
///
///   U_{p,A} = U_{p,A} - U_i
///   U_{p,D} = U_{p,D} + U_i
///
/// Because total demand is unchanged, the required processing rate is also
/// unchanged.
///
/// ### On Task Wakeup
///
/// If the task i still has a pending job (i.e. f_{i,k} has not expired), move
/// its demand from the deferred pool of the last processor p it ran on to the
/// active pool of the processor q it is currently assigned to, which may be the
/// same processor:
///
///   U_{p,D} = U_{p,D} - U_i
///   U_{q,A} = U_{q,A} + U_i
///
/// If the total demand of processor q increases, a higher processing rate may be
/// required.
///
/// ### On Finish Time Expiration
///
/// When blocked task i's finish time f_{i,k} passes, its reservation is no
/// longer needed and is removed from the deferred pool of the last processor p
/// it ran on:
///
///   U_{p,D} = U_{p,D} - U_i
///
/// Because the total demand decreases, a lower processing rate may be viable.
///
/// ### On Demand Change
///
/// If the demand of task i changes while it has a pending job, due to bandwidth
/// inheritance or a profile change, either the active demand pool or the
/// deferred demand pool of its assigned processor p must be updated:
///
///   \delta U_i = U_i' - U_i
///
///   Runnable: U_{p,A} = U_{p,A} + \delta U_i
///   Blocked:  U_{p,D} = U_{p,D} + \delta U_i
///
/// The total demand change may require a change in processing rate.
///
/// ## Challenges
///
/// The BR algorithm is robust in that it guarantees adequate processor bandwidth
/// is available to meet _viable_ workload demands only for as long as absolutely
/// necessary. However, its implementation can increase complexity and lock
/// contention.
///
/// Finish time expiration can be implemented using per-CPU deferred reservation
/// queues, which track all of the blocked tasks that most recently ran on a CPU
/// having pending finish times that have not expired. The deferred reservation
/// queue is similar to a run queue ordered by finish time, and needs to be
/// updated when each deferred reservation expires or when a task blocks,
/// unblocks, migrates, or changes demand. While the demand queue can reuse the
/// same metadata used for run queues, it complicates potential per-thread space
/// savings and increases the potential for cross-processor contention when
/// removing tasks from the deferral queue during the aforementioned thread
/// operations.
///
/// ## A Simplifying Local Approximation
///
/// The challenges of the BR algorithm can be mitigated using a processor-local
/// cache of demand reservations, hence the name Bandwidth Reservation Cache.
/// Like BR, BRC maintains active and deferred reservations that sum to determine
/// the required processing rate. The key difference with BRC is that deferred
/// demand is tracked locally in a limited size cache of recently blocked tasks
/// that is not updated when (most) cross-processor thread operations occur. This
/// can result in higher apparent bandwidth demand than is strictly necessary,
/// but for a limited amount of time.
///
/// BRC maintains an array of (i, f_{i,k}, U_i) entries tracking up to N deferred
/// bandwidth reservations. Updating the active and deferred bandwidth
/// reservations follows a similar process to BR when tasks block and unblock,
/// but avoids changing deferred bandwidth reservations for remote processors in
/// most cases.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct BandwidthReservationCache<const N: usize> {
    pub entries: [BandwidthReservationEntry; N],
    /// The total utilization of the deferred reservations tracked by the cache.
    pub total_deferred_utilization: SchedUtilization,
}

impl<const N: usize> Default for BandwidthReservationCache<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> BandwidthReservationCache<N> {
    /// Creates an empty `BandwidthReservationCache` with no active reservations.
    #[inline]
    pub const fn new() -> Self {
        const { assert!(N > 0) };
        Self {
            entries: [BandwidthReservationEntry::new(); N],
            total_deferred_utilization: SchedUtilization::from_raw(0),
        }
    }

    /// Returns the total utilization of the deferred reservations tracked by the cache.
    #[inline]
    pub const fn total_deferred_utilization(&self) -> SchedUtilization {
        self.total_deferred_utilization
    }

    /// Adds the given thread, finish time, and utilization to the cache. If the
    /// given `tid` is already in the cache, the entry is updated and the previous
    /// utilization is returned.
    ///
    /// Returns the utilization of the reservation that was replaced or evicted
    /// from the cache, if any. This quantity should be removed from the total
    /// effective utilization bookkeeping.
    pub fn add(
        &mut self,
        tid: zx_types::zx_koid_t,
        finish_time: SchedTime,
        utilization: SchedUtilization,
    ) -> SchedUtilization {
        self.add_with_slot(tid, finish_time, utilization).0
    }

    /// Like `add`, also returning the slot the reservation occupies, or `None` if the cache
    /// was full of reservations with earlier finish times and the new one was not added.
    pub fn add_with_slot(
        &mut self,
        tid: zx_types::zx_koid_t,
        finish_time: SchedTime,
        utilization: SchedUtilization,
    ) -> (SchedUtilization, Option<usize>) {
        const { assert!(N > 0) };
        debug_assert!(tid != zx_types::ZX_KOID_INVALID);
        debug_assert!(utilization >= SchedUtilization::from_raw(0));

        // If there is an existing entry for the tid replace it, otherwise find the
        // first empty element.
        let mut empty_index: Option<usize> = None;
        for (i, entry) in self.entries.iter_mut().enumerate() {
            if entry.tid == tid {
                let utilization_to_remove = entry.utilization;
                self.total_deferred_utilization += utilization - utilization_to_remove;
                debug_assert!(self.total_deferred_utilization >= SchedUtilization::from_raw(0));

                entry.finish_time = finish_time;
                entry.utilization = utilization;
                return (utilization_to_remove, Some(i));
            }
            if empty_index.is_none() && !entry.is_valid() {
                empty_index = Some(i);
            }
        }

        // If there is an empty element, add the new entry there.
        if let Some(idx) = empty_index {
            self.entries[idx] = BandwidthReservationEntry { finish_time, utilization, tid };
            self.total_deferred_utilization += utilization;
            debug_assert!(self.total_deferred_utilization >= SchedUtilization::from_raw(0));
            return (SchedUtilization::from_raw(0), Some(idx));
        }

        // Replace the max finish time when the cache is full. Since N > 0 there will
        // always be at least one element with the max finish time.
        let mut max_idx = 0;
        for i in 1..N {
            if self.entries[i].finish_time > self.entries[max_idx].finish_time {
                max_idx = i;
            }
        }

        if self.entries[max_idx].finish_time > finish_time {
            let utilization_to_remove = self.entries[max_idx].utilization;
            self.total_deferred_utilization += utilization - utilization_to_remove;
            debug_assert!(self.total_deferred_utilization >= SchedUtilization::from_raw(0));

            self.entries[max_idx] = BandwidthReservationEntry { finish_time, utilization, tid };
            return (utilization_to_remove, Some(max_idx));
        }

        (utilization, None)
    }

    /// Like `add`, for reservations that all share the same horizon (variable demand: one fair
    /// period from `now`): entries that have expired at `now` are reclaimed first, and when the
    /// cache is still full the entry expiring soonest is evicted rather than the new entry being
    /// dropped, since the new reservation has the most of its period left.
    ///
    /// Returns true if the reservation was added.
    pub fn add_evicting_expired(
        &mut self,
        tid: zx_types::zx_koid_t,
        now: SchedTime,
        finish_time: SchedTime,
        utilization: SchedUtilization,
    ) -> bool {
        const { assert!(N > 0) };
        self.prune(now);
        let mut empty_or_self: Option<usize> = None;
        let mut earliest_idx = 0;
        for (i, entry) in self.entries.iter().enumerate() {
            if entry.tid == tid || (!entry.is_valid() && empty_or_self.is_none()) {
                empty_or_self = Some(i);
                if entry.tid == tid {
                    break;
                }
            }
            if entry.finish_time < self.entries[earliest_idx].finish_time {
                earliest_idx = i;
            }
        }
        let idx = empty_or_self.unwrap_or(earliest_idx);
        let replaced = self.entries[idx];
        if replaced.is_valid() {
            self.total_deferred_utilization -= replaced.utilization;
        }
        self.entries[idx] = BandwidthReservationEntry { finish_time, utilization, tid };
        self.total_deferred_utilization += utilization;
        debug_assert!(self.total_deferred_utilization >= SchedUtilization::from_raw(0));
        true
    }

    /// Removes the given `tid` from the cache, if present.
    ///
    /// Returns the utilization of the reservation that was removed from the cache,
    /// if any.
    pub fn remove(&mut self, tid: zx_types::zx_koid_t) -> SchedUtilization {
        for entry in self.entries.iter_mut() {
            if entry.tid == tid {
                let utilization_to_remove = entry.utilization;
                self.total_deferred_utilization -= utilization_to_remove;
                debug_assert!(self.total_deferred_utilization >= SchedUtilization::from_raw(0));

                entry.reset();
                return utilization_to_remove;
            }
        }
        SchedUtilization::from_raw(0)
    }

    /// Removes any expired entries with finish times that are less than or equal
    /// to the given time.
    ///
    /// Returns the total utilization of the reservations that were pruned from the
    /// cache, if any.
    pub fn prune(&mut self, now: SchedTime) -> SchedUtilization {
        let mut utilization_to_remove = SchedUtilization::from_raw(0);
        for entry in self.entries.iter_mut() {
            if entry.is_valid() && entry.finish_time <= now {
                utilization_to_remove += entry.utilization;
                self.total_deferred_utilization -= entry.utilization;
                debug_assert!(self.total_deferred_utilization >= SchedUtilization::from_raw(0));

                entry.reset();
            }
        }
        utilization_to_remove
    }

    /// Clears all entries in the cache.
    ///
    /// Returns the total utilization of reservations that were cleared from the
    /// cache, if any.
    pub fn clear(&mut self) -> SchedUtilization {
        let utilization_to_remove = self.total_deferred_utilization;
        self.total_deferred_utilization = SchedUtilization::from_raw(0);
        for entry in self.entries.iter_mut() {
            entry.reset();
        }
        utilization_to_remove
    }

    /// Returns the minimum of the given time and the minimum finish time of any
    /// active entry in the cache.
    pub fn clamp_to_next_finish_time(&self, mut time: SchedTime) -> SchedTime {
        // Find the minimum valid finish time.
        for entry in self.entries.iter() {
            if entry.is_valid() && entry.finish_time < time {
                time = entry.finish_time;
            }
        }
        time
    }
}

#[repr(C)]
pub struct RustSchedulerState {
    /// The run queue of fair scheduled threads ready to run, but not currently running.
    pub fair_run_queue: RunQueue,

    /// The run queue of deadline scheduled threads ready to run, but not currently running.
    pub deadline_run_queue: RunQueue,

    /// The run queue of critical deadline scheduled threads ready to run, but
    /// not currently running.
    pub critical_deadline_run_queue: RunQueue,

    /// Count of the threads running on this CPU, including threads in the run
    /// queue and the currently running thread. Does not include the idle thread.
    pub runnable_task_count: i32,
    _pad1: [u8; 4],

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
    _pad2: [u8; 4],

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
    _pad3: [u8; 7],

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

/// Capacity of `RustSchedulerState::bandwidth_reservation_cache`, shared with
/// `exported_reservation_tids` so the two cannot disagree (C++: `kMaxBandwidthReservations`).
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

// Affine layout assertions
zr::static_assert!(core::mem::size_of::<Affine>() == 24);
zr::static_assert!(core::mem::align_of::<Affine>() == 8);
zr::static_assert!(core::mem::offset_of!(Affine, monotonic_reference_time) == 0);
zr::static_assert!(core::mem::offset_of!(Affine, variable_reference_time) == 8);
zr::static_assert!(core::mem::offset_of!(Affine, slope) == 16);

// PowerLevelControlState layout assertions
zr::static_assert!(core::mem::size_of::<PowerLevelControlState>() == 112);
zr::static_assert!(core::mem::align_of::<PowerLevelControlState>() == 8);
zr::static_assert!(core::mem::offset_of!(PowerLevelControlState, processing_rate) == 0);
zr::static_assert!(core::mem::offset_of!(PowerLevelControlState, processing_rate_reciprocal) == 8);
zr::static_assert!(core::mem::offset_of!(PowerLevelControlState, updated_processing_rate) == 16);
zr::static_assert!(core::mem::offset_of!(PowerLevelControlState, default_processing_rate) == 24);
zr::static_assert!(core::mem::offset_of!(PowerLevelControlState, max_processing_rate) == 32);
zr::static_assert!(core::mem::offset_of!(PowerLevelControlState, processing_rate_limit_min) == 40);
zr::static_assert!(core::mem::offset_of!(PowerLevelControlState, processing_rate_limit_max) == 48);
zr::static_assert!(
    core::mem::offset_of!(PowerLevelControlState, active_power_coefficient_nw) == 56
);
zr::static_assert!(core::mem::offset_of!(PowerLevelControlState, idle_power_nw) == 64);
zr::static_assert!(core::mem::offset_of!(PowerLevelControlState, pending_update_request) == 72);
zr::static_assert!(
    core::mem::offset_of!(PowerLevelControlState, has_pending_update_request) == 104
);
zr::static_assert!(
    core::mem::offset_of!(PowerLevelControlState, has_pending_power_coefficient_update) == 105
);

// BandwidthReservationCache layout assertions
zr::static_assert!(core::mem::size_of::<BandwidthReservationEntry>() == 24);
zr::static_assert!(core::mem::align_of::<BandwidthReservationEntry>() == 8);
zr::static_assert!(
    core::mem::size_of::<BandwidthReservationCache<MAX_BANDWIDTH_RESERVATIONS>>() == 200
);
zr::static_assert!(
    core::mem::align_of::<BandwidthReservationCache<MAX_BANDWIDTH_RESERVATIONS>>() == 8
);
zr::static_assert!(core::mem::size_of::<BandwidthReservationCache<4>>() == 104);
zr::static_assert!(core::mem::align_of::<BandwidthReservationCache<4>>() == 8);
// `Scheduler::init` relies on C++ zero-initializing `bandwidth_reservation_cache`,
// `variable_reservation_cache`, and `pending_update_request` as `OpaqueStorage`.
zr::static_assert!(zx_types::ZX_KOID_INVALID == 0);
zr::static_assert!(ControlInterface::CpuDriver as u64 == 0);

// Make sure `power_management` and the scheduler fixed-point types stay in sync.
const _: fn(SchedProcessingRate) -> crate::power_management::ProcessingRate =
    core::convert::identity;
const _: fn(SchedUtilization) -> crate::power_management::Utilization = core::convert::identity;

// RustSchedulerState layout assertions
zr::static_assert!(core::mem::size_of::<RustSchedulerState>() == 800);
zr::static_assert!(core::mem::align_of::<RustSchedulerState>() == 8);
zr::static_assert!(core::mem::offset_of!(RustSchedulerState, fair_run_queue) == 0);
zr::static_assert!(core::mem::offset_of!(RustSchedulerState, deadline_run_queue) == 32);
zr::static_assert!(core::mem::offset_of!(RustSchedulerState, critical_deadline_run_queue) == 64);
zr::static_assert!(core::mem::offset_of!(RustSchedulerState, runnable_task_count) == 96);
zr::static_assert!(core::mem::offset_of!(RustSchedulerState, weight_total) == 104);
zr::static_assert!(core::mem::offset_of!(RustSchedulerState, scheduled_weight_total) == 112);
zr::static_assert!(core::mem::offset_of!(RustSchedulerState, active_thread) == 120);
zr::static_assert!(core::mem::offset_of!(RustSchedulerState, fair_period) == 128);
zr::static_assert!(core::mem::offset_of!(RustSchedulerState, reciprocal_fair_period) == 136);
zr::static_assert!(core::mem::offset_of!(RustSchedulerState, last_update_time_ns) == 144);
zr::static_assert!(
    core::mem::offset_of!(RustSchedulerState, start_of_current_time_slice_ns) == 152
);
zr::static_assert!(core::mem::offset_of!(RustSchedulerState, target_preemption_time_ns) == 160);
zr::static_assert!(core::mem::offset_of!(RustSchedulerState, total_expected_runtime_ns) == 168);
zr::static_assert!(core::mem::offset_of!(RustSchedulerState, this_cpu) == 176);
zr::static_assert!(core::mem::offset_of!(RustSchedulerState, cluster) == 184);
zr::static_assert!(core::mem::offset_of!(RustSchedulerState, cpu_deactivating) == 192);
zr::static_assert!(core::mem::offset_of!(RustSchedulerState, exported_fair_weight_total) == 200);
zr::static_assert!(core::mem::offset_of!(RustSchedulerState, exported_deadline_utilization) == 208);
zr::static_assert!(
    core::mem::offset_of!(RustSchedulerState, exported_clamped_deadline_utilization) == 216
);
zr::static_assert!(core::mem::offset_of!(RustSchedulerState, exported_fair_utilization) == 224);
zr::static_assert!(
    core::mem::offset_of!(RustSchedulerState, exported_clamped_fair_utilization) == 232
);
zr::static_assert!(
    core::mem::offset_of!(RustSchedulerState, exported_clamped_total_utilization) == 240
);
zr::static_assert!(core::mem::offset_of!(RustSchedulerState, exported_processing_rate) == 248);
zr::static_assert!(core::mem::offset_of!(RustSchedulerState, exported_max_processing_rate) == 256);
zr::static_assert!(core::mem::offset_of!(RustSchedulerState, previous_thread) == 264);
zr::static_assert!(core::mem::offset_of!(RustSchedulerState, critical_deadline_utilization) == 272);
zr::static_assert!(core::mem::offset_of!(RustSchedulerState, active_thread_weight) == 280);
zr::static_assert!(core::mem::offset_of!(RustSchedulerState, fair_affine_transform) == 288);
zr::static_assert!(core::mem::offset_of!(RustSchedulerState, processor_idle_time_ns) == 312);
zr::static_assert!(core::mem::offset_of!(RustSchedulerState, bandwidth_reservation_cache) == 320);
zr::static_assert!(core::mem::offset_of!(RustSchedulerState, power_level_control) == 520);
zr::static_assert!(core::mem::offset_of!(RustSchedulerState, variable_reservation_cache) == 632);
zr::static_assert!(core::mem::offset_of!(RustSchedulerState, exported_reservation_tids) == 736);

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

// DequeueResult layout parity
zr::static_assert!(core::mem::size_of::<DequeueResult>() == 24);
zr::static_assert!(core::mem::align_of::<DequeueResult>() == 8);
zr::static_assert!(core::mem::offset_of!(DequeueResult, thread) == 0);
zr::static_assert!(core::mem::offset_of!(DequeueResult, mono_start_time_ns) == 8);
zr::static_assert!(core::mem::offset_of!(DequeueResult, mono_finish_time_ns) == 16);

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
    /// Emits queue event traces for trace-based scheduler performance analysis.
    ///
    /// Records details about the threads entering/exiting the run queues for various
    /// CPUs, as well as which task on each CPU is currently active. These events are
    /// used for trace analysis to compute statistics about overall utilization,
    /// taking CPU affinity into account.
    ///
    /// # Safety
    /// `thread` must point to a valid `Thread` associated with `self` or locked by
    /// the caller, and the caller must hold `queue_lock_`.
    unsafe fn trace_thread_queue_event(
        &self,
        name: &'static ktrace::InternedString,
        thread: *const Thread,
    ) {
        // Traces marking the end of a queue/dequeue operation have arguments encoded
        // as follows:
        //
        // arg0[ 0..64] : TID
        //
        // arg1[ 0..15] : CPU availability mask.
        // arg1[16..19] : CPU_ID of the affected queue.
        // arg1[20..27] : Number of runnable tasks on this CPU after the queue event.
        // arg1[28..28] : 1 == fair, 0 == deadline
        // arg1[29..29] : 1 == eligible, 0 == ineligible
        // arg1[30..30] : 1 == idle thread, 0 == normal thread
        //
        if SCHEDULER_QUEUE_TRACING_ENABLED {
            // SAFETY: `thread` is associated with `self` or locked by the caller, and
            // `queue_lock_` is held. We project fields through raw pointers rather than forming
            // `&SchedulerState` or `&EffectiveProfile` because `steal_work` calls this under
            // `queue_lock_` alone while `dirty_flags` may be modified under `thread`'s lock alone.
            unsafe {
                // TODO(johngro): plumb this in from above
                let now = crate::platform_rs::timer::current_mono_time().0;
                let state_ptr = Thread::scheduler_state_raw(thread);
                let ep_ptr = &raw const (*state_ptr).effective_profile;
                let is_fair = EffectiveProfile::discipline_raw(ep_ptr) == SchedDiscipline::Fair;
                let eligible = is_fair || ((*state_ptr).start_time.raw_value() <= now);

                let sched_state = self.state.get();
                let active_thread = (*sched_state).active_thread;
                let active_is_not_idle =
                    !active_thread.is_null() && !Thread::is_idle_ptr(active_thread);

                let cnt = (*sched_state).fair_run_queue.len()
                    + (*sched_state).critical_deadline_run_queue.len()
                    + (*sched_state).deadline_run_queue.len()
                    + (if active_is_not_idle { 1 } else { 0 });

                let effective_cpu_mask =
                    SchedulerState::get_effective_cpu_mask_raw(state_ptr, peek_active_mask())
                        as u64;
                let this_cpu = self.this_cpu() as u64;
                let is_idle = Thread::is_idle_ptr(thread);

                let arg0 = Thread::tid_ptr(thread);
                let arg1 = (effective_cpu_mask & 0xFFFF)
                    | (core::cmp::min(this_cpu, 0xF) << 16)
                    | ((core::cmp::min(cnt as u64, 0xFF)) << 20)
                    | ((if is_fair { 1u64 } else { 0u64 }) << 28)
                    | ((if eligible { 1u64 } else { 0u64 }) << 29)
                    | ((if is_idle { 1u64 } else { 0u64 }) << 30);

                ktrace::cpu_instant!(
                    "kernel:probe",
                    name,
                    "arg0" => arg0,
                    "arg1" => arg1
                );
            }
        }
    }

    /// Returns a new flow id when flow tracing is enabled, zero otherwise.
    fn next_flow_id(&self) -> u64 {
        if local_ktrace_level_enabled!(FLOW) { flow_id::generate() } else { 0 }
    }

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

    /// Unconditionally perform an expensive check of as many scheduler invariants
    /// as we can. Usually, this is not called directly; the `validate_invariants`
    /// version (which is gated on a default-off build option) is preferred.
    ///
    /// # Safety
    /// The caller must ensure that `queue_lock_` is held and that a
    /// `ChainLockTransaction` is active on the current CPU (the C++ equivalent of
    /// holding the `chainlock_transaction_token` capability).
    pub unsafe fn validate_invariants_unconditional(&self) {
        let observe_fair_thread = |t: *const Thread| {
            // We are holding the scheduler's queue lock, and observing threads which
            // are either active, or members of our queues, so it is OK for us to
            // read a thread's effective profile discipline, even though we don't
            // explicitly hold the thread's lock. Other fields of the effective
            // profile (the dirty flags) may be written by a CPU holding only the
            // thread's lock, so no reference to the profile is formed here.
            //
            // SAFETY: `t` is a valid thread which is active in, or queued on, this
            // scheduler, and `queue_lock_` is held, which keeps its effective
            // profile weight stable.
            let discipline = unsafe {
                EffectiveProfile::discipline_raw(
                    &raw const (*Thread::scheduler_state_raw(t)).effective_profile,
                )
            };
            assert!(
                discipline == SchedDiscipline::Fair,
                "Fair thread {} has non-fair effective profile",
                // SAFETY: `t` is valid.
                unsafe { Thread::tid_ptr(t) }
            );

            // If we have dirty tracking enabled for effective profiles (only enabled in
            // builds with extra scheduler state validation enabled) we can try to make
            // some extra checks.
            //
            // 1) If we know that the current base profile is clean, we can assert that
            //    the base profile is fair.
            // 2) If we know that the current IPVs are clean, we can assert that the IPV
            //    utilization is zero.
            //
            // In order to safely observe these things, however, we need to be holding
            // the thread's lock. Threads can change their base profile or IPVs (and
            // the flags which indicate if they are dirty or nor) while only holding
            // their lock. They do not need to be holding the scheduler's queue lock if
            // the thread happens to be running or ready.
            //
            // So, _try_ to get the thread's lock if we don't already hold it, and if we
            // succeed, go ahead a perform our checks. If we fail to get the lock for
            // any reason, just skip the checks this time.
            #[cfg(scheduler_extra_invariant_validation)]
            {
                // Requires `t`'s lock to be held by the current CPU.
                let extra_checks = |t: *const Thread| {
                    // SAFETY: `t` is valid and its lock is held by the current CPU (it
                    // was either already held, or acquired below), so the base profile,
                    // inherited profile values, and dirty flags cannot change while this
                    // reference is live. The reference is formed only after the lock is
                    // held.
                    let ss = unsafe { &*Thread::scheduler_state_raw(t) };
                    let ep = &ss.effective_profile;
                    let bp = &ss.base_profile;
                    let ipv = &ss.inherited_profile_values;

                    if (ep.dirty_flags & EffectiveProfile::DIRTY_FLAG_BASE_DIRTY) == 0 {
                        assert!(
                            bp.is_fair(),
                            "Fair thread {} has clean, but non-fair, base profile",
                            // SAFETY: `t` is valid.
                            unsafe { Thread::tid_ptr(t) }
                        );
                    }
                    if (ep.dirty_flags & EffectiveProfile::DIRTY_FLAG_INHERITED_DIRTY) == 0 {
                        assert!(
                            ipv.uncapped_utilization == SchedUtilization::from_raw(0),
                            "Fair thread {} has clean IPV, but non-zero inherited utilization ({})",
                            // SAFETY: `t` is valid.
                            unsafe { Thread::tid_ptr(t) },
                            ipv.uncapped_utilization.raw_value()
                        );
                    }
                };

                // SAFETY: The caller guarantees that a `ChainLockTransaction` is active
                // on the current CPU.
                let token = unsafe { ChainLockTransaction::assert_active() };
                // SAFETY: `t` is valid, and cannot be destroyed while it is active in,
                // or queued on, this scheduler, whose `queue_lock_` we hold, so its
                // embedded lock outlives this reference.
                let lock = unsafe { &*thread_get_lock(t) };
                if lock.is_held(&token) {
                    extra_checks(t);
                } else if lock.try_acquire_with_options(
                    AllowFinalized::Yes,
                    RecordBackoff::Yes,
                    &token,
                ) {
                    extra_checks(t);
                    lock.release(&token);
                }
            }
        };

        let observe_deadline_thread = |t: *const Thread| {
            // See above for the locking rules for accessing the pieces of effective
            // profile.
            //
            // SAFETY: See `observe_fair_thread`.
            let discipline = unsafe {
                EffectiveProfile::discipline_raw(
                    &raw const (*Thread::scheduler_state_raw(t)).effective_profile,
                )
            };
            assert!(
                discipline == SchedDiscipline::Deadline,
                "Deadline thread {} has non-deadline effective profile",
                // SAFETY: `t` is valid.
                unsafe { Thread::tid_ptr(t) }
            );

            #[cfg(scheduler_extra_invariant_validation)]
            {
                // Requires `t`'s lock to be held by the current CPU.
                let extra_checks = |t: *const Thread| {
                    // SAFETY: See `observe_fair_thread`.
                    let ss = unsafe { &*Thread::scheduler_state_raw(t) };
                    let ep = &ss.effective_profile;
                    let bp = &ss.base_profile;
                    let ipv = &ss.inherited_profile_values;

                    if ep.dirty_flags == EffectiveProfile::DIRTY_FLAG_CLEAN {
                        assert!(
                            bp.is_deadline()
                                || (ipv.uncapped_utilization > SchedUtilization::from_raw(0)),
                            "Deadline thread {} has a clean effective profile, but neither a \
                             deadline base profile ({}), nor a non-zero inherited utilization ({})",
                            // SAFETY: `t` is valid.
                            unsafe { Thread::tid_ptr(t) },
                            if bp.is_fair() { "Fair" } else { "Deadline" },
                            ipv.uncapped_utilization.raw_value()
                        );
                    }
                };

                // SAFETY: See `observe_fair_thread`.
                let token = unsafe { ChainLockTransaction::assert_active() };
                // SAFETY: See `observe_fair_thread`.
                let lock = unsafe { &*thread_get_lock(t) };
                if lock.is_held(&token) {
                    extra_checks(t);
                } else if lock.try_acquire_with_options(
                    AllowFinalized::Yes,
                    RecordBackoff::Yes,
                    &token,
                ) {
                    extra_checks(t);
                    lock.release(&token);
                }
            }
        };

        // SAFETY: `queue_lock_` is held, so the run queues are stable while we
        // iterate them and the observers only read thread state.
        for t in unsafe { &*self.fair_run_queue() }.iter() {
            observe_fair_thread(t);
        }

        // SAFETY: As above.
        for t in unsafe { &*self.critical_deadline_queue() }.iter() {
            observe_deadline_thread(t);
        }

        // SAFETY: As above.
        for t in unsafe { &*self.deadline_queue() }.iter() {
            observe_deadline_thread(t);
        }

        // SAFETY: `queue_lock_` is held, synchronizing access to `active_thread`.
        let active_thread = unsafe { (*self.state.get()).active_thread };
        assert!(!active_thread.is_null());
        // SAFETY: `active_thread` is non-null and is active on this scheduler, so
        // reading its effective profile discipline under `queue_lock_` is safe (see
        // above).
        let active_discipline = unsafe {
            EffectiveProfile::discipline_raw(
                &raw const (*Thread::scheduler_state_raw(active_thread)).effective_profile,
            )
        };
        if active_discipline == SchedDiscipline::Fair {
            observe_fair_thread(active_thread);
        } else {
            assert!(active_discipline == SchedDiscipline::Deadline);
            observe_deadline_thread(active_thread);
        }
    }

    /// Performs an expensive check of scheduler invariants when the
    /// `scheduler_extra_invariant_validation` build option is enabled, and
    /// nothing otherwise.
    ///
    /// # Safety
    /// See `validate_invariants_unconditional`.
    #[inline]
    pub unsafe fn validate_invariants(&self) {
        if cfg!(scheduler_extra_invariant_validation) {
            // SAFETY: Forwarded from the caller.
            unsafe { self.validate_invariants_unconditional() };
        }
    }

    /// Updates the thread's start/finish times and capacity if the current
    /// activation has expired.
    ///
    /// # Safety
    /// `thread` must be valid, and the caller must hold both the scheduler's
    /// `queue_lock_` and `thread`'s lock exclusively, which together guard the
    /// `SchedulerState` fields read and written here.
    unsafe fn update_activation(&self, thread: *mut Thread, now: SchedTime) {
        // SAFETY: `thread` is valid and both its lock and `queue_lock_` are held
        // exclusively, so no other reference to its `SchedulerState` is live for
        // the duration of this borrow.
        let state = unsafe { &mut *Thread::scheduler_state_raw(thread) };
        debug_assert_eq!(state.state, ThreadState::Ready);
        // SAFETY: `thread` is valid.
        debug_assert!(!unsafe { Thread::is_idle_ptr(thread) });

        let update_trace = local_ktrace_begin_scope!(
            DETAILED,
            "update",
            "remaining timeslice before" => state.remaining_time_slice_ns(),
        );

        let ep = &state.effective_profile;

        let is_fair = ep.is_fair();
        // Determine how much time is left before the finish time. This might be less
        // than the remaining time slice or negative if the thread blocked.
        let time_until_finish_time_ns = state.finish_time - now;

        if time_until_finish_time_ns <= 0 || state.remaining_time_slice_ns() <= 0 {
            // Start a new activation and update the period and capacity with the latest
            // fair or deadline bandwidth parameters. Although the fair capacity is
            // determined dynamically during reschedules by calculate_timeslice, use a
            // non-zero initial value here to ensure that multiple successive calls to
            // update_activation do not incorrectly start new activations with start
            // times further into the future.
            //
            // For example, such a succession can occur when a fair thread wakes after
            // its current activation has expired, is re-activated as it enters the run
            // queue, and is later stolen and potentially re-activated again. Both wake
            // and steal operations can occur after a thread's activation has expired
            // and must start a new activation. Using a non-zero value for the new
            // activation's capacity ensures that the second call to update_activation
            // during stealing does not enter this conditional block unless enough time
            // has passed in the run queue for the finish time to expire.
            let period_ns = if is_fair {
                // SAFETY: `queue_lock_` is held.
                unsafe { self.fair_period() }
            } else {
                ep.deadline().deadline_ns
            };

            let capacity_ns = if is_fair { period_ns } else { ep.deadline().capacity_ns };

            let period_finish_ns = state.start_time + period_ns;

            state.start_time = if now >= period_finish_ns { now } else { period_finish_ns };
            state.finish_time = state.start_time + period_ns;
            state.time_slice_ns = capacity_ns;
            state.time_slice_used_ns = SchedDuration::from_raw(0);
            state.activation_count += 1;
        }

        debug_assert!(state.remaining_time_slice_ns() > 0);

        ktrace::end_scope!(
            update_trace,
            "remaining time slice after" => state.remaining_time_slice_ns(),
            "time until finish time" => time_until_finish_time_ns,
            "start time" => state.start_time,
            "finish time" => state.finish_time,
            "effective period" => state.finish_time - state.start_time,
            "eligible" => state.start_time <= now,
        );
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

    /// # Safety
    /// The caller must ensure that interrupts are disabled, `queue_lock_` is not
    /// already held by the current CPU, and lock ordering invariants are respected.
    unsafe fn lock_queue(&self) {
        // SAFETY: `self` points to a valid `Scheduler` instance, interrupts are
        // disabled, and `queue_lock_` is not already held.
        unsafe { cpp_scheduler_lock_queue(self) }
    }

    /// # Safety
    /// The caller must ensure that `queue_lock_` is currently held by the current CPU.
    unsafe fn unlock_queue(&self) {
        // SAFETY: `self` points to a valid `Scheduler` instance with `queue_lock_` held.
        unsafe { cpp_scheduler_unlock_queue(self) }
    }

    /// Updates a segment of the CPU stats idle or busy timelines.
    ///
    /// # Critical: Maintain Coherency of Idle and Busy States
    ///
    /// Accurate CPU statistics depend on the atomic coherency of the following:
    /// 1. Time Samples: Current time and interval since last update.
    /// 2. Idle State: CPU flags (`set_idle`, `peek_is_idle`, `peek_idle_mask`).
    /// 3. Stats Members: `cpu_stats` (`last_updated_instant`, `idle_time`,
    ///    `normalized_busy_time`).
    /// 4. Rate: The current rate of the CPU (`processing_rate`).
    ///
    /// ATOMICITY REQUIREMENT:
    /// All reads and writes of these variables must occur within a SINGLE
    /// acquisition of the queue lock. This ensures that external queries (e.g.,
    /// `ZX_INFO_CPU_STATS`) do not see inconsistent values or "negative progress"
    /// during projection.
    ///
    /// STATE TRANSITIONS, WORK STEALING, AND PROCESSING RATE:
    /// If the CPU transitions between idle and busy, or changes rate, stats must be
    /// updated carefully:
    /// 1. Initial Update: Always performed under the first lock acquisition to
    ///    account for time elapsed since the last reschedule.
    /// 2. Transition Update: If the CPU's idle state changes, upon re-acquiring the
    ///    lock, stats MUST be updated again using FRESH time samples.
    /// 3. Processing Rate Update: If the CPU's processing rate changes, upon
    ///    re-acquiring the lock, stats MUST be updated again using FRESH time
    ///    samples.
    ///
    /// Failure to re-sample time after re-acquiring the lock will result in
    /// "negative progress," as other CPUs may have already projected these values
    /// forward while the lock was released.
    ///
    /// # Safety
    /// The caller must hold `queue_lock_`, and `this_cpu` must be initialized.
    unsafe fn update_cpu_stats_segment(
        &self,
        now: SchedTime,
        stats_segment_type: CpuStatsSegmentType,
        segment_processing_rate: SchedProcessingRate,
    ) {
        // SAFETY: `this_cpu` is initialized and `queue_lock_` is held, synchronizing
        // writes to `last_updated_instant`, `idle_time`, and `normalized_busy_time`.
        let (last_updated_atomic, idle_time_atomic, busy_time_atomic) = unsafe {
            let stats_ptr = cpu_stats_get(self.this_cpu());
            let last_updated_atomic = &*core::ptr::addr_of!((*stats_ptr).last_updated_instant)
                .cast::<core::sync::atomic::AtomicI64>();
            let idle_time_atomic = &*core::ptr::addr_of!((*stats_ptr).idle_time)
                .cast::<core::sync::atomic::AtomicI64>();
            let busy_time_atomic = &*core::ptr::addr_of!((*stats_ptr).normalized_busy_time)
                .cast::<core::sync::atomic::AtomicI64>();
            (last_updated_atomic, idle_time_atomic, busy_time_atomic)
        };

        let last_updated_raw = last_updated_atomic.load(core::sync::atomic::Ordering::Relaxed);
        let segment_runtime = now - SchedTime::from_raw(last_updated_raw);
        debug_assert!(
            segment_runtime >= SchedDuration::from_raw(0),
            "now={} last_updated_instant={} segment_runtime={}",
            now.raw_value(),
            last_updated_raw,
            segment_runtime.raw_value()
        );

        last_updated_atomic.store(now.raw_value(), core::sync::atomic::Ordering::Relaxed);

        if stats_segment_type == CpuStatsSegmentType::Idle {
            idle_time_atomic
                .fetch_add(segment_runtime.raw_value(), core::sync::atomic::Ordering::Relaxed);
        } else {
            let scaled = SchedDuration::from(segment_runtime * segment_processing_rate);
            busy_time_atomic.fetch_add(scaled.raw_value(), core::sync::atomic::Ordering::Relaxed);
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
    }

    /// Returns the accumulated processor idle time for assertions/diagnostics.
    #[inline]
    pub fn processor_idle_time(&self) -> SchedDuration {
        // `Relaxed` suffices because this diagnostic counter does not order other memory accesses.
        // SAFETY: `self.state` points to the live `RustSchedulerState` owned by this `Scheduler`,
        // and `processor_idle_time_ns` is an atomic field.
        unsafe { SchedDuration::from_raw((*self.state.get()).processor_idle_time_ns.load()) }
    }

    /// Computes the estimated energy consumed since the last reschedule and
    /// updates the current thread and CPU energy accumulators.
    ///
    /// # Safety
    /// `current_thread` must point to a valid `Thread`, and the caller must hold
    /// both `queue_lock_` and `current_thread`'s lock exclusively.
    unsafe fn update_estimated_energy_consumption(
        &self,
        current_thread: *mut Thread,
        _mono_time: SchedTime,
        boot_ticks: zx_types::zx_instant_boot_ticks_t,
        actual_runtime_ns: SchedDuration,
    ) {
        // Time in a low-power idle state should only accrue when running the idle
        // thread. Always consume the processor idle time, even if an energy model is
        // not set, to avoid accumulating excessive idle time and triggering the
        // assert when an energy model is finally set.
        // SAFETY: `self.state` and `this_cpu` are valid and `current_thread` is valid.
        let (idle_processor_time_ns, cpu) = unsafe {
            (
                SchedDuration::from_raw((*self.state.get()).processor_idle_time_ns.swap(0)),
                self.this_cpu(),
            )
        };
        debug_assert!(
            idle_processor_time_ns <= actual_runtime_ns,
            "idle_processor_time_ns={} actual_runtime_ns={} cpu={} current_thread={}",
            idle_processor_time_ns.raw_value(),
            actual_runtime_ns.raw_value(),
            cpu,
            // SAFETY: `current_thread` is a valid pointer per caller contract.
            unsafe { thread_name(current_thread) },
        );

        // SAFETY: `self` is valid and `queue_lock_` is held.
        if unsafe { self.power_level_control_is_enabled() } {
            let trace = local_ktrace_begin_scope!(DETAILED, "update_energy");

            // Subtract any time the processor spent in the low-power idle state from the
            // runtime to ensure that active vs. idle power consumption is attributed
            // correctly. Processors can accumulate both active or idle power consumption,
            // but threads, including the idle power thread, accumulate only active power
            // consumption.
            let active_processor_time_ns = actual_runtime_ns - idle_processor_time_ns;

            // This method can be called from another CPU during PI adjustments. Make sure
            // to update the stats for the CPU the thread is associated with.
            // SAFETY: `cpu` is `self.this_cpu()` (`< PerCpu::processor_count()`).
            let stats_ptr = unsafe { cpu_stats_get(cpu) };

            // Division is performed in the FastFixed domain, which uses 64-bit
            // intermediates: the kernel has no 128-bit division support.
            type FractionalSeconds = FastFixed<u64, 20>;
            type Energy = Fixed<u64, 0>;

            // The energy consumption over the active interval is computed as:
            //
            // E_active = P_active * dt_active
            //
            // P_active is the power coefficient of the current active power level.
            let active_interval_s: FractionalSeconds =
                FastFixed::from(active_processor_time_ns / sched_s(1));
            // SAFETY: `queue_lock_` is held.
            let active_power_nw =
                unsafe { (*self.state.get()).power_level_control.active_power_coefficient_nw };

            let active_energy_consumption_nj: Energy =
                Fixed::<u64, 0>::from_raw(active_power_nw).mul_to(active_interval_s.into_fixed());

            // SAFETY: `queue_lock_` and `current_thread`'s lock are held exclusively,
            // synchronizing updates to `stats_ptr` and `current_thread`'s `SchedulerState`.
            unsafe {
                (*stats_ptr).active_energy_consumption_nj +=
                    active_energy_consumption_nj.raw_value();
                let state = &mut *Thread::scheduler_state_raw(current_thread);
                state.estimated_energy_consumption_nj += active_energy_consumption_nj.raw_value();
                // If the thread is dying, report its active energy consumption after the
                // final update to ensure an accurate estimate based on its full runtime.
                if state.state == ThreadState::Death {
                    ktrace::instant!(
                        "kernel:power",
                        "Thread Energy",
                        "estimated energy consumption (nJ)" =>
                            state.estimated_energy_consumption_nj
                    );
                }
            }

            // Charge steady-state idle power for the CPU's current idle state and active OPP
            // (per-OPP static leakage for clock-gated WFI, or residual power for power-gated
            // idle states).
            if idle_processor_time_ns > SchedDuration::from_raw(0) {
                let idle_interval_s: FractionalSeconds =
                    FastFixed::from(idle_processor_time_ns / sched_s(1));
                // SAFETY: `queue_lock_` is held. Latched alongside `active_power_coefficient_nw`
                // in `update_processing_rate()` so the interval is charged at the OPP it elapsed
                // at.
                let idle_power_nw =
                    unsafe { (*self.state.get()).power_level_control.idle_power_nw };

                let idle_energy_consumption_nj: Energy =
                    Fixed::<u64, 0>::from_raw(idle_power_nw).mul_to(idle_interval_s.into_fixed());
                // SAFETY: `queue_lock_` is held, synchronizing access to `stats_ptr`.
                unsafe {
                    (*stats_ptr).idle_energy_consumption_nj +=
                        idle_energy_consumption_nj.raw_value();
                }
            }

            // SAFETY: `queue_lock_` is held, synchronizing access to `stats_ptr`.
            let total_nj = unsafe {
                (*stats_ptr).active_energy_consumption_nj + (*stats_ptr).idle_energy_consumption_nj
            };
            local_ktrace_counter_timestamp!(
                BANDWIDTH,
                "Energy (nJ)",
                ktrace::InstantBootTicks(boot_ticks),
                cpu as u64,
                "CPU" => total_nj
            );

            ktrace::end_scope!(
                trace,
                "active_processor_time_ns" => active_processor_time_ns.raw_value(),
                "idle_processor_time_ns" => idle_processor_time_ns.raw_value(),
            );
        }
    }
    /// Adjusts the given fair thread's bandwidth and dynamic parameters for
    /// changes in bandwidth demand since it was last scheduled.
    ///
    /// # Safety
    /// `thread` must be valid, and the caller must hold both the scheduler's
    /// `queue_lock_` and `thread`'s lock exclusively, which together guard the
    /// `SchedulerState` fields read and written here.
    unsafe fn adjust_fair_bandwidth(&self, thread: *mut Thread, now: SchedTime) {
        let trace = local_ktrace_begin_scope!(DETAILED, "adjust_bandwidth");

        // Calculate the new time slice before borrowing the thread's state mutably,
        // as `calculate_timeslice` borrows that state itself.
        // SAFETY: Forwarded from the caller.
        let time_slice_ns = unsafe { self.calculate_timeslice(thread) };

        // SAFETY: `thread` is valid and both its lock and `queue_lock_` are held
        // exclusively, so no other reference to its `SchedulerState` is live for
        // the duration of this borrow.
        let state = unsafe { &mut *Thread::scheduler_state_raw(thread) };
        debug_assert!(state.effective_profile.is_fair());
        debug_assert!(state.remaining_time_slice_ns() > 0 && state.finish_time > now);

        // Calculate the new remaining time slice from the current remaining time
        // slice and the changes to period and utilization, such that lag is
        // conserved, keeping the same finish time.
        let time_until_finish_time_ns = state.finish_time - now;

        // SAFETY: `queue_lock_` is held.
        let fair_period = unsafe { self.fair_period() };

        let old_effective_period = state.effective_period();
        if old_effective_period <= SchedDuration::from_raw(0) {
            core::hint::cold_path();
            // The activation window is empty or inverted, which the lag-conserving adjustment
            // below cannot work with (it divides by the period). This should not happen; it has
            // been seen on threads arriving through work stealing
            // (https://fxbug.dev/578020457). Rather than panic, start a fresh activation now
            // with the current fair slice, as `update_activation` does for an expired one, and
            // record the event. The diagnostic is emitted before the debug assertion so that a
            // debug build also logs the state.
            COUNTER_FAIR_INVALID_PERIOD_COUNT.add(1);
            // SAFETY: `this_cpu` is initialized once the scheduler runs threads, and `thread`
            // is valid per this function's contract.
            unsafe {
                let cpu = self.this_cpu();
                warn_fair_invalid_period(thread, state, cpu, now);
            }
            debug_assert!(false, "fair thread with an invalid activation window");
            state.start_time = now;
            state.finish_time = now + fair_period;
            state.time_slice_ns = time_slice_ns;
            state.time_slice_used_ns = SchedDuration::from_raw(0);
            state.activation_count += 1;
            ktrace::end_scope!(trace, "invalid_period" => true);
            return;
        }
        let old_utilization = SchedUtilization::from(state.time_slice_ns / old_effective_period);
        // SAFETY: `queue_lock_` is held.
        let reciprocal_fair_period = unsafe { self.reciprocal_fair_period() };

        let new_utilization = SchedUtilization::from(time_slice_ns * reciprocal_fair_period);
        let utilization_delta = new_utilization - old_utilization;

        let old_remaining_time_slice_ns = state.remaining_time_slice_ns();
        let new_remaining_time_slice =
            old_remaining_time_slice_ns + utilization_delta * time_until_finish_time_ns;

        // Update the dynamic parameters, clamping the remaining time slice to the end
        // of the period.
        state.time_slice_ns = time_slice_ns;
        state.time_slice_used_ns =
            time_slice_ns - core::cmp::min(new_remaining_time_slice, time_until_finish_time_ns);

        let period_delta = fair_period - old_effective_period;
        state.start_time = state.finish_time - fair_period;

        ktrace::end_scope!(
            trace,
            "r_i" => old_remaining_time_slice_ns,
            "r_i'" => new_remaining_time_slice,
            "r_{i,e}" => state.remaining_time_slice_ns(),
            "dU_i" => utilization_delta,
            "dT_i" => period_delta,
            "d_i" => time_until_finish_time_ns,
            "eligible" => state.start_time <= now,
        );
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
    /// Removes the thread from this CPU's scheduler to move it to another CPU
    /// (i.e. stealing or migration). This method does not require the thread to be
    /// locked exclusively, and consequently leaves a stale value for the thread's
    /// current CPU id. The stale value is later corrected when the thread is
    /// locked exclusively and added to the new target CPU by calling `insert`.
    ///
    /// # Safety
    /// `thread` must point to a valid `Thread` associated with this scheduler, and
    /// the caller must hold `queue_lock_`. When `stolen_by` is `INVALID_CPU` (the
    /// thread is blocking, exiting or being migrated by its own CPU rather than
    /// stolen), the caller must also hold `thread`'s lock: only then are the
    /// thread's state and reservation record read and written.
    unsafe fn remove(&self, now: SchedTime, thread: *mut Thread, stolen_by: CpuNum) {
        let _trace = local_ktrace_begin_scope!(DETAILED, "remove");
        // SAFETY: `thread` is associated with this scheduler and `queue_lock_` is held.
        // We project `SchedulerState` and `EffectiveProfile` fields via raw pointers
        // rather than forming `&mut SchedulerState` or `&EffectiveProfile` because
        // `steal_work` calls `remove` under `queue_lock_` alone while another CPU
        // may hold `thread`'s lock.
        unsafe {
            let queue_state = &mut *Thread::scheduler_queue_state_raw(thread);
            let state_ptr = Thread::scheduler_state_raw(thread);
            let ep_ptr = &raw const (*state_ptr).effective_profile;

            debug_assert!(!Thread::is_idle_ptr(thread));
            debug_assert!(!queue_state.in_queue());

            // Ensure that removal happens only once, even if block() is called multiple times.
            if queue_state.on_remove(stolen_by) {
                let expected_runtime_ns = (*state_ptr).expected_runtime_ns;
                let discipline = EffectiveProfile::discipline_raw(ep_ptr);

                // Keep a blocking fair thread's variable demand reserved on this CPU for one
                // fair period so a periodic thread finds the processing rate still provisioned
                // when it wakes. Not when stolen or migrating (the thread is still ready): the
                // demand moves with the thread, and a reservation it may still hold on another
                // CPU stays valid. Reserve before withdrawing the expected runtime so the
                // exported demand never dips. The thread's state and reservation record are
                // only touched when `thread`'s lock is held (`stolen_by == INVALID_CPU`).
                if stolen_by == INVALID_CPU {
                    let thread_state = (*state_ptr).state;
                    if thread_state != ThreadState::Ready {
                        (*state_ptr).variable_reservation_cpu = NO_RESERVATION_CPU;
                        // Likewise for the deadline record: set again below only if a
                        // reservation is added on this block.
                        (*state_ptr).deadline_reservation_cpu = NO_RESERVATION_CPU;
                        if discipline == SchedDiscipline::Fair
                            && thread_state != ThreadState::Death
                            && expected_runtime_ns >= K_MINIMUM_FAIR_CAPACITY
                            && variable_demand_reservation_enabled()
                            && self.power_level_control_is_enabled()
                        {
                            let utilization = core::cmp::min(
                                SchedUtilization::from(
                                    K_RECIPROCAL_DEFAULT_FAIR_PERIOD * expected_runtime_ns,
                                ),
                                K_THREAD_UTILIZATION_MAX,
                            );
                            let until = now + K_DEFAULT_FAIR_PERIOD;
                            if (*self.state.get()).variable_reservation_cache.add_evicting_expired(
                                Thread::tid_ptr(thread),
                                now,
                                until,
                                utilization,
                            ) {
                                (*state_ptr).variable_reservation_cpu = self.this_cpu() as u8;
                                (*state_ptr).variable_reservation_until = until;
                            }
                        }
                    }
                }

                // Only fair threads contribute to the CPU's variable demand; a deadline
                // thread's demand is its declared utilization, accounted for below.
                if discipline == SchedDiscipline::Fair {
                    let delta = SchedDuration::from_raw(-expected_runtime_ns.raw_value());
                    self.update_total_expected_runtime(delta);

                    let mut weight_total = self.weight_total();
                    weight_total -= (*ep_ptr).weight;
                    debug_assert!(weight_total.raw_value() >= 0);
                    self.set_weight_total(weight_total);
                    self.update_fair_bandwidth_period(now);
                } else {
                    // Add the thread to the bandwidth demand cache and adjust the total
                    // demand if there was an eviction of another active entry. If the thread
                    // is being stolen, simply remove its demand from the total demand, since
                    // its influence is migrating to another CPU.
                    let deadline = EffectiveProfile::deadline_raw(ep_ptr);
                    let mut utilization_to_remove = deadline.utilization;
                    if self.power_level_control_is_enabled() && stolen_by == INVALID_CPU {
                        // The thread's lock is held (see `# Safety`): record where the
                        // reservation lives so CPU selection can check it is still present.
                        let (withdraw, slot) = self.bandwidth_reservation_cache_add(
                            Thread::tid_ptr(thread),
                            (*state_ptr).finish_time,
                            utilization_to_remove,
                        );
                        utilization_to_remove = withdraw;
                        if let Some(slot) = slot {
                            (*state_ptr).deadline_reservation_cpu = self.this_cpu() as u8;
                            (*state_ptr).deadline_reservation_slot = slot as u8;
                            (*state_ptr).deadline_reservation_utilization = deadline.utilization;
                        }
                    }

                    if self.is_critical_deadline_thread(thread) {
                        let mut critical_deadline_utilization =
                            self.critical_deadline_utilization();
                        critical_deadline_utilization -= deadline.utilization;
                        debug_assert!(critical_deadline_utilization.raw_value() >= 0);
                        self.set_critical_deadline_utilization(critical_deadline_utilization);
                    }

                    let delta_util = SchedUtilization::from_raw(-utilization_to_remove.raw_value());
                    self.update_total_deadline_utilization(delta_util);
                }

                let runnable_task_count = self.runnable_task_count();
                debug_assert!(runnable_task_count > 0);
                self.set_runnable_task_count(runnable_task_count - 1);
                self.trace_total_runnable_threads();
            }
        }
    }
    fn arch_yield() {
        libarch::r#yield()
    }
    /// Makes a thread active on this CPU's scheduler and inserts it into the
    /// run queue tree.
    ///
    /// # Safety
    /// `thread` must point to a valid `Thread`, and the caller must hold both
    /// `queue_lock_` and `thread`'s lock exclusively.
    unsafe fn insert(&self, now: SchedTime, thread: *mut Thread, placement: Placement) {
        // SAFETY: `thread` is valid and both `queue_lock_` and `thread`'s lock are held
        // exclusively. We use `state_ptr` rather than holding a long-lived `&mut SchedulerState`
        // across `adjust_fair_bandwidth`, `update_activation`, and `queue_thread`, which
        // themselves borrow `thread`'s `SchedulerState`.
        unsafe {
            let queue_state = &mut *Thread::scheduler_queue_state_raw(thread);
            let state_ptr = Thread::scheduler_state_raw(thread);
            let start_time = (*state_ptr).start_time;
            let finish_time = (*state_ptr).finish_time;

            let _trace = local_ktrace_begin_scope!(
                DETAILED,
                "insert",
                "start time" => start_time,
                "finish time" => finish_time,
                "expired finish time" => now >= finish_time,
            );

            debug_assert_eq!((*state_ptr).state, ThreadState::Ready);
            debug_assert!(!Thread::is_idle_ptr(thread));
            debug_assert!(
                self.is_scheduler_active_locked()
                    || (*state_ptr).hard_affinity == cpu_num_to_mask(self.this_cpu())
            );

            // Ensure insertion happens only once, even if unblock is called multiple times.
            if queue_state.on_insert() {
                // Insertion can happen from a different CPU. Set the thread's current
                // CPU to the one this scheduler instance services.
                (*state_ptr).curr_cpu = self.this_cpu();
                // Any demand still reserved for this thread on this CPU is superseded by its
                // expected runtime being counted again below; drop it so it is not counted twice.
                // A reservation left on a different CPU expires on its own.
                let dropped_variable_reservation = if variable_demand_reservation_enabled()
                    && self.power_level_control_is_enabled()
                {
                    (*self.state.get()).variable_reservation_cache.remove(Thread::tid_ptr(thread))
                } else {
                    SchedUtilization::from_raw(0)
                };
                if (*state_ptr).variable_reservation_cpu == self.this_cpu() as u8 {
                    (*state_ptr).variable_reservation_cpu = NO_RESERVATION_CPU;
                }
                // Placement is done: drop the record of any deadline reservation, whatever the
                // thread's discipline is now (it may have changed while blocked). One left on
                // another CPU expires or is cleared there on its own.
                (*state_ptr).deadline_reservation_cpu = NO_RESERVATION_CPU;
                // Any pending demand-driven migration is resolved by this placement. The thread
                // saturated its previous CPU, so its demand is known to be at least that CPU's
                // maximum rate even though its estimate (bounded by what that CPU supplied)
                // reads lower. Raise the estimate to that bound so the thread is not immediately
                // stolen back by an idle CPU of the class it just left (see `steal_work`), and so
                // the new CPU's demand reflects it until the next sample.
                if (*state_ptr).demand_migration_pending {
                    (*state_ptr).demand_migration_pending = false;
                    if (*state_ptr).effective_profile.is_fair()
                        && (*state_ptr).last_cpu != INVALID_CPU
                    {
                        let last_cpu_max_rate = SchedProcessingRate::from_raw(
                            (*(*scheduler_get((*state_ptr).last_cpu)).state.get())
                                .exported_max_processing_rate
                                .load(),
                        );
                        let this_cpu_max_rate = SchedProcessingRate::from_raw(
                            (*self.state.get()).exported_max_processing_rate.load(),
                        );
                        // Only when the thread did move to a larger CPU: if placement fell
                        // back to its last CPU or to a sibling of the same class (the target
                        // filled up after the queue lock dropped), an inflated estimate would
                        // only stop idle siblings from stealing it later.
                        if this_cpu_max_rate > last_cpu_max_rate {
                            let floor_runtime_ns = SchedDuration::from(
                                ThreadDemand::migration_placement_utilization(
                                    SchedUtilization::from_raw(0),
                                    last_cpu_max_rate,
                                ) * K_DEFAULT_FAIR_PERIOD,
                            );
                            if (*state_ptr).expected_runtime_ns < floor_runtime_ns {
                                (*state_ptr).expected_runtime_ns = floor_runtime_ns;
                            }
                        }
                    }
                }
                if (*state_ptr).effective_profile.is_fair() {
                    // Only fair threads contribute to the CPU's variable demand; a deadline
                    // thread's demand is its declared utilization, accounted for below.
                    self.update_total_expected_runtime((*state_ptr).expected_runtime_ns);

                    let mut weight_total = self.weight_total();
                    weight_total += (*state_ptr).effective_profile.weight;
                    debug_assert!(weight_total.raw_value() > 0);
                    self.set_weight_total(weight_total);

                    self.update_fair_bandwidth_period(now);

                    // If the thread is unblocking, set the start and finish time using the new
                    // period.
                    // TODO(https://fxbug.dev/322207536): Stop resetting start and finish times
                    // when unblocking once we solve races higher in the stack.
                    let enable_new_wakeup = enable_new_wakeup_accounting();
                    if !enable_new_wakeup && placement == Placement::Insertion {
                        let period = (*state_ptr).effective_period();
                        (*state_ptr).start_time = now;
                        (*state_ptr).finish_time = now + period;
                    }
                    let remaining_ns = (*state_ptr).remaining_time_slice_ns();
                    if remaining_ns.raw_value() > 0 && (*state_ptr).finish_time > now {
                        self.adjust_fair_bandwidth(thread, now);
                        // If we're unblocking, update the start and finish time again now that
                        // we've adjusted the fair bandwidth.
                        // TODO(https://fxbug.dev/322207536): Stop resetting start and finish
                        // times when unblocking once we solve races higher in the stack.
                        if !enable_new_wakeup && placement == Placement::Insertion {
                            let period = (*state_ptr).effective_period();
                            (*state_ptr).start_time = now;
                            (*state_ptr).finish_time = now + period;
                        }
                    }
                } else {
                    // The thread blocked as a fair thread and wakes as a deadline thread (via
                    // inheritance or a profile change). The fair branch above refreshes the
                    // exported fair demand through `update_total_expected_runtime`; this branch
                    // does not, so refresh it here if dropping the reservation changed it.
                    // Otherwise cross-CPU readers would count both the cancelled fair
                    // reservation and the new deadline load until the next fair event here.
                    if dropped_variable_reservation.raw_value() > 0 {
                        self.trace_fair_demand();
                    }

                    // Remove the thread from the bandwidth demand cache, if present, and
                    // subtract any cached utilization that is still reflected in the
                    // total demand. This value may be different than the thread's current
                    // bandwidth demand due to bandwidth inheritance or a profile change since
                    // last blocking.
                    // TODO(eieio): Optimize based on placement type?
                    let utilization_to_remove = if self.power_level_control_is_enabled() {
                        self.bandwidth_reservation_cache_remove(Thread::tid_ptr(thread))
                    } else {
                        SchedUtilization::from_raw(0)
                    };

                    let deadline_util = (*state_ptr).effective_profile.deadline().utilization;
                    if (*state_ptr).effective_profile.is_deadline()
                        && (*state_ptr).effective_profile.critical
                    {
                        let mut critical_deadline_utilization =
                            self.critical_deadline_utilization();
                        critical_deadline_utilization += deadline_util;
                        self.set_critical_deadline_utilization(critical_deadline_utilization);
                        if critical_deadline_utilization > K_CPU_UTILIZATION_LIMIT {
                            static LAST_LOG_TIME_NS: core::sync::atomic::AtomicI64 =
                                core::sync::atomic::AtomicI64::new(0);
                            let last_ns =
                                LAST_LOG_TIME_NS.load(core::sync::atomic::Ordering::Relaxed);
                            if now.raw_value() - last_ns >= sched_s(1).raw_value()
                                && LAST_LOG_TIME_NS
                                    .compare_exchange(
                                        last_ns,
                                        now.raw_value(),
                                        core::sync::atomic::Ordering::Relaxed,
                                        core::sync::atomic::Ordering::Relaxed,
                                    )
                                    .is_ok()
                            {
                                warn_critical_deadline_utilization_exceeded(
                                    critical_deadline_utilization,
                                    self.this_cpu(),
                                );
                            }
                        }
                    }

                    self.update_total_deadline_utilization(deadline_util - utilization_to_remove);
                }

                // Increase the processing rate when the required utilization increases
                // beyond the current rate, accounting for current limits, provided this
                // scheduler is currently active.
                if self.is_scheduler_active_locked() {
                    self.power_level_control_update_rate();
                }

                let runnable_task_count = self.runnable_task_count() + 1;
                debug_assert!(runnable_task_count > 0);
                self.set_runnable_task_count(runnable_task_count);
                self.trace_total_runnable_threads();

                // Start a new activation, if necessary.
                self.update_activation(thread, now);

                if placement != Placement::Association {
                    self.queue_thread(thread, placement, now);
                } else {
                    // Connect the flow into the previous queue to the new queue.
                    local_ktrace_flow_step!(FLOW, "sched_latency", (*state_ptr).flow_id);
                }
            }
        }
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
        ktrace::cpu_counter_timestamp!(
            "kernel:sched-demand",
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

    fn trace_processing_rate(
        &self,
        rate: SchedProcessingRate,
        boot_ticks: zx_types::zx_instant_boot_ticks_t,
    ) {
        let cpu = self.this_cpu();
        ktrace::cpu_counter_timestamp!(
            "kernel:power",
            "Rate",
            ktrace::InstantBootTicks(boot_ticks),
            cpu as u64,
            "CPU" => Self::round_1000(rate)
        );
    }
    /// Removes the given `tid` from this scheduler's bandwidth reservation cache.
    ///
    /// # Safety
    ///
    /// The caller must hold this scheduler's `queue_lock_`.
    unsafe fn bandwidth_reservation_cache_remove(&self, tid: u64) -> SchedUtilization {
        // SAFETY: `queue_lock_` is held by the caller, serializing mutable access
        // to `bandwidth_reservation_cache`.
        let removed = unsafe { (*self.state.get()).bandwidth_reservation_cache.remove(tid) };
        if removed > SchedUtilization::from_raw(0) {
            // SAFETY: As above.
            unsafe { self.export_reservation_tids() };
        }
        removed
    }

    /// Adds or updates `tid` in this scheduler's bandwidth reservation cache. Returns the
    /// utilization to withdraw from the total and the slot the reservation occupies, or
    /// `None` if it was not added.
    ///
    /// # Safety
    ///
    /// The caller must hold this scheduler's `queue_lock_`.
    unsafe fn bandwidth_reservation_cache_add(
        &self,
        tid: u64,
        finish_time: SchedTime,
        utilization: SchedUtilization,
    ) -> (SchedUtilization, Option<usize>) {
        // SAFETY: `queue_lock_` is held by the caller, serializing mutable access
        // to `bandwidth_reservation_cache`.
        let result = unsafe {
            (*self.state.get()).bandwidth_reservation_cache.add_with_slot(
                tid,
                finish_time,
                utilization,
            )
        };
        // SAFETY: As above.
        unsafe { self.export_reservation_tids() };
        result
    }

    /// Publishes the tid held by each slot of `bandwidth_reservation_cache` for cross-CPU
    /// readers (see `RustSchedulerState::exported_reservation_tids`).
    ///
    /// # Safety
    ///
    /// The caller must hold this scheduler's `queue_lock_`.
    unsafe fn export_reservation_tids(&self) {
        // SAFETY: `queue_lock_` is held by the caller; the exported slots are relaxed atomics.
        unsafe {
            let state = self.state.get();
            for (slot, entry) in (*state).bandwidth_reservation_cache.entries.iter().enumerate() {
                (*state).exported_reservation_tids[slot].store(entry.tid);
            }
        }
    }

    /// Returns true if `tid` currently holds `slot` of this scheduler's bandwidth reservation
    /// cache, as published by `export_reservation_tids`. May be called from any CPU without
    /// `queue_lock_`; the answer may be stale by one update, in which case the caller counts
    /// the reservation's demand twice, which is the conservative direction.
    fn reservation_slot_holds(&self, slot: u8, tid: u64) -> bool {
        // SAFETY: `exported_reservation_tids` are relaxed atomics readable without the lock.
        let tids = unsafe { &(*self.state.get()).exported_reservation_tids };
        tid != zx_types::ZX_KOID_INVALID
            && (slot as usize) < tids.len()
            && tids[slot as usize].load() == tid
    }

    /// Returns true if power control is enabled.
    ///
    /// # Safety
    ///
    /// The caller must hold this scheduler's `queue_lock_` (or call during
    /// single-threaded early boot before the scheduler is active).
    #[inline]
    unsafe fn power_level_control_is_enabled(&self) -> bool {
        // SAFETY: `self` is a valid `Scheduler` and `queue_lock_` is held by the caller.
        unsafe { (*self.tail_ptr()).power_state.is_enabled() }
    }

    /// Returns the CPUs in this processor's power domain, or an empty mask if it has none.
    ///
    /// # Safety
    ///
    /// The caller must hold this scheduler's `queue_lock_`.
    #[inline]
    unsafe fn power_domain_cpus(&self) -> CpuMask {
        // SAFETY: `self` is a valid `Scheduler` and `queue_lock_` is held by the caller.
        unsafe { (*self.tail_ptr()).power_state.domain() }
            .as_ref()
            .map_or(0, |domain| domain.cpus() as CpuMask)
    }

    /// Returns the target processing rate of this processor (the in-flight
    /// desired rate if a transition is pending, or the current processing rate).
    ///
    /// # Safety
    ///
    /// The caller must hold this scheduler's `queue_lock_`.
    #[inline]
    unsafe fn target_processing_rate(&self) -> SchedProcessingRate {
        // SAFETY: `queue_lock_` is held by the caller.
        if unsafe { self.power_level_control_is_enabled() } {
            // SAFETY: `self` is valid and `queue_lock_` is held by the caller.
            unsafe { (*self.tail_ptr()).power_state.target_processing_rate() }
        } else {
            // SAFETY: `queue_lock_` is held by the caller.
            unsafe { (*self.state.get()).power_level_control.processing_rate }
        }
    }

    /// Returns the processing rate of the active power level immediately
    /// preceding the target power level (the lower bound of the target power level).
    ///
    /// # Safety
    ///
    /// The caller must hold this scheduler's `queue_lock_`.
    #[inline(never)]
    unsafe fn preceding_target_processing_rate(&self) -> SchedProcessingRate {
        // Out of line: inlining this into `Scheduler::reschedule_common` grows it (x64).
        // SAFETY: `queue_lock_` is held by the caller.
        if unsafe { self.power_level_control_is_enabled() } {
            // SAFETY: `self` is valid and `queue_lock_` is held by the caller.
            unsafe { (*self.tail_ptr()).power_state.preceding_target_processing_rate() }
        } else {
            SchedProcessingRate::from_raw(0)
        }
    }

    /// Returns true if the targeted active power level has an active power level
    /// preceding it (i.e. is not the lowest active power level).
    ///
    /// # Safety
    ///
    /// The caller must hold this scheduler's `queue_lock_`.
    #[inline]
    unsafe fn has_preceding_target_power_level(&self) -> bool {
        // SAFETY: `queue_lock_` is held by the caller.
        if unsafe { self.power_level_control_is_enabled() } {
            // SAFETY: `self` is valid and `queue_lock_` is held by the caller.
            unsafe { (*self.tail_ptr()).power_state.has_preceding_target_power_level() }
        } else {
            false
        }
    }

    /// Returns the total normalized utilization demand (deadline + fair) of this
    /// processor, clamped to the current performance limits.
    ///
    /// # Safety
    ///
    /// The caller must hold this scheduler's `queue_lock_`.
    #[inline]
    unsafe fn clamped_total_demand(&self) -> SchedUtilization {
        // SAFETY: `self` is valid and `queue_lock_` is held by the caller.
        let norm_deadline = unsafe { self.normalized_utilization() };
        // SAFETY: `queue_lock_` is held by the caller, guarding `total_expected_runtime_ns`
        // and `power_level_control`.
        unsafe {
            let state = self.state.get();
            let fair_demand = self.fair_demand();
            (*state).power_level_control.clamp_demand(norm_deadline + fair_demand)
        }
    }

    /// Returns true if the clamped demand is above the processing rate of the
    /// target active power level.
    ///
    /// # Safety
    ///
    /// The caller must hold this scheduler's `queue_lock_`.
    #[inline]
    unsafe fn processing_rate_should_increase(&self) -> bool {
        // SAFETY: `queue_lock_` is held by the caller.
        unsafe { self.clamped_total_demand() > self.target_processing_rate() }
    }

    /// Returns true if the clamped demand is at or below the processing rate of
    /// the preceding target active power level.
    ///
    /// # Safety
    ///
    /// The caller must hold this scheduler's `queue_lock_`.
    #[inline]
    unsafe fn processing_rate_should_decrease(&self) -> bool {
        // SAFETY: `queue_lock_` is held by the caller.
        let clamped_demand = unsafe { self.clamped_total_demand() };
        // SAFETY: `queue_lock_` is held by the caller.
        unsafe {
            self.has_preceding_target_power_level()
                && clamped_demand <= self.preceding_target_processing_rate()
        }
    }

    /// Returns true if the clamped demand is outside the processing rate range
    /// of the target active power level.
    ///
    /// # Safety
    ///
    /// The caller must hold this scheduler's `queue_lock_`.
    #[inline]
    unsafe fn processing_rate_should_change(&self) -> bool {
        // SAFETY: `queue_lock_` is held by the caller.
        unsafe { self.processing_rate_should_decrease() || self.processing_rate_should_increase() }
    }

    /// Pends a power level request that will later be flushed by
    /// `send_pending_power_level_request`.
    ///
    /// # Safety
    ///
    /// The caller must hold this scheduler's `queue_lock_`.
    unsafe fn pend_power_level_request(&self, power_level: u8) -> bool {
        let cpu = self.this_cpu();
        let _trace = local_ktrace_begin_scope!(
            QUEUE,
            "sched_req_power_level",
            "cpu" => cpu,
            "power_level" => power_level as u32,
        );

        // If there is already a pending request, it can be updated without issuing a reschedule,
        // since this update raced with dispatch of the previous request and won.
        let state = self.state.get();
        let tail = self.tail_ptr();
        // SAFETY: `queue_lock_` is held by the caller, guarding `power_level_control`
        // and `power_state`.
        unsafe {
            let had_pending_request = (*state).power_level_control.has_pending_update_request;
            if let Some(request) = (*tail).power_state.request_transition(cpu, power_level) {
                (*state).power_level_control.pending_update_request = request;
                (*state).power_level_control.has_pending_update_request = true;
            }
            !had_pending_request && (*state).power_level_control.has_pending_update_request
        }
    }

    /// Pends a power level request compatible with the given rate that will
    /// later be flushed by `send_pending_power_level_request`.
    ///
    /// # Safety
    ///
    /// The caller must hold this scheduler's `queue_lock_`.
    unsafe fn pend_power_level_request_for_rate(
        &self,
        processing_rate: SchedProcessingRate,
    ) -> bool {
        // SAFETY: `queue_lock_` is held by the caller.
        if unsafe { self.power_level_control_is_enabled() } {
            // SAFETY: `self` is valid and `queue_lock_` is held by the caller.
            let level =
                unsafe { (*self.tail_ptr()).power_state.domain() }.as_ref().and_then(|domain| {
                    domain
                        .model()
                        .find_active_power_level_for_rate(processing_rate)
                        .map(|l| l.level())
                });
            if let Some(level) = level {
                // SAFETY: `queue_lock_` is held by the caller.
                return unsafe { self.pend_power_level_request(level) };
            }
        }
        false
    }

    /// Returns the lock-free value of the total estimated utilization (deadline + fair),
    /// clamped to the current rate limits, for the given `cpu`.
    ///
    /// # Safety
    ///
    /// `cpu` must be a valid CPU number (`cpu < PerCpu::processor_count()`) with an
    /// initialized `Scheduler`.
    #[inline]
    pub unsafe fn get_cpu_clamped_total_utilization(cpu: CpuNum) -> SchedUtilization {
        // SAFETY: `cpu` is a valid CPU number with an initialized `Scheduler`.
        let sched = unsafe { &*scheduler_get(cpu) };
        // SAFETY: `exported_clamped_total_utilization` is an atomic shadow variable
        // safe for lock-free concurrent reads across CPUs.
        SchedUtilization::from_raw(unsafe {
            (*sched.state.get()).exported_clamped_total_utilization.load()
        })
    }

    /// Re-evaluates the power level requirements for processors in the same
    /// domain and pends a power level request if the processing rate should be
    /// adjusted.
    ///
    /// # Safety
    ///
    /// The caller must hold this scheduler's `queue_lock_`.
    unsafe fn reevaluate_current_power_level(&self) {
        let mut max_clamped_demand = SchedUtilization::from_raw(0);
        // SAFETY: `self` is valid and `queue_lock_` is held by the caller.
        let mut domain_cpus = if unsafe { self.power_level_control_is_enabled() } {
            // SAFETY: `queue_lock_` is held by the caller.
            unsafe { self.power_domain_cpus() }
        } else {
            0
        };
        while domain_cpus != 0 {
            let cpu_num = remove_cpu_from_mask(&mut domain_cpus);
            // SAFETY: `cpu_num` comes from `domain_cpus`, so it is a valid CPU number.
            max_clamped_demand = core::cmp::max(max_clamped_demand, unsafe {
                Self::get_cpu_clamped_total_utilization(cpu_num)
            });
        }

        // SAFETY: `queue_lock_` is held by the caller.
        let preceding_rate = unsafe { self.preceding_target_processing_rate() };
        // SAFETY: `queue_lock_` is held by the caller.
        let target_rate = unsafe { self.target_processing_rate() };

        local_ktrace_instant!(
            QUEUE,
            "ReevaluateCurrentPowerLevel",
            "max_clamped_utilization" => max_clamped_demand,
            "preceding_processing_rate" => preceding_rate,
            "processing_rate" => target_rate,
        );

        // SAFETY: `queue_lock_` is held by the caller.
        if (unsafe { self.has_preceding_target_power_level() }
            && max_clamped_demand <= preceding_rate)
            || max_clamped_demand > target_rate
        {
            // SAFETY: `queue_lock_` is held by the caller.
            unsafe {
                self.pend_power_level_request_for_rate(max_clamped_demand);
            }
        }
    }

    /// Sends a pending power level request immediately using the registered
    /// power level controller.
    ///
    /// Because this operation needs to update bookkeeping on other CPUs that are
    /// currently protected by their respective queue locks, the local CPU's
    /// queue lock must be temporarily released, which could result in an
    /// incomplete critical section if local invariants are changed by a remote
    /// processor. Care must be taken to ensure the caller's invariants are
    /// either maintained or re-validated across this operation.
    ///
    /// Returns the mask of CPUs that should be rescheduled immediately.
    ///
    /// # Safety
    ///
    /// - The caller must hold this scheduler's `queue_lock_` **untracked** (via `lock_queue` /
    ///   `QueueLockGuard`, not via lockdep-tracked `ksync::lock!`) with interrupts disabled.
    /// - No other scheduler `queue_lock_` or power-controller lock may be held on the current CPU.
    /// - Any caller invariants must tolerate `queue_lock_` being temporarily released and
    ///   re-acquired.
    #[inline]
    unsafe fn send_pending_power_level_request(&self) -> CpuMask {
        // Fast path kept inline in hot callers (`reschedule_common`, `unblock_common`) so the
        // common no-pending-request case executes a single flag load without an out-of-line call
        // or SafeStack/ShadowCallStack frame setup.
        // SAFETY: `queue_lock_` is held by the caller.
        if !unsafe { (*self.state.get()).power_level_control.has_pending_update_request } {
            return 0;
        }
        core::hint::cold_path();
        // SAFETY: Preconditions are forwarded from the caller.
        unsafe { self.send_pending_power_level_request_slow() }
    }

    /// Slow path of [`Self::send_pending_power_level_request`], outlined so the 32-byte
    /// `PowerLevelUpdateRequest` copy, controller `post`, and `kernel_oops!` stay off hot
    /// reschedule and wakeup paths.
    ///
    /// # Safety
    ///
    /// Same preconditions as [`Self::send_pending_power_level_request`].
    #[cold]
    #[inline(never)]
    unsafe fn send_pending_power_level_request_slow(&self) -> CpuMask {
        // Latch a reference to the domain's controller while `queue_lock_` is still held.
        // `power_state` is guarded by `queue_lock_`, and a concurrent
        // `Scheduler::exchange_power_domain_set` on another CPU could otherwise replace or clear
        // the domain while the lock is dropped below. Only the controller is needed to post the
        // request.
        // SAFETY: `self.tail_ptr()` points to `self`'s initialized `RustSchedulerTail`,
        // `queue_lock_` is held exclusively preventing mutable aliases, and the temporary
        // `&PowerState` borrow ends before `self.unlock_queue()` below.
        let Some(controller) = (unsafe {
            (*self.tail_ptr())
                .power_state
                .domain()
                .as_ref()
                .filter(|domain| domain.controller().is_serving())
                .map(|domain| domain.controller().clone())
        }) else {
            return 0;
        };

        // Move the pending request into a local copy, leaving the pending request member cleared
        // before releasing the queue lock.
        // SAFETY: `queue_lock_` is held by the caller.
        let request = unsafe {
            let state = self.state.get();
            (*state).power_level_control.has_pending_update_request = false;
            (*state).power_level_control.pending_update_request
        };

        let trace = local_ktrace_begin_scope!(
            QUEUE,
            "sched_opp_request_fast",
            "domain_id" => request.domain_id,
            "control_argument" => request.control_argument,
        );

        // SAFETY: `queue_lock_` is held untracked by the caller with interrupts disabled.
        // Temporarily release `queue_lock_` around `controller.post` (which may acquire other
        // CPUs' `queue_lock_`s) and re-acquire it below before returning.
        unsafe {
            self.unlock_queue();
        }

        let cpus_to_reschedule_mask = match controller.post(&request) {
            Ok(mask) => mask,
            Err(status) => {
                core::hint::cold_path();
                debug::kernel_oops!(
                    "Failed to set OPP: domain_id={} control_argument={}: {}\n",
                    request.domain_id,
                    request.control_argument,
                    status.into_raw(),
                );
                0
            }
        };

        // Drop the reference before re-acquiring `queue_lock_` to keep the atomic refcount
        // decrement out of the critical section. Because interrupts are still disabled and a
        // `ChainLockTransaction` is active, this drop must never release the final reference (which
        // would acquire `TheHeapLock`); callers removing or replacing domains enforce this by
        // synchronizing via `mp::sync_exec(MpIpiTarget::All, ...)` before dropping their own
        // references.
        drop(controller);

        // SAFETY: `queue_lock_` was released above with interrupts disabled; re-acquire it
        // untracked to restore the caller's lock invariant before returning.
        unsafe {
            self.lock_queue();
        }

        ktrace::end_scope!(
            trace,
            "cpus_to_reschedule_mask" => cpus_to_reschedule_mask,
        );

        cpus_to_reschedule_mask
    }

    /// Increases the processing rate when the required utilization increases
    /// beyond the current rate, accounting for current limits.
    ///
    /// # Safety
    ///
    /// The caller must hold this scheduler's `queue_lock_`.
    unsafe fn power_level_control_update_rate(&self) {
        // SAFETY: `queue_lock_` is held by the caller.
        if unsafe {
            self.power_level_control_is_enabled()
                && (*self.tail_ptr()).power_state.scheduler_control_enabled()
                && self.processing_rate_should_increase()
        } {
            // SAFETY: `queue_lock_` is held by the caller.
            unsafe {
                let demand = self.clamped_total_demand();
                self.pend_power_level_request_for_rate(demand);
            }
        }
    }

    /// Evaluates changing the processing rate when the required utilization
    /// moves outside the bounds of the current power level. All of the
    /// processors in the same domain must be re-evaluated to determine whether
    /// an actual rate change should occur.
    ///
    /// # Safety
    ///
    /// The caller must hold this scheduler's `queue_lock_`.
    unsafe fn power_level_control_reevaluate_if_needed(&self) {
        // SAFETY: `queue_lock_` is held by the caller.
        if unsafe {
            (*self.tail_ptr()).power_state.scheduler_control_enabled()
                && !(*self.state.get()).power_level_control.has_pending_update_request
                && self.processing_rate_should_change()
        } {
            // SAFETY: `queue_lock_` is held by the caller.
            unsafe {
                self.reevaluate_current_power_level();
            }
        }
    }

    /// Updates the scheduler's power level control state after the power domain set
    /// associated with this scheduler has been updated.
    ///
    /// # Safety
    ///
    /// The caller must hold this scheduler's `queue_lock_`.
    unsafe fn on_power_domain_set_updated(&self, power_state: &PowerState) {
        let active_power_coefficient_nw = power_state.active_power_coefficient_nw();
        let idle_power_nw = power_state.idle_power_nw();
        let active_rate = power_state.active_processing_rate();
        let domain_max_rate = power_state.max_processing_rate();
        let has_domain = power_state.is_enabled();
        // SAFETY: `queue_lock_` is held by the caller, serializing mutable access
        // to `power_level_control` and `exported_max_processing_rate`.
        unsafe {
            let state = self.state.get();
            let plc = &mut (*state).power_level_control;
            // Set the active and idle power coefficients from the power state config.
            plc.active_power_coefficient_nw = active_power_coefficient_nw;
            plc.idle_power_nw = idle_power_nw;
            // Clear the request to ensure that a DPC racing with a domain change cannot latch a
            // pending request intended for the previous domain and the new domain ref pointer
            // together.
            plc.pending_update_request = PowerLevelUpdateRequest::default();
            plc.has_pending_update_request = false;
            plc.has_pending_power_coefficient_update = false;
            // Reset the processing rate using either the current rate for the domain or the
            // default.
            if active_rate > SchedProcessingRate::from_raw(0) {
                plc.updated_processing_rate = active_rate;
            } else {
                plc.updated_processing_rate = plc.default_processing_rate;
            }
            // Set the max processing rate for admission control comparisons.
            plc.max_processing_rate =
                if has_domain { domain_max_rate } else { plc.default_processing_rate };
            // Update the cross-processor shadow value of the max processing rate to match the
            // current power domain value.
            (*state)
                .exported_max_processing_rate
                .store(plc.clamped_max_processing_rate().raw_value());
        }
    }

    /// Called by the power level controller server (e.g. the userspace component servicing the
    /// kernel power level control interface) for the domain associated with this scheduler to
    /// acknowledge that a power level request has been completed.
    pub fn update_active_power_level(&self, power_level: u8) -> Result<(), Status> {
        ksync::lock!(let _guard = self.queue_lock().lock_with(ksync::source_tag!()));

        let trace = local_ktrace_begin_scope!(
            COMMON,
            "UpdateActivePowerLevel",
            "cpu" => self.this_cpu(),
            "power_level" => power_level as u32,
        );

        // SAFETY: `_guard` holds `self.queue_lock_` with interrupts disabled, serializing access
        // to the initialized `tail_ptr()` (`power_state`) and `state` (`power_level_control`).
        // The temporary `&mut PowerState` borrow ends before `&PowerState` is formed for
        // `active_processing_rate()`, and no `&mut RustSchedulerState` is formed.
        let result = unsafe {
            let tail = self.tail_ptr();
            match (*tail).power_state.update_active_power_level(power_level) {
                Ok(()) => {
                    let state = self.state.get();
                    (*state).power_level_control.updated_processing_rate =
                        (*tail).power_state.active_processing_rate();
                    (*state).power_level_control.has_pending_power_coefficient_update = true;
                    Ok(())
                }
                Err(status) => Err(status),
            }
        };
        // SAFETY: `_guard` still holds `self.queue_lock_`, serializing access to the initialized
        // `power_level_control` field with no active mutable aliases.
        let power_level_control = unsafe { &(*self.state.get()).power_level_control };
        ktrace::end_scope!(
            trace,
            "processing_rate" => Self::round_1000(power_level_control.processing_rate) as u32,
            "updated_processing_rate" =>
                Self::round_1000(power_level_control.updated_processing_rate) as u32,
        );

        result
    }

    /// Sets the processing rate on systems that don't provide an energy model and manage OPPs
    /// exclusively from userspace. User requests are ignored if an energy model is set.
    ///
    /// # Safety
    ///
    /// The caller must hold this scheduler's `queue_lock_`.
    pub unsafe fn user_set_processing_rate(&self, processing_rate: SchedProcessingRate) {
        debug_assert!(processing_rate > SchedProcessingRate::from_raw(0));
        // SAFETY: `queue_lock_` is held by the caller.
        if !unsafe { self.power_level_control_is_enabled() } {
            // SAFETY: `queue_lock_` is held by the caller.
            unsafe {
                (*self.state.get()).power_level_control.updated_processing_rate = processing_rate;
            }
        }
    }

    /// Sets the processing rate limits for the processor. Returns true if the
    /// current active power level needs to be updated in response to the new
    /// limits.
    ///
    /// The specified `min` is allowed to be greater than `max` for future
    /// latency vs. power tradeoff management, which will be documented when
    /// implemented. Until that time, `max` takes precedence in the case where
    /// `min > max`.
    ///
    /// # Safety
    ///
    /// The caller must hold this scheduler's `queue_lock_`.
    pub unsafe fn user_set_processing_rate_limits(
        &self,
        min: SchedProcessingRate,
        max: SchedProcessingRate,
    ) -> bool {
        let zero = SchedProcessingRate::from_raw(0);
        let one = SchedProcessingRate::from_raw(1 << 31);
        let state = self.state.get();
        // SAFETY: `queue_lock_` is held by the caller, serializing access to
        // `power_level_control` and `exported_max_processing_rate`.
        unsafe {
            (*state).power_level_control.processing_rate_limit_min = min.clamp(zero, one);
            (*state).power_level_control.processing_rate_limit_max = max.clamp(zero, one);

            let clamped_max = (*state).power_level_control.clamped_max_processing_rate();
            (*state).exported_max_processing_rate.store(clamped_max.raw_value());
        }

        // SAFETY: `self` is valid and `queue_lock_` is held by the caller.
        let norm_deadline = unsafe { self.normalized_utilization() };
        // SAFETY: `queue_lock_` is held by the caller.
        unsafe {
            let fair_demand = self.fair_demand();
            let total_demand = norm_deadline + fair_demand;

            let clamped_deadline = (*state).power_level_control.clamp_demand(norm_deadline);
            let clamped_fair = (*state).power_level_control.clamp_demand(fair_demand);
            let clamped_total = (*state).power_level_control.clamp_demand(total_demand);

            (*state).exported_clamped_deadline_utilization.store(clamped_deadline.raw_value());
            (*state).exported_clamped_fair_utilization.store(clamped_fair.raw_value());
            (*state).exported_clamped_total_utilization.store(clamped_total.raw_value());

            self.processing_rate_should_change()
        }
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
        // - `cpp_scheduler_init` initializes the C++-managed fields (`rust_state_`, `queue_lock_`,
        //   and `rust_tail_.save_state_list`) in `slot`. `bandwidth_reservation_cache`,
        //   `variable_reservation_cache`, and `pending_update_request` are zero-initialized as
        //   `OpaqueStorage`, which matches their Rust defaults (`ZX_KOID_INVALID == 0` and
        //   `ControlInterface::CpuDriver as u64 == 0`, statically asserted above).
        // - `rust_tail_.power_state` is `OpaqueStorage` in C++, so we explicitly write
        //   `PowerState::new()` into it without assuming `Option<u8>::None` is all-zero bytes.
        // - `(&raw mut (*slot).tail).cast::<RustSchedulerTail>()` preserves write provenance and
        //   is valid because both `UnsafeCell` and `ManuallyDrop` are `#[repr(transparent)]`,
        //   avoiding forming any Rust reference to `power_state` before it is initialized.
        unsafe {
            pin_init::pin_init_from_closure(move |slot: *mut Self| {
                cpp_scheduler_init(slot.cast());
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

    /// Sets the initial values of the CPU performance scales for this `Scheduler`
    /// instance from topology data during early boot.
    ///
    /// # Safety
    ///
    /// Must be called during early boot before the scheduler is active and before
    /// concurrent access to `self` is possible.
    pub unsafe fn initialize_processing_rate(&self, scale: SchedProcessingRate) {
        // Since this happens early in boot, before the scheduler is actually running,
        // acquiring the queue lock is unnecessary.
        debug_assert!(scale > SchedProcessingRate::from_raw(0));
        // SAFETY: Called during single-threaded early boot initialization.
        debug_assert!(!unsafe { self.power_level_control_is_enabled() });
        // SAFETY: Called during early boot before concurrent access to `self.state`.
        unsafe {
            let state = self.state.get();
            let plc = &mut (*state).power_level_control;
            plc.processing_rate = scale;
            plc.max_processing_rate = scale;
            plc.default_processing_rate = scale;
            plc.updated_processing_rate = scale;
            plc.processing_rate_reciprocal =
                SchedProcessingRate::from(SchedDuration::from_raw(1) / scale);
            (*state).exported_processing_rate.store(scale.raw_value());
            (*state)
                .exported_max_processing_rate
                .store(plc.clamped_max_processing_rate().raw_value());
        }
    }
    /// Sends a power level request through this scheduler's power level controller for testing.
    /// This method is called from thread and IRQ context to ensure that the underlying machinery
    /// can be safely called within `block`, `unblock`, and other scheduling operations.
    ///
    /// Returns true if the request was sent, false otherwise.
    ///
    /// # Safety
    /// `self` must be a valid initialized `Scheduler` whose `queue_lock_` is not
    /// already held by the current CPU (`TA_EXCL(queue_lock_)`).
    pub unsafe fn request_power_level_for_testing(&self, power_level: u8) -> bool {
        let _irqd = crate::arch_rs::InterruptDisableGuard::new();
        let sched_mut = core::ptr::from_ref(self).cast_mut();
        // SAFETY: `sched_mut` is valid, interrupts are disabled by `_irqd`, and
        // `queue_lock_` is not already held.
        let need_reschedule = unsafe {
            let _guard = QueueLockGuard::acquire(sched_mut);
            (*self.tail_ptr()).power_state.is_valid_active_power_level(power_level)
                && self.pend_power_level_request(power_level)
        };
        if need_reschedule {
            // SAFETY: Interrupts are disabled and `self.this_cpu()` is initialized.
            unsafe { Self::reschedule_mask(cpu_num_to_mask(self.this_cpu())) };
        }
        need_reschedule
    }

    /// Returns a shared reference to `self`'s [`PowerState`].
    ///
    /// # Safety
    ///
    /// The caller must ensure `_token` was obtained from locking `self.queue_lock()`, and that no
    /// mutable access to `self`'s `power_state` occurs for the lifetime `'a`.
    #[inline]
    unsafe fn power_state<'a>(
        &'a self,
        _token: &'a ksync::LockToken<'_, SchedulerQueueLockClass>,
    ) -> &'a PowerState {
        // SAFETY: `tail_ptr` points to `self`'s initialized `RustSchedulerTail`, whose
        // `power_state` is guarded by `queue_lock_`; the caller guarantees `_token` comes from
        // `self.queue_lock()` with no mutable access during `'a`.
        unsafe { &(*self.tail_ptr()).power_state }
    }

    /// Sets the power domain set for this scheduler instance, returning the previous set.
    pub fn exchange_power_domain_set(&self, mut domain_set: PowerDomainSet) -> PowerDomainSet {
        ksync::lock!(let _guard = self.queue_lock().lock_with(ksync::source_tag!()));
        let this_cpu = self.this_cpu();
        // SAFETY: `_guard` holds `self.queue_lock_` with interrupts disabled, serializing access
        // to `power_state` and `power_level_control`. `tail_ptr()` points to `self`'s initialized
        // `RustSchedulerTail`, no other reference to `power_state` exists during this block, and
        // the temporary `&mut PowerState` borrow ends before `&*power_state` is passed to
        // `on_power_domain_set_updated`.
        unsafe {
            let power_state = &raw mut (*self.tail_ptr()).power_state;
            (*power_state).update_power_domain_set(&mut domain_set, this_cpu);
            self.on_power_domain_set_updated(&*power_state);
        }
        domain_set
    }

    /// Sets the power domain set for all CPUs.
    pub fn set_power_domain_set(power_domain_set: &PowerDomainSet) {
        let mut replaced: fbl::Vector<PowerDomainSet> = fbl::Vector::new();
        for (_cpu_num, percpu) in PerCpu::iter() {
            let old = percpu.scheduler.exchange_power_domain_set(power_domain_set.clone());
            if !old.is_empty() {
                if replaced.reserve(PerCpu::processor_count()).is_ok() {
                    let _ = replaced.push_back(old);
                } else {
                    // OOM fallback: wait for all CPUs to exit any interrupt-disabled
                    // `send_pending_power_level_request` while `old` is still alive, then drop it.
                    // SAFETY: `target` is `MpIpiTarget::All` (not `MpIpiTarget::AllButLocal`), so
                    // `mp::sync_exec` does not require interrupts to be disabled on the calling
                    // CPU.
                    unsafe {
                        super::mp::sync_exec(super::mp::MpIpiTarget::All, 0, || {});
                    }
                    drop(old);
                }
            }
        }
        if !replaced.is_empty() {
            // Wait for all online CPUs to pass an interrupt-enabled quiescent point before
            // dropping replaced `PowerDomainSet`s so no in-flight
            // `send_pending_power_level_request` can release the final `RefPtr` with interrupts
            // disabled.
            //
            // SAFETY: `target` is `MpIpiTarget::All` (not `MpIpiTarget::AllButLocal`), so
            // `mp::sync_exec` does not require interrupts to be disabled on the calling CPU.
            unsafe {
                super::mp::sync_exec(super::mp::MpIpiTarget::All, 0, || {});
            }
        }
    }

    /// Returns the current active power level, if any.
    pub fn get_active_power_level(&self) -> Option<u8> {
        ksync::lock!(let guard = self.queue_lock().lock_with(ksync::source_tag!()));
        // SAFETY: `guard.token()` was obtained from `self.queue_lock()`, and no mutable access to
        // `power_state` occurs while the shared reference is live.
        unsafe { self.power_state(guard.token()) }.active_power_level()
    }

    /// Returns the current power domain for this scheduler instance.
    #[cfg(ktest)]
    pub fn get_power_domain_for_testing(&self) -> Option<RefPtr<PowerDomain>> {
        ksync::lock!(let guard = self.queue_lock().lock_with(ksync::source_tag!()));
        // SAFETY: `guard.token()` was obtained from `self.queue_lock()`, and no mutable access to
        // `power_state` occurs while the shared reference is live.
        unsafe { self.power_state(guard.token()) }.domain().clone()
    }

    /// Returns the steady-state idle power in nanowatts latched by the last reschedule on this CPU.
    /// Updates from [`Self::update_active_power_level`] are reflected after the next reschedule.
    #[cfg(ktest)]
    pub fn get_idle_power_nw_for_testing(&self) -> u64 {
        ksync::lock!(let _guard = self.queue_lock().lock_with(ksync::source_tag!()));
        // SAFETY: `_guard` holds `self.queue_lock_`, which protects `self.state`.
        unsafe { (*self.state.get()).power_level_control.idle_power_nw }
    }

    /// Returns the current power domain set for this scheduler instance.
    pub fn get_power_domain_set_for_testing(&self) -> PowerDomainSet {
        ksync::lock!(let guard = self.queue_lock().lock_with(ksync::source_tag!()));
        // SAFETY: `guard.token()` was obtained from `self.queue_lock()`, and no mutable access to
        // `power_state` occurs while the shared reference is live.
        unsafe { self.power_state(guard.token()) }.power_domain_set().clone()
    }

    /// Returns a consistent snapshot of this scheduler's power domain and power level state.
    pub fn power_state_snapshot(&self) -> SchedulerPowerStateSnapshot {
        ksync::lock!(let guard = self.queue_lock().lock_with(ksync::source_tag!()));
        // SAFETY: `guard.token()` was obtained from `self.queue_lock()`, and no mutable access to
        // `power_state` occurs while `power_state` is live.
        let power_state = unsafe { self.power_state(guard.token()) };
        // SAFETY: `guard` holds `self.queue_lock_`, which protects `self.state`.
        let (active_power_coefficient_nw, idle_power_nw) = unsafe {
            let control = &(*self.state.get()).power_level_control;
            (control.active_power_coefficient_nw, control.idle_power_nw)
        };
        SchedulerPowerStateSnapshot {
            domain_id: power_state.domain().as_ref().map(|d| d.id()),
            active_power_level: power_state.active_power_level(),
            idle_state_index: power_state.domain().as_ref().map(|_| power_state.idle_state_index()),
            active_power_coefficient_nw,
            idle_power_nw,
        }
    }

    /// Updates the performance scales of the requested CPUs and returns the
    /// effective values in place, which may be different than the requested values
    /// if they are below the minimum safe values for the respective CPUs.
    ///
    /// Requires `info.len() <= num CPUs`.
    ///
    /// # Safety
    /// `info.len()` and each `entry.logical_cpu_number` must be valid CPU numbers
    /// (`< PerCpu::processor_count()`), and no `queue_lock_` may be held by the
    /// current CPU (`TA_EXCL(queue_lock_)`).
    pub unsafe fn update_processing_rates(info: &mut [zx_types::zx_cpu_performance_info_t]) {
        debug_assert!(info.len() <= PerCpu::processor_count());
        let _irqd = crate::arch_rs::InterruptDisableGuard::new();

        let mut cpus_to_reschedule_mask: CpuMask = 0;
        for entry in info.iter_mut() {
            debug_assert!((entry.logical_cpu_number as usize) < PerCpu::processor_count());

            cpus_to_reschedule_mask |= cpu_num_to_mask(entry.logical_cpu_number);
            // SAFETY: `entry.logical_cpu_number` is a valid CPU number, interrupts are
            // disabled by `_irqd`, and `queue_lock_` is acquired before forming
            // `&Scheduler` on `sched_ptr`.
            unsafe {
                let sched_ptr = scheduler_get(entry.logical_cpu_number);
                let _guard = QueueLockGuard::acquire(sched_ptr);
                let scheduler = &*sched_ptr;

                // TODO(eieio): Apply a minimum value threshold.
                scheduler
                    .user_set_processing_rate(to_sched_processing_rate(entry.performance_scale));
                // Return the original performance scale (i.e. processing rate).
                entry.performance_scale = to_user_performance_scale(scheduler.processing_rate());
            }
        }

        // SAFETY: Interrupts are disabled and no `queue_lock_` is held.
        unsafe { Self::reschedule_mask(cpus_to_reschedule_mask) };
    }

    /// Gets the performance scales of up to `info.len()` CPUs. Returns the last
    /// values requested by userspace, even if they have not yet taken effect.
    ///
    /// Requires `info.len() <= num CPUs`.
    ///
    /// # Safety
    ///
    /// `info.len()` must not exceed `PerCpu::processor_count()`, and no `queue_lock_`
    /// may already be held by the current CPU.
    pub unsafe fn get_performance_scales(info: &mut [zx_types::zx_cpu_performance_info_t]) {
        let processor_count = PerCpu::processor_count();
        debug_assert!(info.len() <= processor_count);
        for (i, entry) in info.iter_mut().enumerate() {
            let cpu = i as CpuNum;
            // SAFETY: `i < info.len() <= processor_count`, so `cpu` is a valid CPU
            // with an initialized `Scheduler`, and `queue_lock_` is not held.
            let sched_ptr = unsafe { scheduler_get(cpu) };
            // SAFETY: `sched_ptr` is valid and `queue_lock_` is not already held.
            let _guard = unsafe { QueueLockIrqSaveGuard::acquire(sched_ptr) };
            entry.logical_cpu_number = cpu;
            // SAFETY: `sched_ptr` is valid and `_guard` holds its `queue_lock_`.
            entry.performance_scale = to_user_performance_scale(unsafe {
                (*(*sched_ptr).state.get()).power_level_control.updated_processing_rate
            });
        }
    }

    /// Gets the default performance scales of up to `info.len()` CPUs. Returns the
    /// initial values determined by the system topology, or 1.0 when no topology
    /// is available.
    ///
    /// Requires `info.len() <= num CPUs`.
    ///
    /// # Safety
    ///
    /// `info.len()` must not exceed `PerCpu::processor_count()`, and no `queue_lock_`
    /// may already be held by the current CPU.
    pub unsafe fn get_default_performance_scales(info: &mut [zx_types::zx_cpu_performance_info_t]) {
        let processor_count = PerCpu::processor_count();
        debug_assert!(info.len() <= processor_count);
        for (i, entry) in info.iter_mut().enumerate() {
            let cpu = i as CpuNum;
            // SAFETY: `i < info.len() <= processor_count`, so `cpu` is a valid CPU
            // with an initialized `Scheduler`, and `queue_lock_` is not held.
            let sched_ptr = unsafe { scheduler_get(cpu) };
            // SAFETY: `sched_ptr` is valid and `queue_lock_` is not already held.
            let _guard = unsafe { QueueLockIrqSaveGuard::acquire(sched_ptr) };
            entry.logical_cpu_number = cpu;
            // SAFETY: `sched_ptr` is valid and `_guard` holds its `queue_lock_`.
            entry.performance_scale = to_user_performance_scale(unsafe {
                (*(*sched_ptr).state.get()).power_level_control.max_processing_rate
            });
        }
    }

    /// Updates the performance limits of the requested CPUs.
    ///
    /// Requires `limits.len() <= num CPUs`.
    ///
    /// # Safety
    /// `limits.len()` and each `entry.logical_cpu_number` must be valid CPU
    /// numbers (`< PerCpu::processor_count()`), and no `queue_lock_` may be held by
    /// the current CPU (`TA_EXCL(queue_lock_)`).
    pub unsafe fn update_processing_limits(limits: &[zx_types::zx_cpu_perf_limit_t]) {
        debug_assert!(limits.len() <= PerCpu::processor_count());
        let _irqd = crate::arch_rs::InterruptDisableGuard::new();

        // Set the limits for each CPU in the given limits slice, keeping track of one
        // CPU per domain to evaluate the domain's active power level.
        let mut cpus_for_handled_domains: CpuMask = 0;
        let mut cpus_to_evaluate_updates: CpuMask = 0;
        for entry in limits.iter() {
            if entry.limit_type == zx_types::ZX_CPU_PERF_LIMIT_TYPE_RATE {
                debug_assert!((entry.logical_cpu_number as usize) < PerCpu::processor_count());
                // SAFETY: `entry.logical_cpu_number` is a valid CPU number, interrupts
                // are disabled by `_irqd`, and `_guard` acquires `queue_lock_` before
                // forming `&Scheduler` on `sched_ptr`.
                unsafe {
                    let sched_ptr = scheduler_get(entry.logical_cpu_number);
                    let _guard = QueueLockGuard::acquire(sched_ptr);
                    let scheduler = &*sched_ptr;

                    // Convert the user limits, expressed in units of USER_PROCESSING_RATE_SCALE,
                    // using the 64-bit `FastFixed` division path. The generic `Fixed` division
                    // evaluates in i128 and requires the 128-bit division builtins, which the
                    // kernel does not link. Values above the scale saturate and are clamped to
                    // 1.0 by `user_set_processing_rate_limits`.
                    let scale = FastFixed::<u64, 0>::from_raw(USER_PROCESSING_RATE_SCALE);
                    let min =
                        SchedProcessingRate::from(FastFixed::<u64, 0>::from_raw(entry.min) / scale);
                    let max =
                        SchedProcessingRate::from(FastFixed::<u64, 0>::from_raw(entry.max) / scale);
                    scheduler.user_set_processing_rate_limits(min, max);

                    // A rate change only needs to be evaluated for one active CPU in each domain.
                    let cpu_mask = cpu_num_to_mask(entry.logical_cpu_number);
                    let is_domain_handled = (cpus_for_handled_domains & cpu_mask) != 0;
                    if scheduler.is_scheduler_active_locked()
                        && scheduler.power_level_control_is_enabled()
                        && !is_domain_handled
                    {
                        cpus_to_evaluate_updates |= cpu_mask;
                        let domain_cpu_mask = scheduler.power_domain_cpus();
                        cpus_for_handled_domains |= domain_cpu_mask;
                    }
                }
            }
        }

        // Reevaluate the power level for each updated domain.
        let mut cpu_mask = cpus_to_evaluate_updates;
        while cpu_mask != 0 {
            let cpu = remove_cpu_from_mask(&mut cpu_mask);
            // SAFETY: `cpu` is a valid CPU number, interrupts are disabled, and
            // `_guard` acquires `queue_lock_` before forming `&Scheduler`.
            unsafe {
                let sched_ptr = scheduler_get(cpu);
                let _guard = QueueLockGuard::acquire(sched_ptr);
                let scheduler = &*sched_ptr;
                scheduler.reevaluate_current_power_level();
            }
        }

        // SAFETY: Interrupts are disabled and no `queue_lock_` is held.
        unsafe { Self::reschedule_mask(cpus_to_evaluate_updates) };
    }
    /// Gets the processing limits of up to `limits.len()` CPUs.
    ///
    /// Requires `limits.len() <= num CPUs`.
    ///
    /// # Safety
    ///
    /// `limits.len()` must not exceed `PerCpu::processor_count()`, and no `queue_lock_`
    /// may already be held by the current CPU.
    pub unsafe fn get_processing_limits(limits: &mut [zx_types::zx_cpu_perf_limit_t]) {
        let processor_count = PerCpu::processor_count();
        debug_assert!(limits.len() <= processor_count);
        for (i, entry) in limits.iter_mut().enumerate() {
            let cpu = i as CpuNum;
            // SAFETY: `i < limits.len() <= processor_count`, so `cpu` is a valid CPU
            // with an initialized `Scheduler`, and `queue_lock_` is not held.
            let sched_ptr = unsafe { scheduler_get(cpu) };
            // SAFETY: `sched_ptr` is valid and `queue_lock_` is not already held.
            let _guard = unsafe { QueueLockIrqSaveGuard::acquire(sched_ptr) };

            entry.logical_cpu_number = cpu;
            entry.limit_type = zx_types::ZX_CPU_PERF_LIMIT_TYPE_RATE;
            // SAFETY: `sched_ptr` is valid and `_guard` holds its `queue_lock_`.
            unsafe {
                let plc = &(*(*sched_ptr).state.get()).power_level_control;
                entry.min = Self::round_1000(plc.processing_rate_limit_min);
                entry.max = Self::round_1000(plc.processing_rate_limit_max);
            }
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

    /// Re-latches the active and idle power coefficients if a rate or coefficient update is
    /// pending and, if the processing rate changed, updates the rate, reciprocal, and exported
    /// atomic shadow variables. Called by `reschedule_common` after accounting is performed for
    /// the time spent at the previous OPP. Returns `true` only if the processing rate changed.
    ///
    /// # Safety
    ///
    /// The caller must ensure that the scheduler's queue lock is held before calling
    /// this method to guarantee consistent access to the power level control properties.
    unsafe fn update_processing_rate(&self, boot_ticks: zx_types::zx_instant_boot_ticks_t) -> bool {
        let state = self.state.get();
        // SAFETY: The caller holds `queue_lock_`, synchronizing access to `power_level_control`,
        // `power_state`, and exported processing rate state.
        unsafe {
            let rate_changed = (*state).power_level_control.processing_rate
                != (*state).power_level_control.updated_processing_rate;
            if (*state).power_level_control.is_processing_rate_update_pending() {
                core::hint::cold_path();
                (*state).power_level_control.has_pending_power_coefficient_update = false;
                let power_state = &(*self.tail_ptr()).power_state;
                (*state).power_level_control.active_power_coefficient_nw =
                    power_state.active_power_coefficient_nw();
                (*state).power_level_control.idle_power_nw = power_state.idle_power_nw();
                if rate_changed {
                    let rate = (*state).power_level_control.updated_processing_rate;
                    (*state).power_level_control.processing_rate = rate;
                    (*state).power_level_control.processing_rate_reciprocal =
                        SchedProcessingRate::from(SchedDuration::from_raw(1) / rate);
                    if !self.power_level_control_is_enabled() {
                        (*state).power_level_control.max_processing_rate = rate;
                        let clamped_max =
                            (*state).power_level_control.clamped_max_processing_rate();
                        (*state).exported_max_processing_rate.store(clamped_max.raw_value());
                    }
                    (*state).exported_processing_rate.store(rate.raw_value());
                    self.trace_processing_rate(rate, boot_ticks);
                    return true;
                }
            }
            false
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

    /// Evaluates the fair bandwidth demand and updates the period scale, preventing fair bandwidth
    /// time slices from becoming too small, and causing thrashing, by ensuring that threads with
    /// the minimum weight in the queue get at least the minimum capacity.
    ///
    /// To guarantee that a fair bandwidth thread receives at least a minimum capacity, the
    /// following relationship must hold:
    ///
    ///   w_min / w_total >= C_min / T_default
    ///
    /// Where:
    ///
    ///   w_min is the minimum weight of threads in the run queue and the active thread.
    ///   w_total is the total weight of the run queue.
    ///   C_min is the minimum capacity.
    ///   T_default is the default fair task period.
    ///
    /// If this relationship does not hold, a scale factor is applied to expand the fair task period
    /// and ensure that tasks with the minimum weight receive the minimum capacity:
    ///
    ///   s = C_min / T_default * w_total / w_min
    ///
    /// # Safety
    /// The caller must hold this scheduler's `queue_lock_`. On the C++ side
    /// `rust_state_` is `TA_GUARDED(queue_lock_)`, so holding the lock gives this
    /// call exclusive access to the fair run queue and `fair_affine_transform`
    /// for its duration.
    unsafe fn update_fair_bandwidth_period(&self, now: SchedTime) {
        // SAFETY: The caller holds `queue_lock_`, which guards `active_thread_weight`.
        let active_thread_weight = unsafe { (*self.state.get()).active_thread_weight };

        // Returns the minimum weight of the run queue, including the active thread.
        let get_min_weight = || {
            // SAFETY: The caller holds `queue_lock_`, so the fair run queue cannot
            // change while this shared reference is live.
            let fair_run_queue = unsafe { &*self.fair_run_queue() };
            if fair_run_queue.is_empty() {
                return active_thread_weight;
            }
            // Note that `root_cursor()` is only meaningful for a non-empty tree: the root
            // pointer of an empty `WavlTree` is null rather than the sentinel.
            let root = fair_run_queue.root_cursor().get().expect("non-empty run queue has a root");
            // SAFETY: `root` is a live thread enqueued on this scheduler, and `queue_lock_`
            // is held, which guards its `subtree_invariants`.
            unsafe {
                self.assert_in_run_queue(root);
                core::cmp::min(
                    active_thread_weight,
                    (*Thread::scheduler_state_raw(root)).subtree_invariants.min_weight,
                )
            }
        };

        let min_weight = get_min_weight();
        // SAFETY: Forwarded from the caller.
        let weight_total = unsafe { self.weight_total() };

        // `fair_affine_transform` is guarded by `queue_lock_`, which the caller holds.
        // Access it through a raw pointer so that no reference is live across the
        // calls to `set_fair_period`.
        let affine = unsafe { &raw mut (*self.state.get()).fair_affine_transform };

        if min_weight < weight_total * K_MIN_FAIR_UTILIZATION {
            let min_utilization = SchedUtilization::from(min_weight / weight_total);
            let slope = Slope::from(min_utilization / K_MIN_FAIR_UTILIZATION);
            let slope = core::cmp::max(slope, Affine::K_MIN_SLOPE);

            // SAFETY: `queue_lock_` is held (see above).
            if unsafe { (*affine).slope } != slope {
                // SAFETY: As above.
                unsafe { (*affine).change_slope_at_monotonic_time(now, slope) };
                let fair_period = SchedDuration::from(K_DEFAULT_FAIR_PERIOD / slope);
                // SAFETY: Forwarded from the caller.
                unsafe { self.set_fair_period(fair_period) };
            }
        } else if unsafe { (*affine).slope } != Affine::K_MAX_SLOPE {
            // SAFETY: `queue_lock_` is held (see above).
            unsafe { (*affine).change_slope_at_monotonic_time(now, Affine::K_MAX_SLOPE) };
            // SAFETY: Forwarded from the caller.
            unsafe { self.set_fair_period(K_DEFAULT_FAIR_PERIOD) };
        }
    }

    /// Evaluates the given `run_queue` for the thread with the earliest finish time
    /// that has a start time earlier than or equal to the given `eligible_time` and
    /// passes the given `predicate`, and asserts that any returned thread is
    /// associated with this scheduler.
    ///
    /// # Safety
    /// The caller must hold `queue_lock_`, which protects `run_queue` and the
    /// scheduler state of threads in it.
    unsafe fn find_earliest_eligible_thread<F>(
        &self,
        run_queue: &RunQueue,
        eligible_time: SchedTime,
        predicate: F,
    ) -> *mut Thread
    where
        F: Fn(*mut Thread) -> bool,
    {
        // SAFETY: `queue_lock_` is held by the caller.
        let out = unsafe { find_earliest_eligible_thread(run_queue, eligible_time, predicate) };
        if !out.is_null() {
            // SAFETY: `out` is in `run_queue` and `queue_lock_` is held.
            unsafe { self.assert_in_scheduler(out) };
        }
        out
    }

    /// Returns true if there is at least one eligible deadline thread in the
    /// run queue.
    ///
    /// # Safety
    /// The caller must hold `queue_lock_`.
    unsafe fn is_deadline_thread_eligible(&self, eligible_time: SchedTime) -> bool {
        // SAFETY: `queue_lock_` is held by the caller, which guards the deadline run
        // queues and the `start_time` of threads enqueued in them.
        unsafe {
            let critical_queue = self.critical_deadline_queue();
            let deadline_queue = self.deadline_queue();

            for queue in [critical_queue, deadline_queue] {
                if let Some(front) = (*queue).front() {
                    self.assert_in_run_queue(front);
                    let state_ptr = Thread::scheduler_state_raw(front);
                    if (*state_ptr).start_time <= eligible_time {
                        return true;
                    }
                }
            }
            false
        }
    }

    /// Returns true if there is at least one eligible fair thread in the run
    /// queue.
    ///
    /// # Safety
    /// The caller must hold `queue_lock_`.
    unsafe fn is_fair_thread_eligible(&self, eligible_time: SchedTime) -> bool {
        // SAFETY: `queue_lock_` is held by the caller, which guards the fair run
        // queue, the affine transform, and the `start_time` of enqueued threads.
        unsafe {
            let fair_queue = self.fair_run_queue();
            let Some(front_ref) = (*fair_queue).front() else {
                return false;
            };

            let variable_eligible_time = self.monotonic_to_variable(eligible_time);
            self.assert_in_run_queue(front_ref);
            let state_ptr = Thread::scheduler_state_raw(front_ref);
            (*state_ptr).start_time <= variable_eligible_time
        }
    }

    /// Returns true if the given thread is critical deadline scheduled.
    ///
    /// # Safety
    /// `thread` must point to a valid `Thread`, and the caller must hold either
    /// `queue_lock_` (if `thread` is associated with this scheduler) or at least
    /// shared access to `thread`'s lock.
    unsafe fn is_critical_deadline_thread(&self, thread: *const Thread) -> bool {
        // SAFETY: The caller holds `queue_lock_` or `thread`'s lock, synchronizing
        // access to `effective_profile.critical`. We project through a raw pointer
        // rather than forming `&SchedulerState` because `dirty_flags` may be written
        // under `thread`'s lock alone.
        unsafe {
            let state = Thread::scheduler_state_raw(thread);
            (*state).effective_profile.critical
        }
    }

    /// Dequeues the eligible thread with the earliest deadline. The caller must
    /// ensure that there is at least one eligible thread in either the critical
    /// deadline run queue or the deadline run queue.
    ///
    /// # Safety
    /// The caller must hold `queue_lock_`.
    unsafe fn dequeue_deadline_thread(&self, eligible_time: SchedTime) -> DequeueResult {
        let trace = local_ktrace_begin_scope!(DETAILED, "dequeue_deadline_thread");
        // SAFETY: `queue_lock_` is held by the caller, which guards the deadline run
        // queues, power level control state, and the SOVs (`start_time`, `finish_time`,
        // queue node) of threads enqueued in this scheduler (matching C++
        // `MarkHasOwnedThreadAccess`).
        unsafe {
            let critical_queue = self.critical_deadline_queue_mut();
            let deadline_queue = self.deadline_queue_mut();
            debug_assert!(!(*critical_queue).is_empty() || !(*deadline_queue).is_empty());

            let critical_thread =
                self.find_earliest_eligible_thread(&*critical_queue, eligible_time, accept_all);

            let is_oversubscribed = self.normalized_utilization() > K_CPU_UTILIZATION_LIMIT;

            let eligible_thread = if is_oversubscribed && !critical_thread.is_null() {
                critical_thread
            } else {
                let normal_thread =
                    self.find_earliest_eligible_thread(&*deadline_queue, eligible_time, accept_all);
                // There must be at least one eligible deadline thread, whether critical or
                // normal.
                debug_assert!(!critical_thread.is_null() || !normal_thread.is_null());
                self.earliest_deadline_thread(critical_thread, normal_thread)
            };

            debug_assert!(
                !eligible_thread.is_null(),
                "eligible_time={}",
                eligible_time.raw_value()
            );

            // `eligible_thread`'s scheduler variables may be accessed here: `queue_lock_` is held
            // and the thread is in a run queue protected by the same lock.
            let is_critical = self.is_critical_deadline_thread(eligible_thread);
            let queue = if is_critical { critical_queue } else { deadline_queue };
            pin_run_queue(queue).erase_raw(eligible_thread);
            self.trace_thread_queue_event(
                ktrace::intern_string!("tqe_deque_deadline"),
                eligible_thread,
            );
            debug_assert_eq!(
                (*Thread::scheduler_queue_state_raw(eligible_thread)).disposition(),
                QueueDisposition::Associated
            );

            let state_ptr = Thread::scheduler_state_raw(eligible_thread);
            let start_time = (*state_ptr).start_time;
            let finish_time = (*state_ptr).finish_time;
            if finish_time <= eligible_time {
                COUNTER_DEADLINE_PAST.add(1);
            }

            ktrace::end_scope!(
                trace,
                "start time" => start_time,
                "finish time" => finish_time,
            );

            DequeueResult::from_thread(eligible_thread)
        }
    }

    /// Dequeues the eligible thread with the earliest virtual finish time. The
    /// caller must ensure that there is at least one thread in the queue.
    ///
    /// # Safety
    /// The caller must hold `queue_lock_`.
    unsafe fn dequeue_fair_thread(&self, monotonic_eligible_time: SchedTime) -> DequeueResult {
        let trace = local_ktrace_begin_scope!(DETAILED, "dequeue_fair_thread");
        // SAFETY: `queue_lock_` is held by the caller, which guards the fair run
        // queue, the affine transform, and the SOVs (`start_time`, `finish_time`,
        // `subtree_invariants`, queue node) of threads enqueued in this scheduler
        // (matching C++ `MarkHasOwnedThreadAccess`).
        unsafe {
            let fair_queue = self.fair_run_queue_mut();

            // Convert monotonic eligible time to variable time to compare with fair run
            // queue values.
            let mut variable_eligible_time = self.monotonic_to_variable(monotonic_eligible_time);

            // `earliest_thread`'s scheduler variables may be accessed here: `queue_lock_`
            // is held and the thread is in a run queue protected by the same lock.
            let earliest_thread: *const Thread =
                (*fair_queue).front().map_or(core::ptr::null(), core::ptr::from_ref);
            debug_assert!(!earliest_thread.is_null());
            let earliest_state_ptr = Thread::scheduler_state_raw(earliest_thread);

            // If there are no eligible fair threads, snap the variable timeline to the
            // earliest start time.
            let earliest_start = (*earliest_state_ptr).start_time;
            if variable_eligible_time < earliest_start {
                COUNTER_FAIR_TIMELINE_SNAP_COUNT.add(1);
                let diff = earliest_start - variable_eligible_time;
                COUNTER_FAIR_TIMELINE_SNAP_TIME.add(diff.raw_value());

                (*self.state.get())
                    .fair_affine_transform
                    .snap(monotonic_eligible_time, earliest_start);
                variable_eligible_time = earliest_start;
            }

            let eligible_thread = self.find_earliest_eligible_thread(
                &*fair_queue,
                variable_eligible_time,
                accept_all,
            );
            debug_assert!(
                !eligible_thread.is_null(),
                "vearliest_start={}, veligible_time={} , vstart_time={}, vfinish_time={}, vmin_finish_time={}!",
                earliest_start.raw_value(),
                variable_eligible_time.raw_value(),
                (*earliest_state_ptr).start_time.raw_value(),
                (*earliest_state_ptr).finish_time.raw_value(),
                (*earliest_state_ptr).subtree_invariants.min_finish_time.raw_value(),
            );

            // Same argument as before for `MarkHasOwnedThreadAccess(*eligible_thread)`:
            // we are holding `queue_lock_`, and we just found this thread in the scheduler.
            pin_run_queue(fair_queue).erase_raw(eligible_thread);
            self.trace_thread_queue_event(
                ktrace::intern_string!("tqe_deque_fair"),
                eligible_thread,
            );
            debug_assert_eq!(
                (*Thread::scheduler_queue_state_raw(eligible_thread)).disposition(),
                QueueDisposition::Associated
            );

            let state_ptr = Thread::scheduler_state_raw(eligible_thread);
            let var_start_time = (*state_ptr).start_time;
            let var_finish_time = (*state_ptr).finish_time;
            let mono_start_time_ns = self.variable_to_monotonic(var_start_time);
            let mono_finish_time_ns = self.variable_to_monotonic(var_finish_time);

            ktrace::end_scope!(
                trace,
                "var_start_time" => var_start_time,
                "var_finish_time" => var_finish_time,
                "mono_start_time" => mono_start_time_ns,
                "mono_finish_time" => mono_finish_time_ns,
            );

            DequeueResult::with_pending_update(
                eligible_thread,
                mono_start_time_ns,
                mono_finish_time_ns,
            )
        }
    }

    /// Returns the eligible fair thread in the run queue with a finish time
    /// earlier than the given finish time, or null if one does not exist.
    ///
    /// See the note in `find_earliest_eligible_thread` for lifecycle rules for the
    /// returned pointer (if any).
    ///
    /// # Safety
    /// The caller must hold `queue_lock_`.
    unsafe fn find_earlier_fair_thread(
        &self,
        eligible_time: SchedTime,
        finish_time: SchedTime,
    ) -> *mut Thread {
        // SAFETY: `queue_lock_` is held by the caller, which guards the fair run
        // queue, the affine transform, and the `finish_time` of enqueued threads
        // (matching C++ `MarkHasOwnedThreadAccess`).
        unsafe {
            let fair_queue = self.fair_run_queue();
            // Convert monotonic to variable times to compare with fair run queue values.
            let variable_eligible_time = self.monotonic_to_variable(eligible_time);
            let variable_finish_time = self.monotonic_to_variable(finish_time);

            let eligible_thread = self.find_earliest_eligible_thread(
                &*fair_queue,
                variable_eligible_time,
                accept_all,
            );

            if !eligible_thread.is_null() {
                // `eligible_thread`'s scheduler variables may be accessed here: `queue_lock_` is held
                // and the thread is in a run queue protected by the same lock.
                let state_ptr = Thread::scheduler_state_raw(eligible_thread);
                if (*state_ptr).finish_time < variable_finish_time {
                    return eligible_thread;
                }
            }
            core::ptr::null_mut()
        }
    }

    /// Removes the eligible fair thread with a finish time earlier than the given
    /// finish time and returns it, or an empty result if one does not exist.
    ///
    /// # Safety
    /// The caller must hold `queue_lock_`.
    unsafe fn dequeue_earlier_fair_thread(
        &self,
        eligible_time: SchedTime,
        finish_time: SchedTime,
    ) -> DequeueResult {
        let _trace = local_ktrace_begin_scope!(DETAILED, "dequeue_earlier_fair_thread");
        // SAFETY: `queue_lock_` is held by the caller, which guards the fair run
        // queue, the affine transform, and the SOVs (`start_time`, `finish_time`,
        // queue node) of threads enqueued in this scheduler (matching C++
        // `MarkHasOwnedThreadAccess`).
        unsafe {
            let eligible_thread = self.find_earlier_fair_thread(eligible_time, finish_time);
            if !eligible_thread.is_null() {
                // `eligible_thread`'s scheduler variables may be accessed here: `queue_lock_` is held
                // and the thread is in a run queue protected by the same lock.
                let fair_queue = self.fair_run_queue_mut();
                pin_run_queue(fair_queue).erase_raw(eligible_thread);
                self.trace_thread_queue_event(
                    ktrace::intern_string!("tqe_deque_earlier_fair"),
                    eligible_thread,
                );
                debug_assert_eq!(
                    (*Thread::scheduler_queue_state_raw(eligible_thread)).disposition(),
                    QueueDisposition::Associated
                );

                let state_ptr = Thread::scheduler_state_raw(eligible_thread);
                let mono_start_time_ns = self.variable_to_monotonic((*state_ptr).start_time);
                let mono_finish_time_ns = self.variable_to_monotonic((*state_ptr).finish_time);

                DequeueResult::with_pending_update(
                    eligible_thread,
                    mono_start_time_ns,
                    mono_finish_time_ns,
                )
            } else {
                DequeueResult::empty()
            }
        }
    }

    /// Removes the eligible deadline thread with a finish time earlier than the
    /// given reference thread's finish time and criticality and returns it, or an
    /// empty result if one does not exist.
    ///
    /// # Safety
    /// `reference_thread` must point to a valid `Thread`, and the caller must hold
    /// `queue_lock_` and at least shared access to `reference_thread`'s lock.
    unsafe fn dequeue_earlier_deadline_thread(
        &self,
        eligible_time: SchedTime,
        reference_thread: *const Thread,
    ) -> DequeueResult {
        let _trace = local_ktrace_begin_scope!(DETAILED, "dequeue_earlier_deadline_thread");
        // SAFETY: `queue_lock_` and `reference_thread`'s lock are held by the caller,
        // guarding the deadline run queues and the SOVs of enqueued threads (matching
        // C++ `MarkHasOwnedThreadAccess`).
        unsafe {
            let eligible_thread =
                self.find_earlier_deadline_thread(eligible_time, reference_thread);
            if !eligible_thread.is_null() {
                // `eligible_thread`'s scheduler variables may be accessed here: `queue_lock_` is held
                // and the thread is in a run queue protected by the same lock.
                let is_critical = self.is_critical_deadline_thread(eligible_thread);
                let queue = if is_critical {
                    self.critical_deadline_queue_mut()
                } else {
                    self.deadline_queue_mut()
                };
                pin_run_queue(queue).erase_raw(eligible_thread);
                self.trace_thread_queue_event(
                    ktrace::intern_string!("tqe_deque_earlier_deadline"),
                    eligible_thread,
                );
                debug_assert_eq!(
                    (*Thread::scheduler_queue_state_raw(eligible_thread)).disposition(),
                    QueueDisposition::Associated
                );
                DequeueResult::from_thread(eligible_thread)
            } else {
                DequeueResult::empty()
            }
        }
    }

    /// Adds a thread to the run queue tree. The thread must be active on this
    /// CPU.
    ///
    /// # Safety
    /// `thread` must point to a valid `Thread`, and the caller must hold both
    /// `queue_lock_` and `thread`'s lock exclusively.
    unsafe fn queue_thread(&self, thread: *mut Thread, placement: Placement, now: SchedTime) {
        let trace = local_ktrace_begin_scope!(
            DETAILED,
            "queue_thread",
            "placement" => placement_to_str(placement),
        );
        // SAFETY: `thread` is valid and both `queue_lock_` and `thread`'s lock are held
        // exclusively. We use `state_ptr` rather than holding `&mut SchedulerState` across
        // `insert_raw` (whose WAVLTree observer hooks borrow `thread`'s `SchedulerState`)
        // and `trace_thread_queue_event`.
        unsafe {
            let state_ptr = Thread::scheduler_state_raw(thread);

            debug_assert_eq!((*state_ptr).state, ThreadState::Ready);
            debug_assert!(!Thread::is_idle_ptr(thread));
            debug_assert!(placement != Placement::Association);

            // Check the consistency of the start and finish times before adding the
            // thread to the run queue.
            // LINT.IfChange(scheduler_start_finish_time)
            debug_assert!(
                (*state_ptr).start_time < (*state_ptr).finish_time,
                "state.start_time < state.finish_time: now={} start={} finish={} \
                 remaining_time_slice={} fair_period={} mono_ref={} var_ref={} slope={}\n",
                now.raw_value(),
                (*state_ptr).start_time.raw_value(),
                (*state_ptr).finish_time.raw_value(),
                (*state_ptr).remaining_time_slice_ns().raw_value(),
                self.fair_period().raw_value(),
                (*self.state.get()).fair_affine_transform.monotonic_reference_time.raw_value(),
                (*self.state.get()).fair_affine_transform.variable_reference_time.raw_value(),
                (*self.state.get()).fair_affine_transform.slope,
            );
            // LINT.ThenChange(//tools/testing/tefmocheck/check-configs.yaml:scheduler_start_finish_time)

            // Only update the enqueue time and emit a flow event if this is an insertion,
            // preemption, or migration. In contrast, an adjustment only changes the queue
            // position in the same queue due to a parameter change and should not perform
            // these actions.
            if !matches!(placement, Placement::Adjustment) {
                if matches!(placement, Placement::Migration) {
                    // Connect the flow into the previous queue to the new queue.
                    local_ktrace_flow_step!(FLOW, "sched_latency", (*state_ptr).flow_id);
                } else {
                    // Reuse this member to track the time the thread enters the run queue. It
                    // is not read outside of the scheduler unless the thread state is
                    // THREAD_RUNNING.
                    (*state_ptr).last_started_running = now;
                    let flow_id = self.next_flow_id();
                    (*state_ptr).flow_id = flow_id;
                    local_ktrace_flow_begin!(FLOW, "sched_latency", flow_id);
                }
            }

            let is_fair = (*state_ptr).effective_profile.is_fair();
            let is_critical = (*state_ptr).effective_profile.critical;

            // Insert the thread into the appropriate run queue.
            if is_fair {
                // Convert start and finish times to variable time before inserting.
                // TODO(eieio): Convert from standard period to local period.
                self.monotonic_to_variable_in_place(&mut (*state_ptr).start_time);
                self.monotonic_to_variable_in_place(&mut (*state_ptr).finish_time);

                let fair_queue = self.fair_run_queue_mut();
                pin_run_queue(fair_queue).insert_raw(thread);
            } else {
                let queue = if is_critical {
                    self.critical_deadline_queue_mut()
                } else {
                    self.deadline_queue_mut()
                };
                pin_run_queue(queue).insert_raw(thread);
            }

            if !matches!(placement, Placement::Adjustment) {
                self.trace_thread_queue_event(ktrace::intern_string!("tqe_enque"), thread);
            }

            ktrace::end_scope!(
                trace,
                "start time" => (*state_ptr).start_time,
                "finish time" => (*state_ptr).finish_time,
            );
        }
    }

    /// Removes a specific thread from its current `RunQueue`. Note that the thread
    /// must currently exist in its queue, it is an error otherwise.
    ///
    /// # Safety
    /// `thread` must point to a valid `Thread`, and the caller must hold both
    /// `queue_lock_` and `thread`'s lock exclusively.
    unsafe fn erase_from_queue(&self, thread: *mut Thread) {
        // SAFETY: `thread` is valid and both `queue_lock_` and `thread`'s lock are held
        // exclusively. We use `state_ptr` rather than holding `&mut SchedulerState` across
        // `erase_raw` (whose WAVLTree observer hooks borrow `thread`'s `SchedulerState`).
        unsafe {
            debug_assert!((*Thread::scheduler_queue_state_raw(thread)).in_queue());
            let state_ptr = Thread::scheduler_state_raw(thread);
            let is_fair = (*state_ptr).effective_profile.is_fair();
            let is_critical = (*state_ptr).effective_profile.critical;

            let queue = if is_fair {
                self.fair_run_queue_mut()
            } else if is_critical {
                self.critical_deadline_queue_mut()
            } else {
                self.deadline_queue_mut()
            };

            pin_run_queue(queue).erase_raw(thread);

            if is_fair {
                self.variable_to_monotonic_in_place(&mut (*state_ptr).start_time);
                self.variable_to_monotonic_in_place(&mut (*state_ptr).finish_time);
            }
        }
    }

    /// Removes the thread at the head of the first eligible run queue. If there is
    /// an eligible deadline thread, it takes precedence over available fair
    /// threads. If there is no eligible work, returns `EvaluateResult::steal_work()`
    /// to indicate that the caller should attempt to steal work from other busy CPUs
    /// or fall back to this scheduler's idle thread.
    ///
    /// In all cases where a thread is returned, the thread will not be locked, and
    /// will not be a member of any current run queue. One of the following *must*
    /// happen to the thread after this:
    ///
    /// 1) The thread is added back to one of these scheduler's run queues (this
    ///    is common during a PI interaction involving the thread).
    /// 2) The thread is flagged as `QueueDisposition::Associated` in its
    ///    scheduler-owned variables, before becoming the active thread in its
    ///    scheduler (after dropping the scheduler lock and re-obtaining the
    ///    thread's lock exclusively). This happens in `reschedule_common_helper`
    ///    when `evaluate_next_thread` chooses a new thread to run.
    /// 3) The thread is flagged as `QueueDisposition::Stolen` after being removed
    ///    from another scheduler's run queue, but before being locked exclusively
    ///    and re-inserted into its new scheduler's run queue.
    ///
    /// Note that these rules apply to *all* the `dequeue_*` methods.
    ///
    /// # Safety
    /// The caller must hold `queue_lock_`.
    unsafe fn dequeue_thread(&self, now: SchedTime) -> EvaluateResult {
        // SAFETY: `queue_lock_` is held by the caller.
        unsafe {
            // During a relief cool-down, fair threads run ahead of deadline threads until they
            // have had their share of the window. See `fair_relief_owed`.
            if self.fair_relief_selects_fair(now) {
                core::hint::cold_path();
                // Count the selection only when it displaces deadline work. Without an eligible
                // deadline thread, the fair thread would have been selected anyway.
                if self.is_deadline_thread_eligible(now) {
                    COUNTER_FAIR_STARVATION_RELIEF_PICKS.add(1);
                }
                let res = self.dequeue_fair_thread(now);
                return EvaluateResult::selected(res);
            }

            if self.is_deadline_thread_eligible(now) {
                let res = self.dequeue_deadline_thread(now);
                return EvaluateResult::selected(res);
            }

            let fair_queue = self.fair_run_queue();
            if !(*fair_queue).is_empty() {
                let res = self.dequeue_fair_thread(now);
                return EvaluateResult::selected(res);
            }

            EvaluateResult::steal_work()
        }
    }

    /// Returns `true` if this CPU's idle/power thread has pending power work that
    /// requires scheduling the idle/power thread instead of eligible work.
    ///
    /// # Safety
    /// `self` must be a valid `Scheduler` whose `this_cpu` field has been
    /// initialized by `PerCpu::init` (`< PerCpu::processor_count()`).
    #[inline]
    unsafe fn has_pending_power_work(&self) -> bool {
        // SAFETY: The caller guarantees `self`'s `this_cpu` has been initialized by
        // `PerCpu::init`, which sets it to a CPU number `< PerCpu::processor_count()`.
        let pending_work =
            unsafe { PerCpu::get(self.this_cpu()) }.idle_power_thread.pending_power_work();
        if pending_work.is_pending() {
            core::hint::cold_path();
            // If the idle power thread is in the (offline, offline) state, CPU hot
            // plugging attempted to block before restoring the idle power thread.
            debug_assert!(
                pending_work.current() != IdlePowerThreadState::Offline
                    || pending_work.target() != IdlePowerThreadState::Offline
            );
            return true;
        }
        false
    }

    /// Evaluates the schedule and returns the thread that should execute.
    ///
    /// # Safety
    /// `self` must have an initialized `this_cpu` (`< PerCpu::processor_count()`),
    /// `current_thread` must point to a valid `Thread`, and the caller must hold
    /// both `queue_lock_` and `current_thread`'s lock exclusively.
    unsafe fn evaluate_next_thread(
        &self,
        now: SchedTime,
        current_thread: *mut Thread,
        current_is_migrating: bool,
    ) -> EvaluateResult {
        let _trace = local_ktrace_begin_scope!(DETAILED, "find_thread");

        // SAFETY: `self`'s `this_cpu` is initialized by `PerCpu::init` (so
        // `(self.this_cpu() as usize) < PerCpu::processor_count()`), `current_thread` is valid,
        // and both `queue_lock_` and `current_thread`'s lock are held exclusively by the caller.
        // We use `state_ptr` rather than holding `&SchedulerState` across `update_activation` and
        // `queue_thread`, both of which mutate `current_thread`'s `SchedulerState`.
        unsafe {
            // First things first. If we have pending power work, we choose the idle-power thread.
            if self.has_pending_power_work() {
                let idle_power_thread = PerCpu::get(self.this_cpu()).idle_power_thread.thread_ptr();
                return EvaluateResult::selected(DequeueResult::from_thread(idle_power_thread));
            }

            let state_ptr = Thread::scheduler_state_raw(current_thread);
            let is_idle = Thread::is_idle_ptr(current_thread);
            let is_runnable = (*state_ptr).state == ThreadState::Ready;
            let is_deadline = (*state_ptr).effective_profile.is_deadline();

            if is_runnable && !is_idle && !current_is_migrating {
                // Start a new activation, if necessary, before comparing with other threads.
                self.update_activation(current_thread, now);

                // Determine eligibility after updating the activation period.
                let is_eligible = (*state_ptr).start_time <= now;

                if is_deadline && !is_eligible {
                    // Ineligible deadline threads must wait until they become eligible again.
                    return self.dequeue_thread(now);
                }

                // During a relief cool-down, fair threads run ahead of deadline threads until
                // they have had their share of the window. See `fair_relief_owed`.
                let relief_owed = self.fair_relief_owed(now).raw_value() > 0;
                if relief_owed && is_deadline && !(*self.fair_run_queue()).is_empty() {
                    core::hint::cold_path();
                    COUNTER_FAIR_STARVATION_RELIEF_PICKS.add(1);
                    let res = self.dequeue_fair_thread(now);
                    return EvaluateResult::selected(res);
                }

                // A fair thread that is using the relief share is not preempted by deadline work.
                let fair_relief_running = relief_owed && !is_deadline;
                if !fair_relief_running && self.is_deadline_thread_eligible(now) {
                    if is_deadline {
                        // The current thread is deadline and eligible. Select the eligible
                        // thread with the earliest finish time, which may still be the current
                        // thread.
                        let earlier_thread_result =
                            self.dequeue_earlier_deadline_thread(now, current_thread);
                        if !earlier_thread_result.thread.is_null() {
                            return EvaluateResult::selected(earlier_thread_result);
                        }

                        // The current thread is eligible and has the earliest finish time.
                        return EvaluateResult::selected(DequeueResult::from_thread(
                            current_thread,
                        ));
                    }

                    // The current thread is fair. An eligible deadline thread should preempt
                    // the current thread.
                    let res = self.dequeue_deadline_thread(now);
                    return EvaluateResult::selected(res);
                }

                if !is_deadline {
                    if is_eligible {
                        if self.is_fair_thread_eligible(now) {
                            // Select the eligible fair thread with the earliest finish time,
                            // which may still be the current thread.
                            let finish_time = (*state_ptr).finish_time;
                            let earlier_thread_result =
                                self.dequeue_earlier_fair_thread(now, finish_time);
                            if !earlier_thread_result.thread.is_null() {
                                return EvaluateResult::selected(earlier_thread_result);
                            }
                        }

                        // The current fair thread has the earliest eligible finish time.
                        return EvaluateResult::selected(DequeueResult::from_thread(
                            current_thread,
                        ));
                    }

                    if self.is_fair_thread_eligible(now) {
                        // Select an eligible fair thread.
                        let res = self.dequeue_fair_thread(now);
                        return EvaluateResult::selected(res);
                    }

                    // No fair threads are currently eligible. Temporarily add the current
                    // thread to the run queue, before snapping the variable timeline to the
                    // earliest eligible time, to simplify selection in the updated timeline.
                    // Use Placement::Adjustment to avoid emitting inconsistent trace events.
                    self.queue_thread(current_thread, Placement::Adjustment, now);

                    // Snap the variable timeline to the earliest eligible time and select the
                    // thread with the earliest eligible finish time.
                    let next_thread = self.dequeue_fair_thread(now);
                    debug_assert!(!next_thread.thread.is_null());

                    // If the current thread is not selected to run again, it must be removed
                    // from the run queue to avoid being stolen during lock juggling. It will
                    // be returned to the run queue after the lock juggling is completed and
                    // before switching to the next thread.
                    if next_thread.thread != current_thread {
                        self.erase_from_queue(current_thread);
                    }

                    return EvaluateResult::selected(next_thread);
                }

                // The current deadline thread has remaining time and no eligible contender.
                debug_assert!(is_deadline);
                debug_assert!(is_eligible);
                return EvaluateResult::selected(DequeueResult::from_thread(current_thread));
            }

            // The thread is either no longer runnable, migrating, or the idle thread.
            self.dequeue_thread(now)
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
        let ep = &state.effective_profile;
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

    /// Returns the time that the next deadline task will become eligible or infinite
    /// if there are no ready deadline tasks.
    ///
    /// # Safety
    /// The caller must hold the scheduler's `queue_lock_`, which guards the
    /// deadline run queues and the queued threads' `SchedulerState`.
    unsafe fn get_next_eligible_time(&self) -> SchedTime {
        // SAFETY: `queue_lock_` is held.
        let critical_deadline_queue = unsafe { &*self.critical_deadline_queue() };
        // SAFETY: `queue_lock_` is held.
        let deadline_queue = unsafe { &*self.deadline_queue() };

        let get_eligible_time = |queue: &RunQueue| {
            queue.front().map_or(SchedTime::from_raw(ZX_TIME_INFINITE), |front| {
                // SAFETY: `front` is in `queue` and `queue_lock_` is held, so its
                // `SchedulerState` is valid for shared access (see the locking note on
                // `SchedulerState`).
                unsafe { (*Thread::scheduler_state_raw(front)).start_time }
            })
        };

        core::cmp::min(
            get_eligible_time(critical_deadline_queue),
            get_eligible_time(deadline_queue),
        )
    }

    /// Returns the completion time clamped to the start of the earliest deadline
    /// thread that will become eligible in that time frame.
    ///
    /// # Safety
    /// The caller must hold the scheduler's `queue_lock_`.
    unsafe fn clamp_to_deadline(&self, completion_time: SchedTime) -> SchedTime {
        // SAFETY: Forwarded from the caller.
        core::cmp::min(completion_time, unsafe { self.get_next_eligible_time() })
    }

    /// Returns the eligible deadline thread in the run queue with a finish time
    /// earlier than the given reference thread's finish time and criticality, or
    /// null if one does not exist.
    ///
    /// See the note in `find_earliest_eligible_thread` for lifecycle rules for the
    /// returned pointer (if any).
    ///
    /// # Safety
    /// `reference_thread` must be valid, and the caller must hold the scheduler's
    /// `queue_lock_` and at least shared access to `reference_thread`'s lock,
    /// which guard the deadline run queues and the reference thread's
    /// `SchedulerState`, respectively.
    unsafe fn find_earlier_deadline_thread(
        &self,
        eligible_time: SchedTime,
        reference_thread: *const Thread,
    ) -> *mut Thread {
        // The following logic governs how the scheduler finds an earlier deadline
        // thread than the reference thread based on system load:
        //
        // 1. **Scenario A: Feasible Total Demand.** When the combined demand of both
        //    critical and general queues is within CPU capacity:
        //    a. If both queues contain eligible tasks, the scheduler selects the task
        //       with the earliest eligible deadline, regardless of which queue it
        //       resides in.
        //    b. If only one queue has eligible tasks, the earliest eligible deadline
        //       task from that queue is selected.
        // 2. **Scenario B: Infeasible Total Demand (Oversubscription).** When total
        //    demand exceeds capacity, the system prioritizes the critical tier:
        //    a. If the critical deadline queue has eligible tasks, the scheduler
        //       selects the earliest eligible deadline task from this queue
        //       exclusively.
        //    b. The general deadline queue is only serviced if the critical deadline
        //       queue is empty or only has ineligible tasks.
        //
        // If the CPU is oversubscribed, an eligible critical deadline thread takes
        // precedence over any eligible general deadline thread, including the
        // reference thread. Otherwise, the scheduler selects the eligible deadline
        // thread with the earliest deadline, regardless of which type, including the
        // reference thread.
        // SAFETY: `queue_lock_` is held.
        let critical_deadline_queue = unsafe { self.critical_deadline_queue() };
        // SAFETY: `queue_lock_` is held.
        let deadline_queue = unsafe { self.deadline_queue() };

        // SAFETY: `queue_lock_` is held, keeping the run queue and its threads valid.
        let critical_thread = unsafe {
            self.find_earliest_eligible_thread(&*critical_deadline_queue, eligible_time, accept_all)
        };

        // SAFETY: `self` is valid and `queue_lock_` is held, which guards the power
        // level control state.
        let normalized_utilization = unsafe { self.normalized_utilization() };
        let is_oversubscribed = normalized_utilization > K_CPU_UTILIZATION_LIMIT;

        let eligible_thread = if is_oversubscribed && !critical_thread.is_null() {
            critical_thread
        } else {
            // SAFETY: `queue_lock_` is held, keeping the run queue and its threads valid.
            let normal_thread = unsafe {
                self.find_earliest_eligible_thread(&*deadline_queue, eligible_time, accept_all)
            };
            // SAFETY: Both threads are either null or in this scheduler's run queues,
            // which `queue_lock_` guards.
            unsafe { self.earliest_deadline_thread(critical_thread, normal_thread) }
        };

        let mut selected_thread = core::ptr::null_mut();
        if !eligible_thread.is_null() {
            // `eligible_thread` is in a run queue guarded by `queue_lock_`, but its own lock is not
            // held, so its `SchedulerState` is only read through the raw pointer, one field place at
            // a time, without forming a reference to the whole struct.
            // SAFETY: `eligible_thread` is valid; `scheduler_state_raw` only projects the field.
            let eligible_state: *const SchedulerState =
                unsafe { Thread::scheduler_state_raw(eligible_thread) };
            // SAFETY: `reference_thread` is valid and its lock is held at least shared.
            let ref_state = unsafe { &*Thread::scheduler_state_raw(reference_thread) };

            // SAFETY: `queue_lock_` is held and `eligible_thread` is in a run queue it guards, so
            // the queue-guarded fields read through `eligible_state` here and below are not
            // concurrently written. Neither is its `effective_profile.critical`: while the thread
            // is in a run queue, its effective profile is only recomputed with `queue_lock_` held
            // as well as the thread's lock.
            let eligible_is_critical = unsafe { (*eligible_state).effective_profile.critical };
            let reference_is_critical = ref_state.effective_profile.critical;

            if is_oversubscribed {
                if eligible_is_critical && !reference_is_critical {
                    selected_thread = eligible_thread;
                } else if !eligible_is_critical && reference_is_critical {
                    selected_thread = core::ptr::null_mut();
                } else if unsafe { (*eligible_state).finish_time } < ref_state.finish_time {
                    selected_thread = eligible_thread;
                }
            } else if unsafe { (*eligible_state).finish_time } < ref_state.finish_time {
                selected_thread = eligible_thread;
            }

            let contender = ktrace::intern_string!("contender");
            let active = ktrace::intern_string!("active");
            let critical_state = match (eligible_is_critical, reference_is_critical) {
                (true, true) => ktrace::intern_string!("both"),
                (true, false) => contender,
                (false, true) => active,
                (false, false) => ktrace::intern_string!("none"),
            };
            let selected_str = if !selected_thread.is_null() { contender } else { active };

            // SAFETY: Both threads are valid for the duration of this call, as above.
            local_ktrace_instant!(
                QUEUE,
                "find_earlier_deadline",
                "is_oversubscribed" => is_oversubscribed,
                "contender_name" => unsafe { thread_name(eligible_thread) }.as_str(),
                "contender_tid" => unsafe { Thread::tid_ptr(eligible_thread) },
                "contender_finish_delta_ns" => unsafe { (*eligible_state).finish_time } - eligible_time,
                "contender_start_delta_ns" => eligible_time - unsafe { (*eligible_state).start_time },
                "contender_remaining_slice_ns" => unsafe {
                    (*eligible_state).time_slice_ns - (*eligible_state).time_slice_used_ns
                },
                "contender_capacity_ns" => unsafe { (*eligible_state).time_slice_ns },
                "active_name" => unsafe { thread_name(reference_thread) }.as_str(),
                "active_tid" => unsafe { Thread::tid_ptr(reference_thread) },
                "active_finish_delta_ns" => ref_state.finish_time - eligible_time,
                "active_start_delta_ns" => eligible_time - ref_state.start_time,
                "active_remaining_slice_ns" => ref_state.remaining_time_slice_ns(),
                "active_capacity_ns" => ref_state.time_slice_ns,
                "critical_state" => critical_state,
                "selected" => selected_str,
            );
        }

        selected_thread
    }

    /// Returns the thread with the earliest finish time. Either or both threads
    /// may be null. If there is a tie between `primary` and `secondary`, `primary`
    /// is returned.
    ///
    /// # Safety
    /// Each non-null thread must be in one of this scheduler's run queues, and the
    /// caller must hold the scheduler's `queue_lock_`, which guards the
    /// queue-guarded fields of the queued threads' `SchedulerState`.
    unsafe fn earliest_deadline_thread(
        &self,
        primary: *mut Thread,
        secondary: *mut Thread,
    ) -> *mut Thread {
        if primary.is_null() {
            return secondary;
        }
        if secondary.is_null() {
            return primary;
        }
        // SAFETY: Both threads are valid and `queue_lock_` is held.
        unsafe {
            self.assert_in_scheduler(primary);
            self.assert_in_scheduler(secondary);
        }
        // SAFETY: Both threads are in this scheduler's run queues, so `finish_time` is guarded by
        // the held `queue_lock_`; it is read through the raw pointers without forming a reference
        // to either whole `SchedulerState`, whose thread-locked fields may be written concurrently.
        let (primary_finish_time, secondary_finish_time) = unsafe {
            (
                (*Thread::scheduler_state_raw(primary)).finish_time,
                (*Thread::scheduler_state_raw(secondary)).finish_time,
            )
        };
        if primary_finish_time <= secondary_finish_time { primary } else { secondary }
    }

    /// Returns the completion time clamped to the start of the earliest deadline
    /// thread that will become eligible in that time frame and also has an earlier
    /// finish time than the given reference thread, accounting for criticality.
    ///
    /// # Safety
    /// `reference_thread` must be valid, and the caller must hold the scheduler's
    /// `queue_lock_` and at least shared access to `reference_thread`'s lock.
    unsafe fn clamp_to_earlier_deadline(
        &self,
        completion_time: SchedTime,
        reference_thread: *const Thread,
    ) -> SchedTime {
        // SAFETY: Forwarded from the caller.
        let thread =
            unsafe { self.find_earlier_deadline_thread(completion_time, reference_thread) };
        if !thread.is_null() {
            // SAFETY: `thread` is a valid pointer to a thread in one of this scheduler's run
            // queues, and `queue_lock_` is held (satisfying `assert_in_scheduler` and guarding
            // `start_time`); `start_time` is read through the raw pointer without forming a
            // reference to the whole `SchedulerState`.
            let start_time = unsafe {
                self.assert_in_scheduler(thread);
                (*Thread::scheduler_state_raw(thread)).start_time
            };
            core::cmp::min(completion_time, start_time)
        } else {
            completion_time
        }
    }

    /// Updates the timeslice of the thread based on the current run queue state.
    /// Returns the absolute deadline for the next time slice, which may be earlier
    /// than the completion of the time slice if other threads could preempt the
    /// given thread before the time slice is exhausted.
    ///
    /// # Safety
    /// `thread` must be valid, and the caller must hold both the scheduler's
    /// `queue_lock_` and `thread`'s lock exclusively, which together guard the
    /// `SchedulerState` fields read and written here.
    unsafe fn next_thread_timeslice(&self, thread: *mut Thread, now: SchedTime) -> SchedTime {
        let trace = local_ktrace_begin_scope!(DETAILED, "next_timeslice");
        // SAFETY: `thread` is valid.
        let state_ptr = unsafe { Thread::scheduler_state_raw(thread) };
        // SAFETY: `thread`'s lock is held exclusively, so its effective profile is stable.
        let is_fair = unsafe { (*state_ptr).effective_profile.is_fair() };

        if is_fair {
            // Calculate the time slice before writing it back, as `calculate_timeslice`
            // borrows the thread's state itself.
            // SAFETY: Forwarded from the caller.
            let time_slice_ns = unsafe { self.calculate_timeslice(thread) };
            // SAFETY: `thread`'s lock and `queue_lock_` are held exclusively and no
            // reference to its `SchedulerState` is live.
            unsafe { (*state_ptr).time_slice_ns = time_slice_ns };
        }

        // SAFETY: As above, no other reference to the `SchedulerState` is live and the
        // locks held prevent concurrent writes for the remainder of this function.
        let state = unsafe { &*state_ptr };

        // Calculate the deadline when the remaining time slice is completed. The
        // time slice is maintained by the deadline queuing logic, no need to update
        // it here. The target preemption time is based on the time slice scaled by
        // the performance of the CPU and clamped to the deadline. This increases
        // capacity on slower processors, however, bandwidth isolation is preserved
        // because CPU selection attempts to keep scaled total capacity below one.
        let remaining = state.remaining_time_slice_ns();
        let scaled_time_slice_ns = if state.effective_profile.is_deadline() {
            // SAFETY: `queue_lock_` is held.
            unsafe { self.scale_up(remaining) }
        } else {
            remaining
        };

        let target_preemption_time_ns =
            core::cmp::min(now + scaled_time_slice_ns, state.finish_time);

        ktrace::end_scope!(
            trace,
            "scaled time slice" => scaled_time_slice_ns,
            "target preemption time" => target_preemption_time_ns,
        );

        target_preemption_time_ns
    }

    /// Returns the segment type inferred from whether the thread is an idle
    /// thread or not.
    #[inline]
    fn to_cpu_stats_segment_type(is_idle: bool) -> CpuStatsSegmentType {
        if is_idle { CpuStatsSegmentType::Idle } else { CpuStatsSegmentType::Busy }
    }

    /// Returns true if the thread owning `state` needs to be migrated from this
    /// CPU to another.
    ///
    /// # Safety
    /// The caller must ensure that:
    /// - `state` is the `SchedulerState` of a valid, initialized `Thread`.
    /// - An active `ChainLockTransaction` holds that thread's lock
    ///   (`TA_REQ(chainlock_transaction_token, thread->get_lock())`).
    #[inline]
    unsafe fn needs_migration_local(&self, state: *const SchedulerState) -> bool {
        // SAFETY: `state` belongs to a thread locked by the caller.
        let state = unsafe { &*state };

        // Threads that are not ready should not be migrated. Check this first to
        // avoid touching the shared active mask on the common blocking path.
        if state.state != ThreadState::Ready {
            return false;
        }

        // If we have no active CPUs, then we cannot migrate this thread, so return false.
        let active_mask = peek_active_mask();
        if active_mask == 0 {
            return false;
        }

        // We need to migrate if the set of CPUs this thread can run on does not
        // include the current CPU.
        let current_cpu_mask = cpu_num_to_mask(self.this_cpu());
        (state.get_effective_cpu_mask(active_mask) & current_cpu_mask) == 0
    }

    /// Returns true if the thread owning `state`, whose time slice is expiring on this CPU,
    /// should be migrated because it is CPU-bound on a saturated CPU and a CPU with a higher
    /// maximum processing rate can accommodate it. On success, marks the thread so that CPU
    /// selection treats its demand as exceeding this CPU's maximum rate (see
    /// `ThreadDemand::get`).
    ///
    /// Only fair threads are considered: deadline threads declare their demand and are placed
    /// by it. A thread is CPU-bound when it exhausts its time slice without blocking, which is
    /// what `timeslice_expired` indicates for a thread that is still ready. This CPU is
    /// saturated when its total demand is within a small margin of its maximum processing
    /// rate; the estimate of a thread that saturates a CPU cannot exceed what the CPU supplied,
    /// so the estimate alone cannot show that the thread wants more.
    ///
    /// Each thread is evaluated at most once per `DEMAND_MIGRATION_EVAL_INTERVAL` to bound
    /// re-placement churn, and only on systems with more than one power domain.
    ///
    /// # Safety
    /// The caller must ensure that:
    /// - `state` is the `SchedulerState` of a valid, non-idle `Thread` that is active on this
    ///   scheduler.
    /// - Both this scheduler's `queue_lock_` and that thread's lock are held exclusively.
    unsafe fn should_migrate_for_demand(
        &self,
        state: *mut SchedulerState,
        now: SchedTime,
        timeslice_expired: bool,
    ) -> bool {
        if !timeslice_expired || !variable_demand_migration_enabled() {
            return false;
        }
        // SAFETY: `state` belongs to a thread locked exclusively by the caller, and
        // `queue_lock_` is held.
        unsafe {
            if (*state).state != ThreadState::Ready || !(*state).effective_profile.is_fair() {
                return false;
            }
            if now < (*state).demand_migration_next_eval_time {
                return false;
            }
            // Whether or not a target is found, wait before evaluating this thread again. Add
            // jitter so threads that started together do not keep racing for the same CPU.
            let jitter_ms = (now.raw_value() / 1_000_000 + (*self.state.get()).this_cpu as i64)
                % DEMAND_MIGRATION_EVAL_JITTER_MS;
            (*state).demand_migration_next_eval_time =
                now + DEMAND_MIGRATION_EVAL_INTERVAL + sched_ms(jitter_ms);
        }

        // SAFETY: `queue_lock_` is held by the caller.
        if unsafe { (*self.tail_ptr()).power_state.power_domain_set().count() } <= 1 {
            return false;
        }

        // Is this CPU saturated even at its maximum processing rate? Compare the total demand
        // (which includes this thread) with the maximum rate rather than the current rate: a CPU
        // below its maximum rate can still be ramped by power level control, and moving the
        // thread off it before that happens only shuffles saturation around the system.
        // SAFETY: `queue_lock_` is held by the caller.
        let (this_cpu, rate, max_rate, total_demand) = unsafe {
            let sched_state = self.state.get();
            (
                (*sched_state).this_cpu,
                (*sched_state).power_level_control.processing_rate,
                SchedProcessingRate::from_raw((*sched_state).exported_max_processing_rate.load()),
                // Unclamped demand, as `CandidatePlacement::evaluate` reads it: the clamped
                // exports include `processing_rate_limit_min`, which a boost raises to the
                // maximum rate and would make idle CPUs look saturated.
                SchedUtilization::from_raw((*sched_state).exported_deadline_utilization.load())
                    + SchedUtilization::from_raw((*sched_state).exported_fair_utilization.load()),
            )
        };
        let saturation_threshold = SchedUtilization::from_raw(
            max_rate.raw_value()
                - (max_rate.raw_value() >> DEMAND_MIGRATION_SATURATION_MARGIN_SHIFT),
        );
        if total_demand < saturation_threshold {
            return false;
        }

        // The thread's placement demand will be just above this CPU's maximum rate (see
        // `ThreadDemand::get`). Look for another permitted CPU with a higher maximum rate that
        // can accommodate that demand right now, so that the migration is not a no-op. Skip
        // CPUs whose demand already meets their current rate: they are saturated at their
        // current power level, and stacking more work on them before they ramp would only move
        // the problem. CPU selection makes the final choice; this is only a filter.
        // SAFETY: `state` belongs to a thread locked by the caller.
        let mut candidates = unsafe { (*state).get_effective_cpu_mask(peek_active_mask()) }
            & !cpu_num_to_mask(this_cpu);
        let placement_demand =
            SchedUtilization::from_raw(max_rate.raw_value()) + DEMAND_MIGRATION_EPSILON;
        let mut target: Option<CpuNum> = None;
        while candidates != 0 {
            let cpu = remove_cpu_from_mask(&mut candidates);
            // SAFETY: `cpu` is a valid CPU number from the active mask, and the `exported_*`
            // fields are atomic shadow values safe for lock-free cross-CPU reads.
            let (candidate_rate, candidate_max_rate, candidate_demand) = unsafe {
                let candidate_state = (*scheduler_get(cpu)).state.get();
                (
                    SchedProcessingRate::from_raw(
                        (*candidate_state).exported_processing_rate.load(),
                    ),
                    SchedProcessingRate::from_raw(
                        (*candidate_state).exported_max_processing_rate.load(),
                    ),
                    SchedUtilization::from_raw(
                        (*candidate_state).exported_deadline_utilization.load(),
                    ) + SchedUtilization::from_raw(
                        (*candidate_state).exported_fair_utilization.load(),
                    ),
                )
            };
            if candidate_max_rate > max_rate
                && candidate_demand < SchedUtilization::from_raw(candidate_rate.raw_value())
                && candidate_demand + placement_demand
                    <= SchedUtilization::from_raw(candidate_max_rate.raw_value())
            {
                target = Some(cpu);
                break;
            }
        }

        ktrace::instant!(
            "kernel:sched-demand",
            "Thread:DemandMigration",
            "cpu" => this_cpu,
            "rate" => Self::round_1000(SchedUtilization::from_raw(rate.raw_value())),
            "max_rate" => Self::round_1000(SchedUtilization::from_raw(max_rate.raw_value())),
            "total_demand" => Self::round_1000(total_demand),
            "target_found" => target.is_some(),
            "target" => target.unwrap_or(INVALID_CPU),
        );

        if let Some(target_cpu) = target {
            // SAFETY: `state` belongs to a thread locked exclusively by the caller.
            unsafe {
                (*state).demand_migration_pending = true;
                (*state).demand_migration_target = target_cpu as u8;
            }
        }
        target.is_some()
    }

    /// Returns true if the thread owning `state` has a time slice that is
    /// adjustable under changes to the fair scheduler demand on the CPU.
    ///
    /// # Safety
    /// The caller must ensure `state` is the `SchedulerState` of a valid,
    /// initialized `Thread` whose lock is held at least shared
    /// (`TA_REQ_SHARED(thread->get_lock())`), and `is_idle` reflects that thread.
    #[inline]
    unsafe fn is_thread_adjustable(state: *const SchedulerState, is_idle: bool) -> bool {
        // Checking the thread state avoids unnecessary adjustments on a thread that
        // is no longer competing.
        // SAFETY: `state` belongs to a thread locked by the caller.
        let state = unsafe { &*state };
        !is_idle && state.effective_profile.is_fair() && state.state == ThreadState::Ready
    }

    /// Removes the thread from this CPU's scheduler and updates the current CPU
    /// id. The thread must not be in the run queue.
    ///
    /// # Safety
    /// The caller must ensure that:
    /// - `thread` points to a valid, initialized `Thread` structure.
    /// - Both the scheduler's `queue_lock_` and `thread`'s lock are held exclusively.
    unsafe fn remove_thread_locked(&self, now: SchedTime, thread: *mut Thread) {
        // SAFETY: `thread` is valid and `queue_lock_` is held.
        unsafe { self.remove(now, thread, INVALID_CPU) };
        // SAFETY: `thread` is valid and its lock is held exclusively by the caller.
        unsafe {
            (*Thread::scheduler_state_raw(thread)).curr_cpu = INVALID_CPU;
        }
    }

    /// Returns a delta value to additively update a predictor. Compares the given
    /// sample to the current value of the predictor and returns a delta such that
    /// the predictor either exponentially peaks or decays toward the sample. The
    /// rate of decay depends on the alpha parameter, while the rate of peaking
    /// depends on the beta parameter. The predictor is not permitted to become
    /// negative.
    ///
    /// A single-rate exponential moving average is updated as follows:
    ///
    ///   Sn = Sn-1 + a * (Yn - Sn-1)
    ///
    /// This function updates the exponential moving average using potentially
    /// different rates for peak and decay:
    ///
    ///   D  = Yn - Sn-1
    ///        [ Sn-1 + a * w * D  if D < 0
    ///   Sn = [
    ///        [ Sn-1 + b * D      if D >= 0
    ///
    /// When `weighted_decay` is set, the decay rate is additionally scaled by `w`, the fraction
    /// of the default fair period the sample spans (floored at 1/16 and capped at 1). A sample
    /// is closed whenever the thread blocks, so without this a thread alternating brief runs
    /// and blocks (e.g. one leg of an IPC round trip per sample) decays its estimate at the full
    /// rate many times per period and loses it almost entirely before its next long run,
    /// even though it may be busy for most of that period. Weighting by sample length makes a
    /// brief sample count for what it is: a small amount of evidence.
    fn peak_decay_delta(
        value: SchedDuration,
        sample: SchedDuration,
        weighted_decay: bool,
    ) -> SchedDuration {
        let delta = sample - value;
        let scaled_delta = if delta >= 0 {
            SchedDuration::from(K_EXPECTED_RUNTIME_BETA * delta)
        } else if weighted_decay {
            let min_sample = SchedDuration::from_raw(
                K_DEFAULT_FAIR_PERIOD.raw_value() >> K_EXPECTED_RUNTIME_MIN_DECAY_WEIGHT_SHIFT,
            );
            let clamped_sample =
                core::cmp::min(core::cmp::max(sample, min_sample), K_DEFAULT_FAIR_PERIOD);
            // `weight` is in [1/16, 1] as a fixed point fraction. Fold alpha into the weight
            // in fixed point so the product is rounded to nanoseconds only once.
            let weight = SchedUtilization::from(K_RECIPROCAL_DEFAULT_FAIR_PERIOD * clamped_sample);
            let weighted_alpha = FastFixed::<i64, 33>::from(K_EXPECTED_RUNTIME_ALPHA * weight);
            SchedDuration::from(weighted_alpha * delta)
        } else {
            SchedDuration::from(K_EXPECTED_RUNTIME_ALPHA * delta)
        };
        core::cmp::max(scaled_delta, -value)
    }

    /// Banks `runtime_ns` of the thread owning `state`, scaled by the relative performance of
    /// this CPU so that runtime at different performance levels is comparable in the estimate.
    /// The relative performance scale is in the range (0.0, 1.0], so the banked runtime is at
    /// most the monotonic runtime.
    ///
    /// # Safety
    /// `state` must belong to a thread whose lock is held exclusively, and `queue_lock_` must
    /// be held.
    unsafe fn bank_runtime(&self, state: *mut SchedulerState, runtime_ns: SchedDuration) {
        // SAFETY: `queue_lock_` is held, as `scale_down` requires, and `state` is locked.
        unsafe {
            let adjusted_runtime_ns = self.scale_down(runtime_ns);
            (*state).banked_runtime_ns += adjusted_runtime_ns;
        }
    }

    /// Folds the banked runtime of the thread owning `state` into its expected runtime estimate
    /// and adjusts this CPU's total by the same amount if the thread is still active here.
    /// `closed_by_block` records why the sample closed, for tracing.
    ///
    /// # Safety
    /// `state` and `queue_state` must belong to a thread whose lock is held exclusively, and
    /// `queue_lock_` must be held.
    unsafe fn fold_expected_runtime(
        &self,
        state: *mut SchedulerState,
        queue_state: *const SchedulerQueueState,
        closed_by_block: bool,
    ) {
        let _trace = local_ktrace_begin_scope!(DETAILED, "update_expected_runtime");
        // SAFETY: `state` and `queue_state` are locked per the caller's contract.
        unsafe {
            let sample_ns = (*state).banked_runtime_ns;
            let delta_ns = Self::peak_decay_delta(
                (*state).expected_runtime_ns,
                sample_ns,
                fair_demand_weighted_decay_enabled(),
            );
            (*state).expected_runtime_ns += delta_ns;
            (*state).banked_runtime_ns = SchedDuration::from_raw(0);

            // Record the per-thread estimate alongside the per-CPU demand counters so the
            // estimator's behavior for an individual thread can be inspected in a trace. Only
            // fair threads contribute to variable demand; deadline threads carry their declared
            // demand instead.
            if (*state).effective_profile.is_fair() {
                let expected_runtime_ns = (*state).expected_runtime_ns;
                ktrace::instant!(
                    "kernel:sched-demand",
                    "Thread:Variable",
                    "expected_runtime_ns" => expected_runtime_ns,
                    "sample_ns" => sample_ns,
                    "closed_by_block" => closed_by_block,
                    "utilization" => Self::round_1000(SchedUtilization::from(
                        K_RECIPROCAL_DEFAULT_FAIR_PERIOD * expected_runtime_ns
                    )),
                );
            }

            // Adjust the aggregate value by the same amount. The adjustment is only necessary
            // when the thread is active on this CPU, and only fair threads contribute to the
            // variable demand total.
            if (*queue_state).active && (*state).effective_profile.is_fair() {
                self.update_total_expected_runtime(delta_ns);
            }
        }
    }

    /// Common logic for the reschedule API.
    ///
    /// # Safety
    /// The caller must ensure that:
    /// - `self` is the current CPU's `Scheduler` with interrupts disabled and
    ///   `queue_lock_` held (`TA_REQ(queue_lock_)`).
    /// - `current_thread` is the current CPU's active thread with its lock held
    ///   exclusively by the active `ChainLockTransaction` using the reserved
    ///   scheduler token (`TA_REQ(chainlock_transaction_token, current_thread->get_lock())`).
    unsafe fn reschedule_common_helper(
        &self,
        current_thread: *mut Thread,
        now: SchedTime,
        boot_ticks: zx_types::zx_instant_boot_ticks_t,
    ) -> RustRescheduleResult {
        // No spinlocks should be held as we come into a reschedule operation. Only
        // the current thread's lock and `queue_lock_` should be held.
        // We keep `current_state` as a raw pointer `*mut SchedulerState` so no `&mut`
        // reference spans helper calls that also access `current_thread`'s state.
        // SAFETY: `current_thread` is valid and locked by the caller, and `self`'s
        // `queue_lock_` is held.
        let (current_state, current_queue_state, curr_is_idle, current_cpu) = unsafe {
            (
                Thread::scheduler_state_raw(current_thread),
                Thread::scheduler_queue_state_raw(current_thread),
                Thread::is_idle_ptr(current_thread),
                self.this_cpu(),
            )
        };

        // When calling into reschedule, the current thread is only allowed to be in a
        // limited number of states, depending on where it came from.
        //
        // RUNNING   : Thread is the currently active thread on this CPU.
        // BLOCKED*  : Thread has been inserted into a wait queue and is in the
        //             process of de-activating.
        // SUSPENDED : Thread is in the process of suspending (but is not in any queue).
        // DEAD      : Thread is in the process of dying, this is its final reschedule.
        // SAFETY: `current_thread`'s lock and `self`'s `queue_lock_` are held.
        unsafe {
            self.assert_in_scheduler(current_thread);
            debug_assert_ne!((*current_state).state, ThreadState::Ready);
            if (*current_state).state == ThreadState::Running {
                debug_assert_eq!(
                    (*current_queue_state).disposition(),
                    QueueDisposition::Associated
                );
                (*current_state).state = ThreadState::Ready;
            }
        }

        // TODO(https://fxbug.dev/381899402): Find the root cause of small negative
        // values in the actual runtime calculation.
        // SAFETY: `current_thread`'s lock and `queue_lock_` are held.
        let (actual_runtime_ns, total_runtime_ns) = unsafe {
            let actual = core::cmp::max(
                now - (*current_state).last_started_running,
                SchedDuration::from_raw(0),
            );
            (*current_state).last_started_running = now;
            let total = now - self.start_of_current_time_slice_ns();
            (*current_state).runtime_ns += actual;
            (actual, total)
        };

        // CRITICAL: Maintain Coherency of Idle and Busy States
        //
        // Apply the following rule:
        //
        //   1. Initial Update: Always performed under the first lock acquisition to
        //      account for time elapsed since the last reschedule.
        //
        // See update_cpu_stats_segment for the full set of coherency rules.
        //
        // It is not yet known whether the CPU is transitioning to/from idle or the
        // processing rate is changing. Simply advance the CPU stats to reflect the
        // elapsed idle time or normalized busy time at the last known processing rate
        // since the last update.
        // SAFETY: `queue_lock_` is held.
        unsafe {
            self.update_cpu_stats_segment(
                now,
                Self::to_cpu_stats_segment_type(curr_is_idle),
                self.processing_rate(),
            )
        };

        // Update the energy consumption accumulators for the current task and
        // processor.
        // SAFETY: `current_thread`'s lock and `queue_lock_` are held.
        unsafe {
            self.update_estimated_energy_consumption(
                current_thread,
                now,
                boot_ticks,
                actual_runtime_ns,
            )
        };

        // Update the used time slice before evaluating the next task. Scale the
        // actual runtime of a deadline task by the relative performance of the CPU,
        // effectively increasing the capacity of the task in proportion to the
        // performance ratio. The remaining time slice may become negative due to
        // scheduler overhead.
        // SAFETY: `current_thread`'s lock and `queue_lock_` are held.
        let is_deadline = unsafe { (*current_state).effective_profile.is_deadline() };
        // SAFETY: `queue_lock_` is held and `current_thread` is the thread running on this CPU.
        unsafe {
            self.account_fair_starvation(
                now,
                current_thread,
                curr_is_idle,
                is_deadline,
                actual_runtime_ns,
            )
        };
        let scaled_runtime = if is_deadline {
            // SAFETY: `queue_lock_` is held.
            unsafe { self.scale_down(actual_runtime_ns) }
        } else {
            actual_runtime_ns
        };
        // SAFETY: `current_thread`'s lock is held exclusively.
        unsafe {
            (*current_state).time_slice_used_ns += scaled_runtime;
        }

        // Adjust the rate of the current thread when fair bandwidth demand changes.
        // SAFETY: `current_thread`'s lock and `queue_lock_` are held.
        if unsafe {
            Self::is_thread_adjustable(current_state, curr_is_idle)
                && self.weight_total() != self.scheduled_weight_total()
                && (*current_state).remaining_time_slice_ns().raw_value() > 0
                && (*current_state).finish_time.raw_value() > now.raw_value()
        } {
            let _trace_adjust_rate = local_ktrace_begin_scope!(
                DETAILED,
                "adjust_rate",
                "total runtime" => total_runtime_ns
            );
            // SAFETY: `current_thread`'s lock and `queue_lock_` are held.
            unsafe {
                self.set_scheduled_weight_total(self.weight_total());
                self.adjust_fair_bandwidth(current_thread, now);
                let target_preemption = (*current_state).remaining_time_slice_ns() + now;
                let target_preemption = core::cmp::max(target_preemption, now);
                let target_preemption =
                    core::cmp::min(target_preemption, (*current_state).finish_time);
                self.set_target_preemption_time_ns(target_preemption);
            }
        }

        // Use a small epsilon to avoid tripping the consistency check due to
        // rounding when scaling the time slice.
        let time_slice_epsilon = sched_ns(100);
        // SAFETY: `current_thread`'s lock is held exclusively.
        let timeslice_expired = unsafe {
            now.raw_value() >= (*current_state).finish_time.raw_value()
                || (*current_state).remaining_time_slice_ns().raw_value()
                    <= time_slice_epsilon.raw_value()
        };

        // Check the consistency of the target preemption time and the current time
        // slice.
        // SAFETY: `current_thread`'s lock and `queue_lock_` are held.
        unsafe {
            debug_assert!(
                now < self.target_preemption_time_ns() || timeslice_expired,
                "cpu={} capacity_ns={} deadline_ns={}\n\
                 finish_time                   ={:16}\n\
                 now                           ={:16}\n\
                 target_preemption_time_ns     ={:16}\n\
                 start_of_current_time_slice_ns={:16}\n\
                 total_runtime_ns              ={:16}\n\
                 actual_runtime_ns             ={:16}\n\
                 time_slice_ns                 ={:16}\n\
                 time_slice_used_ns            ={:16}\n\
                 remaining_time_slice_ns       ={:16}",
                current_cpu,
                if is_deadline {
                    (*current_state).effective_profile.deadline().capacity_ns.raw_value()
                } else {
                    0
                },
                if is_deadline {
                    (*current_state).effective_profile.deadline().deadline_ns.raw_value()
                } else {
                    0
                },
                (*current_state).finish_time.raw_value(),
                now.raw_value(),
                self.target_preemption_time_ns().raw_value(),
                self.start_of_current_time_slice_ns().raw_value(),
                total_runtime_ns.raw_value(),
                actual_runtime_ns.raw_value(),
                (*current_state).time_slice_ns.raw_value(),
                (*current_state).time_slice_used_ns.raw_value(),
                (*current_state).remaining_time_slice_ns().raw_value()
            );
        }

        // Bank the runtime of the current thread since the last reschedule (or PI update, which
        // also resets `last_started_running`) toward its expected runtime estimate, and fold the
        // banked runtime into the estimate when the thread's time slice has expired or it is
        // blocking. The time since the start of the slice is not used: it is not reset when the
        // current thread continues mid-slice and would be banked again at the next reschedule.
        // This happens before the migration and removal decisions below so that they, and
        // anything that reserves the thread's demand on its way out, see the estimate including
        // the slice that just ended.
        // SAFETY: `current_thread`'s lock and `queue_lock_` are held.
        let current_is_blocking =
            unsafe { !curr_is_idle && (*current_state).state != ThreadState::Ready };
        let mut folded = false;
        if !curr_is_idle {
            // SAFETY: `current_thread`'s lock and `queue_lock_` are held.
            unsafe {
                self.bank_runtime(current_state, actual_runtime_ns);
                if timeslice_expired || current_is_blocking {
                    self.fold_expected_runtime(
                        current_state,
                        current_queue_state,
                        current_is_blocking,
                    );
                    folded = true;
                }
            }
        }

        // If the current thread needs to be migrated, remove it for migration. A thread is
        // migrated when its affinity no longer permits this CPU, or when it is CPU-bound and this
        // CPU's capacity is saturated while a larger CPU could accommodate it.
        // SAFETY: `current_thread`'s lock and `queue_lock_` are held.
        let current_is_migrating = unsafe {
            self.needs_migration_local(current_state)
                || (!curr_is_idle
                    && self.should_migrate_for_demand(current_state, now, timeslice_expired))
        };
        if current_is_migrating {
            // A thread leaving for another CPU closes its sample as well.
            if !folded {
                // SAFETY: `current_thread`'s lock and `queue_lock_` are held.
                unsafe { self.fold_expected_runtime(current_state, current_queue_state, false) };
            }
            // SAFETY: `current_thread`'s lock and `queue_lock_` are held.
            unsafe { self.remove(now, current_thread, INVALID_CPU) };
        }

        // Select the next thread to run.
        //
        // WARNING: This method temporarily drops the queue lock during work stealing,
        // when there are no threads in the run queue and the current thread is no
        // longer in the running state. Do not split updates to different values
        // across this call that need to be coherently read from another CPU and
        // synchronized using the queue lock. Doing so creates an incomplete critical
        // section that can result in incoherent reads of the values updated in
        // different acquisitions of the queue lock.
        // SAFETY: `current_thread`'s lock and `queue_lock_` are held.
        let mut next_thread_result =
            unsafe { self.evaluate_next_thread(now, current_thread, current_is_migrating) };

        // Update the outgoing thread's runtime stats only when switching away from
        // it (before dropping `queue_lock_` for work stealing or lock juggling).
        // When `current_thread` continues running (either continuing its current
        // slice or starting a new slice without leaving the CPU), it never enters
        // the run queue and its runtime stats remain in `THREAD_RUNNING`.
        if !curr_is_idle && next_thread_result.thread != current_thread {
            // SAFETY: `current_thread` is valid and both `current_thread`'s lock and
            // `queue_lock_` are held.
            unsafe {
                Thread::update_runtime_stats_ptr(current_thread, (*current_state).state);
            }
        }

        if next_thread_result.status == EvaluateStatus::StealWork {
            // Release the queue lock while attempting to steal work, leaving IRQs
            // disabled. Latch our scale up factor to use while determining whether or
            // not we can steal a given thread before we drop our lock.
            // SAFETY: `queue_lock_` is held on entry; we latch `processing_rate` before
            // unlocking `queue_lock_`, assert the `ChainLockTransaction` is active while
            // stealing work, and re-acquire `queue_lock_` afterward.
            let stolen = unsafe {
                let rate = self.processing_rate();
                self.unlock_queue();
                let _ = ChainLockTransaction::assert_active();
                let stolen = self.steal_work(now, rate);
                self.lock_queue();
                stolen
            };

            if !stolen.thread.is_null() {
                next_thread_result = EvaluateResult::selected(stolen);
            } else {
                // SAFETY: `self`'s `this_cpu` is initialized by `PerCpu::init` for any active
                // `Scheduler`, so `(self.this_cpu() as usize) < PerCpu::processor_count()`.
                next_thread_result = EvaluateResult::selected(DequeueResult {
                    thread: unsafe { PerCpu::get(self.this_cpu()) }.idle_power_thread.thread_ptr(),
                    mono_start_time_ns: SchedTime::from_raw(0),
                    mono_finish_time_ns: SchedTime::from_raw(0),
                });
            }
        }

        debug_assert!(!next_thread_result.thread.is_null());
        // SAFETY: `current_thread`'s lock and `queue_lock_` are held.
        debug_assert!(!unsafe { (*current_queue_state).in_queue() });

        // Flush pending preemptions.
        // SAFETY: `current_thread` is valid and running on the current CPU with IRQs disabled.
        let ps = unsafe { &*Thread::preemption_state_ptr(current_thread) };
        let preempts_pending = ps.preempts_pending();
        super::mp::reschedule(preempts_pending, 0);
        ps.preempts_pending_clear();

        // If the `next_thread` is not the same as the current thread, we will need to
        // (briefly) drop the scheduler's queue lock in order to acquire the next
        // thread's lock exclusively. If we have selected the same thread as before,
        // we can skip this step.
        //
        // If we do need to acquire `next_thread`'s lock, we use the same chain lock
        // token that was used to acquire `current_thread`'s lock. We know this is safe
        // because:
        //
        // TODO(johngro): THIS IS NOT SAFE - FIX THIS COMMENT
        //
        // This turned out to not be safe after all. The deadlock potential below is
        // why we need to switch to the special "scheduler" token at the start of the
        // operation.
        //
        // While there cannot be any cycles in this individual operation (trivial to
        // show since there are two different locks here), deadlock is still possible.
        //
        // The flow is:
        // 1) T0 is running on CPU X, and is locked entering a reschedule operation.
        // 2) T1 is selected as the next thread to run, and is being locked
        //    exclusively (after dropping the scheduler's lock). At the same time:
        // 3) T2 is running on CPU Y, and is blocking on an OWQ which currently has T0
        //    as the owner. T1 has been selected as the new owner.
        // 4) T2 and the queue have been locked by the BAAO operation.
        // 5) T1 is the start of the new owner chain and is locked.
        // 6) The next step in the BAAO locking is to lock the old owner chain,
        //    starting from T0.
        //
        // So:
        // X has T0 and wants T1.
        // Y has T1 and wants T0.
        //
        // CPU Y is in a sequence which obeys the backoff protocol, so as long as its
        // token value > X's token value, Y will back off and we will be OK. If not,
        // however, we deadlock. The reschedule operation cannot backoff and drop
        // T0's lock, so it is stuck trying to get T1 from Y.
        //
        // TODO(johngro): END TODO
        //
        // 1) `current_thread` is currently running. Because of this, we know that it
        //    is the target node of its PI graph.
        // 2) `next_thread` is currently READY, which means it is also the target node
        //    of its PI graph.
        // 3) PI graphs always have exactly one target node.
        // 4) Therefore, current and next cannot be members of the same graph, and can
        //    both be acquired unconditionally.
        //
        // WARNING: This block temporarily drops the queue lock to acquire the next
        // thread's lock. Do not split updates to different values across this call
        // that need to be coherently read from another CPU and synchronized using the
        // queue lock. Doing so creates an incomplete critical section that can result
        // in incoherent reads of the values updated in different acquisitions of the
        // queue lock.
        let next_thread = next_thread_result.thread;
        if current_thread != next_thread {
            // The ChainLockTransaction we were in when we entered `reschedule_common` has
            // already been finalized. We need to restart it in order to obtain new
            // locks.
            // SAFETY: The caller entered `reschedule_common` with an active
            // `ChainLockTransaction` holding `current_thread`'s lock.
            let token = unsafe { ChainLockTransaction::assert_active() };
            ChainLockTransaction::active_ref(&token)
                .restart(clt_tag!("Scheduler::RescheduleCommon (restart)"), &token);

            // Release the queue lock, acquire the next thread lock, and re-acquire the
            // queue lock. While the queue lock is unlocked, a PI operation or affinity
            // change can update the next thread's state, since these operations could
            // already hold the next thread's lock while waiting for the queue lock.
            // These operations are obligated to reschedule this CPU if they invalidate
            // the next thread's state, such that a different thread should run or the
            // current CPU is no longer in the affinity mask. However, since the next
            // thread is no longer in the run queue, it cannot be discovered and stolen
            // by another CPU while the queue lock is unlocked.
            // SAFETY: `queue_lock_` is held on entry and `next_thread` is a valid
            // runnable or idle thread selected by `evaluate_next_thread` / `steal_work`.
            unsafe {
                self.unlock_queue();
                let _ = ChainLockTransaction::assert_active();
                // Acquire the lock without backing off using an explicit retry loop
                // because the current thread's lock is held and ChainLock::Acquire
                // asserts that no chain locks are currently held to avoid misuse in
                // the general case.
                let next_lock = thread_get_lock(next_thread);
                while !(*next_lock).try_acquire_with_options(
                    AllowFinalized::No,
                    RecordBackoff::No,
                    &token,
                ) {
                    Self::arch_yield();
                }
                self.lock_queue();
            }
            // All of the locks needed to complete the reschedule are held.
            ChainLockTransaction::finalize(&token);
        }

        // Update the state of the current and next thread.
        // SAFETY: `next_thread` is valid and its lock is held (either because
        // `next_thread == current_thread` or because we acquired it above), and
        // `queue_lock_` is held.
        unsafe {
            let token = ChainLockTransaction::assert_active();
            let next_lock = thread_get_lock(next_thread);
            (*next_lock).assert_acquired(&token);
            self.assert_in_scheduler(next_thread);
        }

        // Keep `next_state` as a raw pointer `*mut SchedulerState` to avoid creating
        // aliasing `&mut SchedulerState` references when `current_thread == next_thread`
        // or across helper calls. (The accessor is a constant offset from `next_thread`,
        // so it is computed unconditionally and folds into addressing modes.)
        // SAFETY: `next_thread` is valid.
        let next_state = unsafe { Thread::scheduler_state_raw(next_thread) };
        // Reuse the idle flag latched for `current_thread` when the same thread was
        // selected; otherwise read `next_thread`'s flags once.
        let next_is_idle = if next_thread == current_thread {
            curr_is_idle
        } else {
            // SAFETY: `next_thread` is valid.
            unsafe { Thread::is_idle_ptr(next_thread) }
        };

        // Convert from variable time to monotonic time if necessary.
        // SAFETY: `next_thread`'s lock and `queue_lock_` are held.
        unsafe { next_thread_result.update_thread_timeline() };

        // If the next thread was just stolen from another CPU, finish associating it
        // with this CPU and scheduler.
        // SAFETY: `next_thread`'s lock and `queue_lock_` are held.
        unsafe {
            let next_queue_state = Thread::scheduler_queue_state_raw(next_thread);
            if (*next_queue_state).disposition() == QueueDisposition::Stolen {
                debug_assert_eq!((*next_state).state, ThreadState::Ready);
                debug_assert_ne!((*next_state).curr_cpu, current_cpu);
                debug_assert_eq!((*next_queue_state).stolen_by, current_cpu);
                debug_assert!(!next_thread_result.is_updated_pending());
                self.insert(now, next_thread, Placement::Association);
            }
            debug_assert_eq!((*next_queue_state).disposition(), QueueDisposition::Associated);
        }

        let mut need_context_switch = false;
        if current_thread != next_thread {
            need_context_switch = true;
            // Update stall contributions of the current and next thread.
            // SAFETY: `current_thread` and `next_thread` are valid, live, distinct, and locked
            // (`current_thread` on entry, `next_thread` acquired above); interrupts are disabled
            // on the calling CPU per `reschedule_common_helper`'s precondition (giving exclusive
            // access to both threads' `memory_stall_state_`, as `next_thread` is not running
            // while its lock is held); `next_thread` is being switched to on this CPU; and by
            // `ThreadStallState`'s safety invariant, if `next_thread` is `Stalling` its
            // `last_cpu` is `< PerCpu::processor_count()`.
            unsafe { crate::stall::apply_context_switch(current_thread, next_thread) };

            // If the current thread is not the idle thread and not migrating, return it
            // to the run queue or remove its bookkeeping, depending on whether it is
            // READY.
            if !curr_is_idle && !current_is_migrating {
                // SAFETY: `current_thread`'s lock and `queue_lock_` are held.
                if unsafe { (*current_state).state } == ThreadState::Ready {
                    let placement = if timeslice_expired {
                        Placement::Insertion
                    } else {
                        Placement::Preemption
                    };
                    // SAFETY: `current_thread`'s lock and `queue_lock_` are held.
                    unsafe { self.queue_thread(current_thread, placement, now) };
                } else {
                    // SAFETY: `current_thread`'s lock and `queue_lock_` are held.
                    unsafe { self.remove_thread_locked(now, current_thread) };
                }
            }
        }

        // SAFETY: `next_thread`'s lock and `queue_lock_` are held.
        unsafe {
            (*next_state).state = ThreadState::Running;
            (*next_state).last_cpu = current_cpu;
            debug_assert_eq!((*next_state).curr_cpu, current_cpu);
            self.set_active_thread(next_thread);

            // Keep track of the weight of the active thread, since it is not in the run
            // queue contributing to the min_weight subtree invariant.
            let active_thread_weight = if !next_is_idle && (*next_state).effective_profile.is_fair()
            {
                (*next_state).effective_profile.weight
            } else {
                SchedWeight::max()
            };
            self.set_active_thread_weight(active_thread_weight);

            // Handle any pending migration work.
            Thread::call_migrate_fn_locked_ptr(next_thread, MigrateStage::Restore);
        }

        RustRescheduleResult {
            need_context_switch,
            timeslice_expired,
            current_is_migrating,
            next_thread,
            curr_is_idle,
            next_is_idle,
        }
    }
}

// Traits implementations to adapt the WavlTree to Thread with node state in the
// scheduler_queue_state member and key in the scheduler_state member.
//
// Soundness note on locking and aliasing for `RunQueue` operations:
// All `RunQueue` insertions, removals, queries, and observer callbacks execute
// exclusively while holding the owning `Scheduler`'s `queue_lock_`. While a
// `Thread` is enqueued in a `RunQueue` (`QueueDisposition::Enqueued`), the
// scheduler's `queue_lock_` synchronizes access to:
//   - `Thread::scheduler_queue_state_.run_queue_node` (`Thread::scheduler_queue_state_raw`)
//   - `Thread::scheduler_state_.start_time`, `finish_time`, `subtree_invariants`,
//     and `effective_profile` (`Thread::scheduler_state_raw`)
// Any PI or affinity operation that mutates these fields on an enqueued thread
// must first acquire `queue_lock_` and remove the thread from the `RunQueue`
// before modifying them. Therefore, no concurrent mutation of these fields can
// occur while the `WavlTree` trait methods below read or write them.
//
// `queue_lock_` does not guard every field, though. Thread-locked fields such
// as `EffectiveProfile::dirty_flags` can be written under the thread's own lock
// while the thread is enqueued. A `&SchedulerState` or `&EffectiveProfile`
// would alias that write, so the hooks below read the fields they need through
// raw pointers instead of borrowing `scheduler_state` or `effective_profile`.
impl WavlTreeContainable<Thread> for Thread {
    type Rank = bool;
    fn get_node(&self) -> &WavlTreeNode<Thread, Self::Rank> {
        // SAFETY: `self` is a valid `Thread` in or being inserted into a `RunQueue`
        // under `queue_lock_`, which exclusively guards `run_queue_node`; only that field place
        // is projected from the raw `SchedulerQueueState` pointer.
        unsafe { &(*Thread::scheduler_queue_state_raw(self)).run_queue_node }
    }
}

impl WavlTreeKeyable<(SchedTime, usize)> for Thread {
    type Key<'a> = (SchedTime, usize);

    unsafe fn get_key(&self) -> (SchedTime, usize) {
        // SAFETY: Per `get_key`'s contract the caller holds the owning Scheduler's `queue_lock_`,
        // which guards `start_time` while `self` is in (or being inserted into) the RunQueue.
        // Project through the raw pointer so no `&SchedulerState` is formed while thread-locked
        // fields may be mutated concurrently under `self.lock()`.
        unsafe {
            let state = Thread::scheduler_state_raw(self);
            ((*state).start_time, state.addr())
        }
    }
}

/// Observer traits that maintain the subtree invariant `min_finish_time` and
/// `min_weight` as nodes are added to and removed from the run queue.
pub struct SubtreeInvariantTraits;

impl WavlTreeAugmentedInvariantObserverTraits for SubtreeInvariantTraits {
    type Target = Thread;
    type Value = SubtreeInvariants;

    unsafe fn get_node_value(node: &Self::Target) -> Self::Value {
        // SAFETY: Per `get_node_value`'s contract the caller holds the owning Scheduler's
        // `queue_lock_`, which guards `finish_time` and keeps the `effective_profile` parameters
        // stable while `node` is in (or being inserted into) the RunQueue. Project through the
        // raw pointer so no `&SchedulerState` or `&EffectiveProfile` is formed while
        // thread-locked fields (such as the dirty flags) may be mutated concurrently under
        // `node.lock()`.
        unsafe {
            let state = Thread::scheduler_state_raw(node);
            let min_weight = EffectiveProfile::weight_or_raw(
                &raw const (*state).effective_profile,
                SchedWeight::max(),
            );
            SubtreeInvariants { min_finish_time: (*state).finish_time, min_weight }
        }
    }

    unsafe fn get_subtree_value(node: &Self::Target) -> Self::Value {
        // SAFETY: Per `get_subtree_value`'s contract the caller holds the owning Scheduler's
        // `queue_lock_`, which guards `subtree_invariants` while `node` is in (or being inserted
        // into) the RunQueue. Project through the raw pointer so no `&SchedulerState` is formed
        // while thread-locked fields may be mutated concurrently under `node.lock()`.
        unsafe {
            let state = Thread::scheduler_state_raw(node);
            (*state).subtree_invariants
        }
    }

    fn combine_values(a: Self::Value, b: Self::Value) -> Self::Value {
        SubtreeInvariants {
            min_finish_time: core::cmp::min(a.min_finish_time, b.min_finish_time),
            min_weight: core::cmp::min(a.min_weight, b.min_weight),
        }
    }

    unsafe fn set_subtree_value(node: &Self::Target, val: Self::Value) {
        // SAFETY: Per `set_subtree_value`'s contract the caller has exclusive access to the
        // RunQueue `node` is linked into (or being inserted into), i.e. holds the owning
        // Scheduler's `queue_lock_`, which is the sole guard of `subtree_invariants`. Write
        // through the raw pointer so no `&mut SchedulerState` is formed while thread-locked
        // fields may be mutated concurrently under `node.lock()`.
        unsafe {
            let state = Thread::scheduler_state_raw(node);
            (*state).subtree_invariants = val;
        }
    }

    unsafe fn reset_subtree_value(_node: &Self::Target) {
        // No-op, matches C++
    }
}

pub type RunQueueObserver =
    WavlTreeAugmentedInvariantObserver<DefaultObjectTag, SubtreeInvariantTraits>;

/// Alias of the `WavlTree` type for the run queue.
pub type RunQueue =
    WavlTree<(SchedTime, usize), *mut Thread, DefaultObjectTag, TrackingSize, RunQueueObserver>;

/// Returns a pinned mutable reference to the run queue at `rq`, for mutating it.
///
/// Every `RunQueue` is the opaque storage of a C++ `Scheduler::RunQueue`, which is neither
/// copyable nor movable. It is initialized in place by `rust_kernel_run_queue_init` and stays at
/// that address until `rust_kernel_run_queue_destroy` drops it in place. Usually it is embedded in
/// the `RustSchedulerState` of a per-CPU `Scheduler`, but tests may also construct a standalone
/// `Scheduler::RunQueue` (e.g. on the stack).
///
/// # Safety
///
/// - `rq` must point to a valid `RunQueue` initialized by `rust_kernel_run_queue_init`, and `*rq`
///   must remain pinned at `rq` (neither moved nor overwritten) until it is dropped in place by
///   `rust_kernel_run_queue_destroy`.
/// - The caller must have exclusive access to `*rq`: no other reference to it may be live for
///   `'a`. For a run queue owned by a `Scheduler`, this means holding that scheduler's
///   `queue_lock_`.
#[inline]
unsafe fn pin_run_queue<'a>(rq: *mut RunQueue) -> Pin<&'a mut RunQueue> {
    // SAFETY: The caller guarantees `rq` points to a valid `RunQueue` to which it has exclusive
    // access for `'a`, and that `*rq` stays pinned at `rq` until `rust_kernel_run_queue_destroy`
    // drops it in place.
    unsafe { Pin::new_unchecked(&mut *rq) }
}

#[inline]
fn accept_all(_: *mut Thread) -> bool {
    true
}

/// Performs an augmented binary search for the task with the earliest finish
/// time that also has a start time equal to or earlier than the given eligible
/// time. A predicate may be supplied to filter candidates based on additional
/// conditions.
///
/// The tree is ordered by start time and is augmented by maintaining an
/// additional invariant: each task node in the tree stores the minimum finish
/// time of its descendants, including itself, in addition to its own start and
/// finish time. The combination of these three values permits traversing the
/// tree along a perfect partition of minimum finish times with eligible start
/// times.
///
/// See `fbl/wavl_tree_best_node_observer.h` for an explanation of how the
/// augmented invariant is maintained.
///
/// Note: Any `*mut Thread` returned by this function may only be used as long as
/// the queue lock is held. Dropping the queue lock allows the thread to be
/// removed from the scheduler, and potentially exit, destroying the `Thread` and
/// invalidating the thread pointer in the process.
///
/// # Safety
/// The caller must hold the owning `Scheduler`'s `queue_lock_` (or have
/// exclusive access to a standalone `RunQueue` and the `queue_lock_`-guarded
/// fields (`start_time`, `finish_time`, and `subtree_invariants`) of its
/// enqueued threads, e.g. in unit tests), ensuring that `run_queue` is valid
/// and not concurrently mutated, and that all `Thread` nodes in `run_queue`
/// remain valid and unmutated in their `RunQueue` links and queue-locked
/// `SchedulerState` fields for the duration of this call.
pub unsafe fn find_earliest_eligible_thread(
    run_queue: &RunQueue,
    eligible_time: SchedTime,
    predicate: impl Fn(*mut Thread) -> bool,
) -> *mut Thread {
    // Early out if there is no eligible thread.
    let front_cursor = run_queue.front_cursor();
    if !front_cursor.is_valid() {
        return core::ptr::null_mut();
    }
    // SAFETY:
    // - `Thread::scheduler_state_raw`: `front_cursor` is valid (`is_valid()`), and per `# Safety`
    //   every `Thread` in `run_queue` is valid for the duration of this call, so
    //   `front_cursor.as_raw_ptr()` points to a live `Thread` and the returned
    //   `*mut SchedulerState` is non-null, aligned, and points to its initialized `SchedulerState`.
    // - `(*...).start_time`: `start_time` is synchronized per `# Safety`, and projecting via a
    //   raw pointer avoids forming `&SchedulerState` while thread-locked fields may be mutated
    //   concurrently under `Thread::lock`.
    let front_start_time =
        unsafe { (*Thread::scheduler_state_raw(front_cursor.as_raw_ptr())).start_time };
    if front_start_time > eligible_time {
        return core::ptr::null_mut();
    }

    let mut node = Some(run_queue.root_cursor()).filter(|c| c.is_valid());
    let mut subtree: Option<Cursor<'_, _, _, _, _, _>> = None;
    let mut path: Option<Cursor<'_, _, _, _, _, _>> = None;

    // Descend the tree, with `node` following the path from the root to a leaf,
    // such that the path partitions the tree into two parts: the nodes on the
    // left represent eligible tasks, while the nodes on the right represent tasks
    // that are not eligible. Eligible tasks are both in the left partition and
    // along the search path, tracked by `path`.
    while let Some(curr_node) = node {
        let thread_ptr = curr_node.as_raw_ptr();
        // SAFETY:
        // - `Thread::scheduler_state_raw`: `curr_node` is a valid cursor in `run_queue`, so by
        //   `# Safety` `thread_ptr` points to a live `Thread` and `state` is non-null, aligned, and
        //   points to its initialized `SchedulerState`.
        // - `(*state).start_time` / `(*state).finish_time`: both fields are synchronized per
        //   `# Safety`, and projecting via raw pointers avoids forming `&SchedulerState`.
        let (node_start_time, node_finish_time) = unsafe {
            let state = Thread::scheduler_state_raw(thread_ptr);
            ((*state).start_time, (*state).finish_time)
        };

        if node_start_time <= eligible_time {
            let path_needs_update = match path {
                None => true,
                Some(p) => {
                    // SAFETY:
                    // - `Thread::scheduler_state_raw`: `p` is a valid cursor in `run_queue`, so by
                    //   `# Safety` `p.as_raw_ptr()` points to a live `Thread` and the returned
                    //   `*mut SchedulerState` is non-null, aligned, and points to its initialized
                    //   `SchedulerState`.
                    // - `(*...).finish_time`: `finish_time` is synchronized per `# Safety`, and
                    //   projecting via a raw pointer avoids forming `&SchedulerState`.
                    let p_finish_time =
                        unsafe { (*Thread::scheduler_state_raw(p.as_raw_ptr())).finish_time };
                    p_finish_time > node_finish_time
                }
            };
            if path_needs_update {
                path = Some(curr_node);
            }

            let left = Some(curr_node.left()).filter(|c| c.is_valid());
            if let Some(l) = left {
                let subtree_needs_update = match subtree {
                    None => true,
                    Some(s) => {
                        // SAFETY:
                        // - `Thread::scheduler_state_raw`: `s` is a valid cursor in `run_queue`, so
                        //   by `# Safety` `s.as_raw_ptr()` points to a live `Thread` and the
                        //   returned `*mut SchedulerState` is non-null, aligned, and points to its
                        //   initialized `SchedulerState`.
                        // - `(*...).subtree_invariants.min_finish_time`: `subtree_invariants` is
                        //   synchronized per `# Safety`, and projecting via a raw pointer avoids
                        //   forming `&SchedulerState`.
                        let s_min_finish = unsafe {
                            (*Thread::scheduler_state_raw(s.as_raw_ptr()))
                                .subtree_invariants
                                .min_finish_time
                        };
                        // SAFETY:
                        // - `Thread::scheduler_state_raw`: `l` is a valid cursor in `run_queue`, so
                        //   by `# Safety` `l.as_raw_ptr()` points to a live `Thread` and the
                        //   returned `*mut SchedulerState` is non-null, aligned, and points to its
                        //   initialized `SchedulerState`.
                        // - `(*...).subtree_invariants.min_finish_time`: `subtree_invariants` is
                        //   synchronized per `# Safety`, and projecting via a raw pointer avoids
                        //   forming `&SchedulerState`.
                        let l_min_finish = unsafe {
                            (*Thread::scheduler_state_raw(l.as_raw_ptr()))
                                .subtree_invariants
                                .min_finish_time
                        };
                        s_min_finish > l_min_finish
                    }
                };
                if subtree_needs_update {
                    subtree = Some(l);
                }
            }

            node = Some(curr_node.right()).filter(|c| c.is_valid());
        } else {
            node = Some(curr_node.left()).filter(|c| c.is_valid());
        }
    }

    let Some(s) = subtree else {
        return match path {
            Some(p) => {
                let ptr = p.as_raw_ptr();
                if predicate(ptr) { ptr } else { core::ptr::null_mut() }
            }
            None => core::ptr::null_mut(),
        };
    };

    // SAFETY:
    // - `Thread::scheduler_state_raw`: `s` is a valid cursor in `run_queue`, so by `# Safety`
    //   `s.as_raw_ptr()` points to a live `Thread` and the returned `*mut SchedulerState` is
    //   non-null, aligned, and points to its initialized `SchedulerState`.
    // - `(*...).subtree_invariants.min_finish_time`: `subtree_invariants` is synchronized per
    //   `# Safety`, and projecting via a raw pointer avoids forming `&SchedulerState`.
    let subtree_min_finish_time = unsafe {
        (*Thread::scheduler_state_raw(s.as_raw_ptr())).subtree_invariants.min_finish_time
    };

    if let Some(p) = path {
        let p_ptr = p.as_raw_ptr();
        // SAFETY:
        // - `Thread::scheduler_state_raw`: `p` is a valid cursor in `run_queue`, so by `# Safety`
        //   `p_ptr` points to a live `Thread` and the returned `*mut SchedulerState` is non-null,
        //   aligned, and points to its initialized `SchedulerState`.
        // - `(*...).finish_time`: `finish_time` is synchronized per `# Safety`, and projecting via
        //   a raw pointer avoids forming `&SchedulerState`.
        let p_finish_time = unsafe { (*Thread::scheduler_state_raw(p_ptr)).finish_time };
        if subtree_min_finish_time >= p_finish_time && predicate(p_ptr) {
            return p_ptr;
        }
    }

    // Find the node with the earliest finish time among the descendants of the
    // subtree with the smallest minimum finish time.
    let mut node = Some(s);
    while let Some(curr_node) = node {
        let curr_ptr = curr_node.as_raw_ptr();
        // SAFETY:
        // - `Thread::scheduler_state_raw`: `curr_node` is a valid cursor in `run_queue`, so by
        //   `# Safety` `curr_ptr` points to a live `Thread` and `state` is non-null, aligned, and
        //   points to its initialized `SchedulerState`.
        // - `(*state).finish_time` / `(*state).subtree_invariants.min_finish_time`: both fields are
        //   synchronized per `# Safety`, and projecting via raw pointers avoids forming
        //   `&SchedulerState`.
        let (curr_finish_time, curr_min_finish_time) = unsafe {
            let state = Thread::scheduler_state_raw(curr_ptr);
            ((*state).finish_time, (*state).subtree_invariants.min_finish_time)
        };

        if subtree_min_finish_time == curr_finish_time && predicate(curr_ptr) {
            return curr_ptr;
        }

        let left = Some(curr_node.left()).filter(|c| c.is_valid());
        let go_left = match left {
            None => false,
            Some(l) => {
                // SAFETY:
                // - `Thread::scheduler_state_raw`: `l` is a valid cursor in `run_queue`, so by
                //   `# Safety` `l.as_raw_ptr()` points to a live `Thread` and the returned
                //   `*mut SchedulerState` is non-null, aligned, and points to its initialized
                //   `SchedulerState`.
                // - `(*...).subtree_invariants.min_finish_time`: `subtree_invariants` is
                //   synchronized per `# Safety`, and projecting via a raw pointer avoids forming
                //   `&SchedulerState`.
                let l_min_finish_time = unsafe {
                    (*Thread::scheduler_state_raw(l.as_raw_ptr()))
                        .subtree_invariants
                        .min_finish_time
                };
                curr_min_finish_time == l_min_finish_time
            }
        };

        if go_left {
            node = left;
        } else {
            node = Some(curr_node.right()).filter(|c| c.is_valid());
        }
    }

    core::ptr::null_mut()
}

/// Initializes a run queue in-place.
///
/// # Safety
/// The caller must ensure that `rq` points to allocated, uninitialized memory
/// of size and alignment matching `RunQueue`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_kernel_run_queue_init(rq: *mut RunQueue) {
    use fbl::pin_init::PinInit;
    let init = RunQueue::new();
    // SAFETY: `rq` points to valid, uninitialized memory of correct size/alignment,
    // and `RunQueue::new()` is infallible (`Infallible` error type).
    unsafe {
        init.__pinned_init(rq).unwrap_or_else(|e| match e {});
    }
}

/// Destroys a run queue in-place.
///
/// # Safety
/// The caller must ensure that `rq` points to a valid, initialized `RunQueue`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_kernel_run_queue_destroy(rq: *mut RunQueue) {
    // SAFETY: `rq` points to valid initialized memory.
    unsafe {
        core::ptr::drop_in_place(rq);
    }
}
/// Provides accessors that abstract the distinction between a thread's
/// `SchedulerState` and an owned wait queue's `WaitQueueInheritedSchedulerState`
/// when working with generic methods that operate on an upstream type and a
/// target type, where each type might be either a `Thread` or an
/// `OwnedWaitQueue`.
trait PiNodeState {
    /// Whether the node is a thread (as opposed to an `OwnedWaitQueue` or a test
    /// node). Per-thread statistics are recorded only for thread nodes so that a
    /// join propagating through intermediate queue nodes is counted once.
    const IS_THREAD: bool;
    /// The node's current effective profile (base profile combined with any
    /// inherited profile), as of the last `recompute_effective_profile`.
    fn effective_profile(&self) -> EffectiveProfile;
    /// Start of the node's current activation period (eligible time). For
    /// deadline nodes this is `finish_time - relative deadline`.
    fn start_time(&self) -> SchedTime;
    fn set_start_time(&mut self, val: SchedTime);
    /// End of the node's current activation period (absolute deadline for
    /// deadline nodes). Must be strictly greater than `start_time`.
    fn finish_time(&self) -> SchedTime;
    fn set_finish_time(&mut self, val: SchedTime);
    /// Total time slice (capacity) granted for the current activation period.
    fn time_slice_ns(&self) -> SchedDuration;
    fn set_time_slice_ns(&mut self, val: SchedDuration);
    /// Portion of `time_slice_ns` already consumed in the current period. The
    /// PI code adjusts this, rather than `time_slice_ns`, when it transfers
    /// remaining bandwidth between nodes so that `time_slice_ns` continues to
    /// reflect the capacity of the effective profile.
    fn time_slice_used_ns(&self) -> SchedDuration;
    fn set_time_slice_used_ns(&mut self, val: SchedDuration);

    /// Time slice remaining in the current period. Never negative after a PI
    /// update; see the clamping in `join_deadline_pi_nodes`.
    fn remaining_time_slice_ns(&self) -> SchedDuration {
        self.time_slice_ns() - self.time_slice_used_ns()
    }
}

/// Asserts `node.start_time() < node.finish_time()` in debug builds, reporting
/// the node's times and `deadline_ns` on failure.
#[inline]
fn debug_assert_pi_start_before_finish<N: PiNodeState>(
    label: &str,
    node: &N,
    deadline_ns: SchedDuration,
) {
    debug_assert!(
        node.start_time() < node.finish_time(),
        "{label}: start_time={} finish_time={} deadline_ns={}",
        node.start_time().raw_value(),
        node.finish_time().raw_value(),
        deadline_ns.raw_value()
    );
}

impl PiNodeState for SchedulerState {
    const IS_THREAD: bool = true;
    fn effective_profile(&self) -> EffectiveProfile {
        self.effective_profile
    }
    fn start_time(&self) -> SchedTime {
        self.start_time
    }
    fn set_start_time(&mut self, val: SchedTime) {
        self.start_time = val;
    }
    fn finish_time(&self) -> SchedTime {
        self.finish_time
    }
    fn set_finish_time(&mut self, val: SchedTime) {
        self.finish_time = val;
    }
    fn time_slice_ns(&self) -> SchedDuration {
        self.time_slice_ns
    }
    fn set_time_slice_ns(&mut self, val: SchedDuration) {
        self.time_slice_ns = val;
    }
    fn time_slice_used_ns(&self) -> SchedDuration {
        self.time_slice_used_ns
    }
    fn set_time_slice_used_ns(&mut self, val: SchedDuration) {
        self.time_slice_used_ns = val;
    }
}

// OwnedWaitQueues do not need to bother to track the dirty or clean state of
// their implied effective profile. They have no base profile (only inherited
// values) which gets turned into an effective profile by `get_effective_profile`
// during a PI interaction. We can get away with this because OWQs:
//
// 1) Cannot exist in any collections where their position is determined by
//    effective profile (otherwise we would need to remove and re-insert the
//    node in the collection during an update).
// 2) Cannot contribute to a scheduler's bookkeeping (because OWQs are not
//    things which get scheduled).
impl PiNodeState for WaitQueueInheritedSchedulerState {
    const IS_THREAD: bool = false;
    fn effective_profile(&self) -> EffectiveProfile {
        self.get_effective_profile()
    }
    fn start_time(&self) -> SchedTime {
        self.start_time
    }
    fn set_start_time(&mut self, val: SchedTime) {
        self.start_time = val;
    }
    fn finish_time(&self) -> SchedTime {
        self.finish_time
    }
    fn set_finish_time(&mut self, val: SchedTime) {
        self.finish_time = val;
    }
    fn time_slice_ns(&self) -> SchedDuration {
        self.time_slice_ns
    }
    fn set_time_slice_ns(&mut self, val: SchedDuration) {
        self.time_slice_ns = val;
    }
    fn time_slice_used_ns(&self) -> SchedDuration {
        self.time_slice_used_ns
    }
    fn set_time_slice_used_ns(&mut self, val: SchedDuration) {
        self.time_slice_used_ns = val;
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

// Threads contain internal storage which holds their "effective profile", the
// combination of their base profile and all of their inherited profile
// pressure, as well as a set of dirty/clean flags.
//
// Owned wait queues don't have quite the same arrangement. They themselves
// have no base profile, and their effective profile is really only their
// inherited deadline profile (if any), or the total of their inherited fair
// weight (if there is no inherited deadline). They do not explicitly maintain
// storage for their effective profile.
//
// When we get to this point in profile propagation, however, we need to be able
// to compute 3 things:
//
// 1) The effective profile of the target node before recomputing it because of
//    the change in profile pressure.
// 2) The effective profile of the target node after recomputing it because of
//    the change in profile pressure (note that this is the same for OWQs, but
//    not threads).
// 3) The effective profile of the upstream node which gave rise to the change
//    in target profile pressure.
//
// `PiNodeState::effective_profile` provides a uniform way to compute an OWQ's
// effective profile from its IPVs or retrieve a thread's existing effective
// profile.

/// Returns a pointer to `owq`'s inherited scheduler state storage.
///
/// # Panics
/// Panics if `owq`'s `inherited_scheduler_state_storage` is `None`.
///
/// # Safety
/// `owq`'s lock must be held by the active `ChainLockTransaction` with no conflicting
/// `ChainLockProof` or live borrow of its `inherited_scheduler_state_storage` `KCell`.
#[inline]
unsafe fn owq_inherited_state(owq: &OwnedWaitQueue) -> NonNull<WaitQueueInheritedSchedulerState> {
    // SAFETY: `owq`'s lock is held by the caller with no conflicting proof or borrow, and the
    // proof is dropped immediately after reading the pointer.
    unsafe { ChainLockProof::assume_held_unchecked(owq) }
        .inherited_scheduler_state_storage()
        .expect("OwnedWaitQueue has inherited scheduler state storage")
}

// Handle all of the common tasks associated with each of the possible PI
// interactions. The outline of this is:
//
// 1) If the target is an active thread (meaning either running or runnable),
//    we need to:
// 1.1) Enter the scheduler's queue lock.
// 1.2) If the thread is active, but not actually running, remove the target
//      thread from its scheduler's run queue if it is in the queue.
// 1.3) Now update the thread's effective profile.
// 1.4) Apply any changes in the thread's effective profile to its scheduler's
//      bookkeeping.
// 1.5) Update the dynamic parameters of the thread.
// 1.6) Either re-insert the thread into its scheduler's run queue (if it was
//      READY AND in the queue) or adjust its scheduler's preemption time (if it
//      was RUNNING).
// 1.7) Trigger a reschedule of the thread's CPU.
// 2) If the target is either an OwnedWaitQueue, or a thread which is not
//    active:
// 2.1) Recompute the target's effective profile, adjust the target's position
//      in its wait queue if the target is a thread which is currently
//      blocked in a wait queue.
// 2.2) Recompute the target's dynamic scheduler parameters.

/// Common priority inheritance handler for a target `Thread`.
///
/// # Safety
/// - `thread` must point to a valid, initialized `Thread` whose lock is held
///   exclusively by an active `ChainLockTransaction`
///   (`TA_REQ(chainlock_transaction_token, thread->get_lock())`).
/// - Preemption and interrupts must be disabled (`preempt_disabled_token`; `QueueLockGuard`
///   requires interrupts disabled), and no scheduler `queue_lock_` may be held
///   (`TA_EXCL(queue_lock_)`).
/// - If `thread` is blocked in a wait queue, that wait queue's lock must also
///   be held in the active `ChainLockTransaction`.
/// - No other `ChainLockProof` or guard for `thread`, or for the wait queue it is blocked in, may
///   be used to access the state its lock protects during the call (one may be live, as long as
///   nothing obtained through it is used until the call returns, and no reference obtained
///   through it may be held across the call).
unsafe fn pi_common_thread<F>(thread: *mut Thread, update_dynamic_params: F)
where
    F: FnOnce(&mut SchedulerState, &EffectiveProfile, &EffectiveProfile, PiTargetContext),
{
    let _trace = local_ktrace_begin_scope!(COMMON, "Pi::Common(Thread)");
    // SAFETY: `thread` is valid and its lock is held by the caller.
    let state_ptr = unsafe { Thread::scheduler_state_raw(thread) };
    // SAFETY: `thread`'s lock is held exclusively by the caller.
    let (curr_cpu, thread_state) = unsafe { ((*state_ptr).curr_cpu, (*state_ptr).state) };
    if curr_cpu != INVALID_CPU {
        debug_assert!(
            thread_state == ThreadState::Running || thread_state == ThreadState::Ready,
            "Unexpected target_ state {} for tid {}",
            thread_state as u32,
            // SAFETY: `thread` is valid per the caller's contract.
            unsafe { Thread::tid_ptr(thread) },
        );
        // SAFETY: `curr_cpu` is a valid CPU number, interrupts are disabled, and
        // `queue_lock_` is not already held.
        let scheduler = unsafe { scheduler_get(curr_cpu) };
        let _guard = unsafe { QueueLockGuard::acquire(scheduler) };
        // SAFETY: `scheduler`'s `queue_lock_` and `thread`'s lock are held.
        unsafe {
            (*scheduler).validate_invariants();
            (*scheduler).assert_in_scheduler(thread);
        }

        // Sample the current time after acquiring the queue lock to avoid large
        // skews under contention.
        let now = sample_mono_time_and_boot_ticks();

        // Keep track of the original disposition. See SchedulerQueueState for
        // more details on how the disposition and thread state indicate which
        // operations are permitted on the thread and its associated scheduler
        // bookkeeping.
        // SAFETY: `thread` is valid and both `thread`'s lock and `queue_lock_` are held.
        let disposition = unsafe { thread_disposition(thread) };
        debug_assert!(
            disposition != QueueDisposition::Unassociated,
            "Found unassociated thread {} with tid {} in state {}, curr_cpu is: {curr_cpu}",
            // SAFETY: `thread` is valid per the caller's contract.
            unsafe { thread_name(thread) },
            // SAFETY: `thread` is valid per the caller's contract.
            unsafe { Thread::tid_ptr(thread) },
            thread_state as u32,
        );

        if thread_state == ThreadState::Ready {
            if disposition == QueueDisposition::Enqueued {
                // SAFETY: `thread` is enqueued in `scheduler` and both locks are held.
                unsafe { (*scheduler).erase_from_queue(thread) };
            } else {
                COUNTER_UPDATE_IN_TRANSITION.add(1);
            }
        } else {
            let trace_update = local_ktrace_begin_scope!(
                COMMON,
                "Update Timeslice",
                // SAFETY: `scheduler` is valid and initialized.
                "target cpu" => unsafe { (*scheduler).this_cpu() },
            );
            debug_assert!(disposition == QueueDisposition::Associated);

            // Update the time slice before updating other bookkeeping.
            // SAFETY: `thread`'s lock and `scheduler`'s `queue_lock_` are held.
            let actual_runtime_ns = core::cmp::max(
                now.mono_time - unsafe { (*state_ptr).last_started_running },
                SchedDuration::from_raw(0),
            );
            // SAFETY: `thread`'s lock and `scheduler`'s `queue_lock_` are held.
            let scaled_actual_runtime_ns = unsafe {
                if (*state_ptr).effective_profile.is_deadline() {
                    (*scheduler).scale_down(actual_runtime_ns)
                } else {
                    actual_runtime_ns
                }
            };

            // SAFETY: Both `thread`'s lock and `scheduler`'s `queue_lock_` are held.
            unsafe {
                // The run segment that ends here is accounted for the fair starvation check now,
                // while the thread still has the profile it ran with: `reschedule_common` only
                // sees the time since `last_started_running`, which is reset below.
                (*scheduler).account_fair_starvation(
                    now.mono_time,
                    thread,
                    false,
                    (*state_ptr).effective_profile.is_deadline(),
                    actual_runtime_ns,
                );
                (*state_ptr).runtime_ns += actual_runtime_ns;
                (*state_ptr).time_slice_used_ns += scaled_actual_runtime_ns;
                (*state_ptr).last_started_running = now.mono_time;
                // The run segment that ends here is otherwise invisible to the expected
                // runtime estimator: `reschedule_common` banks the time since
                // `last_started_running`, which was reset just above.
                (*scheduler).bank_runtime(state_ptr, actual_runtime_ns);
                (*(*scheduler).state.get()).start_of_current_time_slice_ns = now.mono_time;
                (*scheduler).update_estimated_energy_consumption(
                    thread,
                    now.mono_time,
                    now.boot_ticks,
                    actual_runtime_ns,
                );
            }
            ktrace::end_scope!(
                trace_update,
                "mono_now" => now.mono_time,
                "boot_ticks" => now.boot_ticks,
                "actual_runtime_ns" => actual_runtime_ns,
            );
        }

        // Copy the original effective profile before updating it to compute the
        // changes to the scheduler bookkeeping.
        // SAFETY: `thread`'s lock and `scheduler`'s `queue_lock_` are held.
        let (old_ep, new_ep) = unsafe {
            let old = (*state_ptr).effective_profile;
            (*state_ptr).recompute_effective_profile();
            (old, (*state_ptr).effective_profile)
        };

        // Update the scheduler bookkeeping, if necessary.
        let mut bandwidth_demand_changed = false;
        if disposition == QueueDisposition::Associated || disposition == QueueDisposition::Enqueued
        {
            let mut weight_delta = SchedWeight::from_raw(0);
            let mut utilization_delta = SchedUtilization::from_raw(0);
            let mut critical_utilization_delta = SchedUtilization::from_raw(0);

            if old_ep.is_fair() {
                weight_delta -= old_ep.weight_or(SchedWeight::from_raw(0));
            } else {
                utilization_delta -= old_ep.deadline().utilization;
                if old_ep.critical {
                    critical_utilization_delta -= old_ep.deadline().utilization;
                }
            }
            if new_ep.is_fair() {
                weight_delta += new_ep.weight_or(SchedWeight::from_raw(0));
            } else {
                utilization_delta += new_ep.deadline().utilization;
                if new_ep.critical {
                    critical_utilization_delta += new_ep.deadline().utilization;
                }
            }

            if weight_delta.raw_value() != 0 {
                bandwidth_demand_changed = true;
                // SAFETY: `scheduler`'s `queue_lock_` is held.
                unsafe {
                    // Use the setter so that the exported shadow read by other CPUs for
                    // placement and work stealing follows the change.
                    let weight_total = (*scheduler).weight_total() + weight_delta;
                    (*scheduler).set_weight_total(weight_total);
                    (*scheduler).update_fair_bandwidth_period(now.mono_time);
                }
            }
            // Only fair threads contribute their runtime estimate to the CPU's variable
            // demand: move it in or out when the effective discipline changes.
            if old_ep.is_fair() != new_ep.is_fair() {
                bandwidth_demand_changed = true;
                // SAFETY: `thread`'s lock and `scheduler`'s `queue_lock_` are held.
                unsafe {
                    let expected_runtime_ns = (*state_ptr).expected_runtime_ns;
                    let delta = if new_ep.is_fair() {
                        expected_runtime_ns
                    } else {
                        SchedDuration::from_raw(-expected_runtime_ns.raw_value())
                    };
                    (*scheduler).update_total_expected_runtime(delta);
                }
            }
            if utilization_delta.raw_value() != 0 {
                bandwidth_demand_changed = true;
                // SAFETY: `scheduler`'s `queue_lock_` is held.
                unsafe {
                    (*scheduler).update_total_deadline_utilization(utilization_delta);
                }
            }
            // SAFETY: `scheduler`'s `queue_lock_` is held.
            unsafe {
                (*(*scheduler).state.get()).critical_deadline_utilization +=
                    critical_utilization_delta;
            }
        }

        // SAFETY: `scheduler`'s `queue_lock_` is held.
        debug_assert!(
            unsafe { (*(*scheduler).state.get()).weight_total } >= SchedWeight::from_raw(0)
        );
        // SAFETY: `scheduler`'s `queue_lock_` is held.
        debug_assert!(
            unsafe { (*(*scheduler).state.get()).critical_deadline_utilization }
                >= SchedUtilization::from_raw(0)
        );
        // SAFETY: `scheduler`'s `queue_lock_` is held.
        debug_assert!(
            unsafe { (*scheduler).normalized_utilization() } >= SchedUtilization::from_raw(0)
        );

        let ctx = PiTargetContext {
            mono_now: now.mono_time,
            // SAFETY: `scheduler`'s `queue_lock_` is held.
            fair_period: unsafe { (*scheduler).fair_period() },
            in_transition: thread_state == ThreadState::Ready
                && disposition != QueueDisposition::Enqueued,
        };
        // SAFETY: Both `thread`'s lock and `scheduler`'s `queue_lock_` are held, and
        // no other reference to `*state_ptr` is active during `update_dynamic_params`.
        update_dynamic_params(unsafe { &mut *state_ptr }, &old_ep, &new_ep, ctx);

        // A running thread that just went from deadline to fair had its activation reset to
        // the minimum fair capacity (see `reset_pi_fair_activation`). It keeps running, so no
        // reschedule recomputes its time slice before that minimum is consumed; compute the
        // slice for its weight share now, as `next_thread_timeslice` would.
        if thread_state == ThreadState::Running
            && old_ep.is_deadline()
            && new_ep.is_fair()
            && pi_target_eligibility_enabled()
        {
            // SAFETY: `thread`'s lock and `scheduler`'s `queue_lock_` are held, and no
            // reference to its `SchedulerState` is live.
            unsafe {
                let time_slice_ns = (*scheduler).calculate_timeslice(thread);
                (*state_ptr).time_slice_ns = time_slice_ns;
            }
        }

        if thread_state == ThreadState::Ready {
            if disposition == QueueDisposition::Enqueued {
                // SAFETY: `thread`'s lock and `scheduler`'s `queue_lock_` are held.
                unsafe { (*scheduler).queue_thread(thread, Placement::Adjustment, now.mono_time) };
            }
        } else {
            debug_assert!(thread_state == ThreadState::Running);
            // SAFETY: `thread`'s lock and `scheduler`'s `queue_lock_` are held.
            let (remaining, finish_time) =
                unsafe { ((*state_ptr).remaining_time_slice_ns(), (*state_ptr).finish_time) };
            if new_ep.is_fair() {
                // SAFETY: `scheduler`'s `queue_lock_` is held.
                unsafe {
                    let sched_state = (*scheduler).state.get();
                    (*sched_state).target_preemption_time_ns =
                        (*sched_state).start_of_current_time_slice_ns + remaining;
                }
            } else {
                // SAFETY: `scheduler`'s `queue_lock_` is held.
                let scaled_remaining_time_slice_ns = unsafe { (*scheduler).scale_up(remaining) };
                // SAFETY: `scheduler`'s `queue_lock_` is held.
                unsafe {
                    let sched_state = (*scheduler).state.get();
                    (*sched_state).target_preemption_time_ns = core::cmp::min(
                        (*sched_state).start_of_current_time_slice_ns
                            + scaled_remaining_time_slice_ns,
                        finish_time,
                    );
                }
            }

            // Emit a context switch event to and from the same thread to update the
            // visualized scheduling parameters if the bandwidth demand actually
            // changed.
            if bandwidth_demand_changed {
                // SAFETY: `thread` is valid and its lock is held exclusively.
                unsafe { sched_trace_context_switch(thread, thread, curr_cpu) };
            }
        }

        // Check that target is left in the same disposition.
        // SAFETY: `thread` is valid and both `thread`'s lock and `queue_lock_` are held.
        debug_assert!(disposition == unsafe { thread_disposition(thread) });

        // Reschedule to reflect the updated state.
        // SAFETY: `scheduler`'s `queue_lock_` and `thread`'s lock are held.
        unsafe {
            Scheduler::reschedule_mask(cpu_num_to_mask((*state_ptr).curr_cpu));
            (*scheduler).validate_invariants();
        };
    } else {
        // The target thread is not runnable; update its effective profile and the
        // scheduler bookkeeping.
        // SAFETY: `thread` is valid and its lock is held by the caller.
        let old_ep = unsafe { (*state_ptr).effective_profile };
        // SAFETY: `thread` is valid and its lock is held by the caller.
        let wq = unsafe { thread_blocking_wait_queue(thread) };
        if !wq.is_null() {
            // SAFETY: `wq` is non-null, an active `ChainLockTransaction` is held by
            // caller contract, and `wq`'s lock is held in that transaction, as is `thread`'s
            // lock, and no other proof or guard for either is used during this call (caller's
            // contract); the temporary proofs do not escape.
            // `wq` is the queue `thread` is blocked in, as
            // `update_blocked_thread_effective_profile` requires.
            unsafe {
                let token = ChainLockTransaction::assert_active();
                let wq: &WaitQueueBase = &*wq;
                wq.get_lock().assert_acquired(&token);
                let mut wq_proof = ChainLockProof::assume_held_unchecked(wq);
                let mut t_proof = ChainLockProof::assume_held_unchecked(&*thread);
                wq_proof.update_blocked_thread_effective_profile(&mut t_proof);
            }
        } else {
            // SAFETY: `thread`'s lock is held exclusively by the caller.
            unsafe { (*state_ptr).recompute_effective_profile() };
        }
        // SAFETY: `thread`'s lock is held exclusively by the caller.
        let new_ep = unsafe { (*state_ptr).effective_profile };
        // SAFETY: `thread`'s lock is held exclusively and no other reference to
        // `*state_ptr` is active during `update_dynamic_params`.
        update_dynamic_params(
            unsafe { &mut *state_ptr },
            &old_ep,
            &new_ep,
            PiTargetContext::current_detached(),
        );
    }

    // SAFETY: `thread`'s lock is held exclusively by the caller.
    let finish_time = unsafe { (*state_ptr).finish_time };
    debug_assert!(finish_time.raw_value() >= 0, "finish_time {}", finish_time.raw_value());
}

#[inline]
fn current_sched_time() -> SchedTime {
    SchedTime::from_raw(crate::platform_rs::timer::current_mono_time().0)
}

/// Common priority inheritance handler for a target `OwnedWaitQueue`.
///
/// # Panics
/// Panics if `owq`'s `inherited_scheduler_state_storage` is `None`.
///
/// # Safety
/// - `owq`'s lock must be held exclusively by an active `ChainLockTransaction` with no conflicting
///   `ChainLockProof` or live borrow of its `inherited_scheduler_state_storage` `KCell` or of the
///   `WaitQueueInheritedSchedulerState` storage it points to.
unsafe fn pi_common_owq<F>(
    owq: &OwnedWaitQueue,
    update_dynamic_params: F,
    old_target_ep: Option<&EffectiveProfile>,
) where
    F: FnOnce(&mut WaitQueueInheritedSchedulerState, &EffectiveProfile, &EffectiveProfile),
{
    let _trace = local_ktrace_begin_scope!(COMMON, "Pi::Common(OwnedWaitQueue)");
    // SAFETY: `owq` is locked exclusively by the caller with no conflicting proof or borrow of its
    // `inherited_scheduler_state_storage` `KCell` or of the `WaitQueueInheritedSchedulerState` it
    // points to (`OwnedWaitQueue`'s field invariant guarantees the storage is valid and initialized
    // while locked).
    let iss = unsafe { owq_inherited_state(owq).as_mut() };
    let new_ep = iss.get_effective_profile();
    let old_ep = old_target_ep.copied().unwrap_or(new_ep);

    update_dynamic_params(iss, &old_ep, &new_ep);

    debug_assert!(iss.finish_time.raw_value() >= 0, "finish_time {}", iss.finish_time.raw_value());
}

/// Scheduler context for updating the dynamic parameters of a PI target node.
#[derive(Clone, Copy)]
struct PiTargetContext {
    /// The current monotonic time.
    mono_now: SchedTime,
    /// The fair period of the scheduler the target is associated with, or the
    /// default fair period when it is not associated with one (an
    /// `OwnedWaitQueue` node or a blocked thread).
    fair_period: SchedDuration,
    /// True when the target is a `Ready` thread that has been dequeued but has
    /// not started running yet (`Associated` or `Stolen` disposition). Such a
    /// thread was selected as eligible and its fair timeline may still be in
    /// variable time with a monotonic update pending, so a fair activation
    /// reset would compare against the wrong timeline and be overwritten.
    in_transition: bool,
}

impl PiTargetContext {
    /// A context for a target that is not associated with a scheduler.
    fn detached(mono_now: SchedTime) -> Self {
        Self { mono_now, fair_period: K_DEFAULT_FAIR_PERIOD, in_transition: false }
    }

    /// A detached context at the current time.
    fn current_detached() -> Self {
        Self::detached(current_sched_time())
    }
}

/// Resets the dynamic scheduling parameters of a fair `target` to a new
/// activation starting now, making it immediately eligible. The period is the
/// associated scheduler's fair period and the time slice is set to the minimum
/// fair capacity; the actual fair time slice is determined by the scheduler
/// when the target is next scheduled (or immediately by `pi_common_thread` for
/// a running thread).
fn reset_pi_fair_activation<T: PiNodeState>(target: &mut T, ctx: PiTargetContext) {
    target.set_start_time(ctx.mono_now);
    target.set_finish_time(ctx.mono_now + ctx.fair_period);
    target.set_time_slice_ns(K_MINIMUM_FAIR_CAPACITY);
    target.set_time_slice_used_ns(SchedDuration::from_raw(0));
}

// Called when a new edge is added connecting the target of one PI graph (the
// upstream node) to a different PI graph.
//
// At the point that this method is called, propagation of the static profile
// pressure parameters (weight, deadline utilization, and minimum deadline)
// should have already been propagated to `target`, and its `EffectiveProfile`
// updated. This method updates the dynamic scheduling parameters (start time,
// finish time, time slice remaining) of `target` as needed because of the join
// operation.
fn join_node_to_pi_graph_impl<U: PiNodeState, T: PiNodeState>(
    upstream: &U,
    target: &mut T,
    target_old_ep: &EffectiveProfile,
    target_new_ep: &EffectiveProfile,
    ctx: impl FnOnce() -> PiTargetContext,
) {
    let upstream_ep = upstream.effective_profile();

    // If our upstream node is fair, then no changes to the target's dynamic
    // deadline scheduling parameters need to be done (since new pressure from a
    // fair thread currently has no effect on deadline utilization). Our
    // target's effective profile has already been updated appropriately, and
    // any scheduler specific side effects will be handled by the active thread
    // path in `pi_common_thread` if the target is an active thread.
    //
    // However, a fair target whose start time is in the future is ineligible:
    // it exhausted its previous activation and is waiting for the next one to
    // begin. Gaining weight does not make it eligible, so the fair thread now
    // waiting on it waits for the remainder of that period as well. When PI
    // target eligibility is enabled, start a new activation now instead. This
    // forgives the target's remaining fair debt (bounded by one fair time
    // slice and absorbed by its fair peers) rather than combining the lags of
    // the target and the upstream, which requires the fair-to-fair dynamic
    // parameter transfer that does not exist yet.
    // TODO(https://fxbug.dev/42182908): Implement fair-to-fair priority
    // inheritance.
    if upstream_ep.is_fair() {
        if pi_target_eligibility_enabled()
            && target_old_ep.is_fair()
            && target_new_ep.is_fair()
            && target_new_ep.weight > target_old_ep.weight
        {
            let ctx = ctx();
            if !ctx.in_transition && target.start_time() > ctx.mono_now {
                reset_pi_fair_activation(target, ctx);
            }
        }
        return;
    }

    // Our upstream node is not a fair node, therefore it must be a deadline
    // node. In addition, no matter what it was before, our target node must now
    // be a deadline node.
    debug_assert!(upstream_ep.is_deadline());
    debug_assert!(target_new_ep.is_deadline());

    // Verify the start/finish times of the upstream node have the required
    // relationship.
    // TODO(https://fxbug.dev/448121736): Start time == finish time.
    debug_assert_pi_start_before_finish(
        "upstream_ep",
        upstream,
        upstream_ep.deadline().deadline_ns,
    );

    if target_old_ep.is_fair() {
        // If target has just now become deadline, we can simply transfer the
        // dynamic deadline parameters from upstream to the target.
        target.set_start_time(upstream.start_time());
        target.set_finish_time(upstream.finish_time());
        target.set_time_slice_ns(upstream.time_slice_ns());
        target.set_time_slice_used_ns(upstream.time_slice_used_ns());
    } else {
        // The target was already a deadline node: recompute its dynamic deadline
        // parameters by composing the two jobs.
        let mono_now = ctx().mono_now;
        join_deadline_pi_nodes(
            upstream,
            target,
            target_old_ep,
            target_new_ep,
            mono_now,
            pi_target_eligibility_enabled(),
        );
    }
}

/// Recomputes the dynamic deadline parameters of a deadline `target` that a
/// deadline `upstream` node has just joined.
///
/// The target's new finish time is the earlier of the two finish times and its
/// remaining time slice is composed by the lag equation: each node's remaining
/// time slice is adjusted by its utilization times the change in its finish
/// time, so that the lag of the composed node is the sum of the lags of its
/// constituents. The composed slice is bounded by the time until the new finish
/// time and by the capacity of the new effective profile.
///
/// When `preserve_target_slice` is set, the composed slice is additionally
/// bounded below by the target's own remaining time slice (within the same
/// bounds). The lag equation produces a result smaller than that, possibly zero
/// or negative, when the target has consumed more of its capacity than its
/// share of the shortened window allows (negative lag relative to the new
/// finish time). Issuing that result would exhaust the target immediately and
/// start its next activation at the new finish time, leaving the lock holder
/// ineligible until the deadline of the thread waiting on it (the convoy in
/// https://fxbug.dev/573204130). The floor is not lag conserving: it grants the
/// target up to `min(remaining period, old remaining slice)` more than the lag
/// equation does, borrowed from the idle time of the CPU and not recovered when
/// the graph splits. It is a bounded stop gap; the lag conserving remedy is to
/// derive a synthetic finish time (and period) from the combined lag instead of
/// inheriting the minimum finish time, which requires decoupling the dynamic
/// period from the effective profile (https://fxbug.dev/574119196).
fn join_deadline_pi_nodes<U: PiNodeState, T: PiNodeState>(
    upstream: &U,
    target: &mut T,
    target_old_ep: &EffectiveProfile,
    target_new_ep: &EffectiveProfile,
    mono_now: SchedTime,
    preserve_target_slice: bool,
) {
    let upstream_ep = upstream.effective_profile();
    debug_assert!(upstream_ep.is_deadline());
    debug_assert!(target_old_ep.is_deadline());
    debug_assert!(target_new_ep.is_deadline());

    // Compute the remaining periods of the target and upstream threads.
    let zero = SchedDuration::from_raw(0);
    let target_remaining_period = core::cmp::max(target.finish_time() - mono_now, zero);
    let upstream_remaining_period = core::cmp::max(upstream.finish_time() - mono_now, zero);
    let min_remaining_period = core::cmp::min(target_remaining_period, upstream_remaining_period);

    target.set_finish_time(core::cmp::min(target.finish_time(), upstream.finish_time()));
    target.set_start_time(target.finish_time() - target_new_ep.deadline().deadline_ns);

    // Verify the start/finish times of the target node have the required
    // relationship.
    // TODO(https://fxbug.dev/448121736): Start time == finish time.
    debug_assert_pi_start_before_finish(
        "target_new_ep",
        target,
        target_new_ep.deadline().deadline_ns,
    );

    // TODO(eieio): If a period is expired, the full bandwidth contribution of
    // the respective task is available to the target and downstream, if any.
    let target_remaining_time_slice = target.remaining_time_slice_ns();
    let composed_remaining_time_slice = target_remaining_time_slice
        + upstream.remaining_time_slice_ns()
        + (target_old_ep.deadline().utilization * (min_remaining_period - target_remaining_period))
        + (upstream_ep.deadline().utilization * (min_remaining_period - upstream_remaining_period));

    // Limit the remaining time slice. It cannot be less than zero nor can it
    // be more than the time until the absolute deadline of the combined node
    // or the capacity of the combined node.
    //
    // TODO(johngro): If we did have to clamp the TSR, the amount we clamp by
    // needs to turn into carried lag.
    let target_cap = target_new_ep.deadline().capacity_ns;
    let max_remaining_time_slice = core::cmp::min(min_remaining_period, target_cap);
    let lag_remaining_time_slice =
        composed_remaining_time_slice.clamp(zero, max_remaining_time_slice);

    let new_remaining_time_slice = if preserve_target_slice {
        let preserved_remaining_time_slice =
            core::cmp::min(target_remaining_time_slice, max_remaining_time_slice);
        if preserved_remaining_time_slice > lag_remaining_time_slice {
            if T::IS_THREAD {
                COUNTER_PI_JOIN_SLICE_PRESERVED_COUNT.add(1);
                COUNTER_PI_JOIN_SLICE_PRESERVED_TIME
                    .add((preserved_remaining_time_slice - lag_remaining_time_slice).raw_value());
            }
            preserved_remaining_time_slice
        } else {
            lag_remaining_time_slice
        }
    } else {
        lag_remaining_time_slice
    };

    target.set_time_slice_ns(target_cap);
    target.set_time_slice_used_ns(target_cap - new_remaining_time_slice);
    debug_assert!(
        target.remaining_time_slice_ns() >= zero,
        "capacity={} remaining_time_slice={} remaining_period={}",
        target_cap.raw_value(),
        composed_remaining_time_slice.raw_value(),
        min_remaining_period.raw_value()
    );
}

// Called when an upstream node has its downstream edge removed, splitting it
// from the PI graph it was a member of and becoming the target of a new graph
// in the process.
//
// At the point that this method is called, propagation of the static profile
// pressure parameters (weight, deadline utilization, and minimum deadline)
// should have already been propagated to `target`, and its `EffectiveProfile`
// updated. This method updates the dynamic scheduling parameters (start time,
// finish time, time slice remaining) in both `target` and `upstream` as needed
// because of the split operation.
fn split_node_from_pi_graph_impl<U: PiNodeState, T: PiNodeState>(
    upstream: &mut U,
    target: &mut T,
    target_old_ep: &EffectiveProfile,
    target_new_ep: &EffectiveProfile,
    ctx: impl FnOnce() -> PiTargetContext,
) {
    let upstream_ep = upstream.effective_profile();

    // Was the target node a fair node? If so, there is really nothing for us to
    // do here.
    if target_old_ep.is_fair() {
        return;
    }

    debug_assert!(target_old_ep.is_deadline());
    if target_new_ep.is_fair() {
        // If target node is now a fair node, then the upstream node must have
        // been a deadline node. This split operation is what caused the target
        // node to change from deadline to fair, all of the deadline pressure must
        // have been coming from the upstream node. Assert all of this.
        debug_assert!(upstream_ep.is_deadline());
        debug_assert!(
            target_old_ep.deadline().capacity_ns == upstream_ep.deadline().capacity_ns,
            "toep.deadline.capacity={} uep.deadline.capacity={}",
            target_old_ep.deadline().capacity_ns.raw_value(),
            upstream_ep.deadline().capacity_ns.raw_value()
        );
        debug_assert!(
            target_old_ep.deadline().deadline_ns == upstream_ep.deadline().deadline_ns,
            "toep.deadline.deadline={} uep.deadline.deadline={}",
            target_old_ep.deadline().deadline_ns.raw_value(),
            upstream_ep.deadline().deadline_ns.raw_value()
        );

        // Verify the start/finish times of the target node have the required
        // relationship.
        // TODO(https://fxbug.dev/448121736): Start time == finish time.
        debug_assert_pi_start_before_finish(
            "target_old_ep",
            target,
            target_old_ep.deadline().deadline_ns,
        );

        // The upstream node keeps the dynamic parameters of its own activation.
        // While it was blocked nothing wrote them (a join only updates the
        // target), so they still describe its own job: its own relative
        // deadline, its own remaining capacity. If its finish time passed while
        // it was blocked, `update_activation` starts a fresh activation when it
        // is next queued, as for any thread.
        //
        // The target ran under the upstream's deadline on the upstream's
        // capacity, so charge the upstream for what the target consumed since
        // the join. The join gave the target the upstream's capacity and a
        // finish time no later than the upstream's (the earliest of its
        // waiters'), so if the target still holds that activation (same
        // capacity, finish time not later, time slice used not less than the
        // upstream's, which has not changed since), the difference in time
        // slice used is the consumption plus, when the window was compressed
        // to an earlier finish time by a shorter-period waiter, the
        // compression shift `U * (upstream finish - target finish)` that the
        // deadline-to-deadline split moves into time slice used (the lag
        // equation). Subtract the shift so that only consumption is charged;
        // otherwise the longer-period waiter would lose part of its capacity.
        // If the target's parameters are something else, they are not a
        // record of the inherited job and nothing is charged: a target that
        // was between READY and RUNNING when the join landed keeps its fair
        // activation, for example. Adopting the target's parameters wholesale
        // in that case gave a deadline thread a window as long as the fair
        // period (10 ms for a 3 ms deadline on Iris), under which it ran at
        // lower urgency than its profile and, as the upstream of a later
        // deadline-to-deadline join, pushed the composed start time past the
        // other node's finish time and left that node ineligible for
        // milliseconds on an idle CPU (b/577229298). Forgoing the charge there
        // costs the upstream's peers at most one capacity over its current
        // activation; the lag accounting in b/574119196 charges it exactly in
        // every case.
        if target.time_slice_ns() == upstream.time_slice_ns()
            && target.finish_time() <= upstream.finish_time()
            && target.time_slice_used_ns() >= upstream.time_slice_used_ns()
        {
            let zero = SchedDuration::from_raw(0);
            let compression_shift = SchedDuration::from(
                upstream_ep.deadline().utilization
                    * (upstream.finish_time() - target.finish_time()),
            );
            let consumed = core::cmp::max(
                target.time_slice_used_ns() - upstream.time_slice_used_ns() - compression_shift,
                zero,
            );
            upstream.set_time_slice_used_ns(core::cmp::min(
                upstream.time_slice_used_ns() + consumed,
                upstream.time_slice_ns(),
            ));
        }

        if pi_target_eligibility_enabled() {
            // Start a new fair activation now so the target does not wait out
            // the remainder of the deadline activation it just handed over
            // before becoming eligible as a fair thread.
            reset_pi_fair_activation(target, ctx());
        } else {
            // TODO(eieio): Just expire the time slice for now. This should actually
            // be split out the same way as for deadline threads.
            target.set_time_slice_used_ns(target.time_slice_ns());
        }
    } else {
        // OK, the target node is still a deadline node. If the upstream node is a
        // fair node, we don't have to do anything at all. A fair node splitting
        // off from a deadline node should not change the deadline node's dynamic
        // parameters. If the upstream fair node is a thread, it is going to
        // arrive in a new scheduler queue Real Soon Now, and have new dynamic
        // parameters computed for it.
        //
        // If both nodes are deadline nodes, then we need to invoke the lag
        // equation in order to figure out what the new time slice remaining and
        // absolute deadlines are.
        if upstream_ep.is_deadline() {
            // Compute the time until absolute deadline of the target and upstream.
            let mono_now = ctx().mono_now;
            let zero = SchedDuration::from_raw(0);
            let target_remaining_period = core::cmp::max(target.finish_time() - mono_now, zero);
            let upstream_remaining_period = core::cmp::max(upstream.finish_time() - mono_now, zero);

            // Figure out what the uncapped utilization of the combined thread
            // would have been based on the utilizations of the target and
            // upstream nodes after the split. It is important when scaling
            // timeslices to be sure that we divide by a utilization value which
            // is the sum of the two (now separated) utilization values.
            let combined_uncapped_utilization =
                target_new_ep.deadline().utilization + upstream_ep.deadline().utilization;
            let upstream_utilization_ratio = SchedUtilization::from(
                upstream_ep.deadline().utilization / combined_uncapped_utilization,
            );

            let new_upstream_remaining_time_slice = SchedDuration::from(
                upstream_utilization_ratio * target.remaining_time_slice_ns()
                    + upstream_ep.deadline().utilization
                        * (upstream_remaining_period - target_remaining_period),
            );

            // TODO(johngro): This also changes when carried lag comes into play.
            let upstream_cap = upstream_ep.deadline().capacity_ns;
            upstream.set_time_slice_ns(upstream_cap);
            upstream.set_time_slice_used_ns(
                upstream_cap - core::cmp::max(new_upstream_remaining_time_slice, zero),
            );

            // TODO(johngro): Fix this. Logically, it is not correct to preserve the
            // abs deadline of the target after the split. The target's bookkeeping
            // should be equivalent to the values which would be obtained by joining
            // all of the threads which exist upstream of this node together.
            // Because of this, our new target finish time should be equal to the
            // min across all finish times immediately upstream of this node.
            //
            // Now handle the target node. We preserve the absolute deadline of the
            // target node before and after the split, so we need to recompute its
            // start time so that the distance between the absolute deadline and the
            // start time is equal to the new relative deadline of the target node.
            target.set_start_time(target.finish_time() - target_new_ep.deadline().deadline_ns);

            // Verify the start/finish times of the target node have the required
            // relationship.
            // TODO(https://fxbug.dev/448121736): Start time == finish time.
            debug_assert_pi_start_before_finish(
                "target_new_ep",
                target,
                target_new_ep.deadline().deadline_ns,
            );

            // The time till absolute deadline of the pre and post split target
            // remains the same, so the ttad contributions to the timeslice
            // remaining simply drop out of the lag equation.
            //
            // Note that fixed point division takes the precision of the assignee
            // into account to provide headroom in certain situations. Use an
            // intermediate with the same fractional precision as the utilization
            // operands before scaling the non-fractional timeslice.
            let target_utilization_ratio = SchedUtilization::from(
                target_new_ep.deadline().utilization / combined_uncapped_utilization,
            );
            let new_target_remaining_time_slice =
                SchedDuration::from(target.remaining_time_slice_ns() * target_utilization_ratio);

            let target_cap = target_new_ep.deadline().capacity_ns;
            target.set_time_slice_ns(target_cap);
            target.set_time_slice_used_ns(
                target_cap - core::cmp::max(new_target_remaining_time_slice, zero),
            );
        }
    }
}

/// Updates a target PI node's dynamic scheduling parameters after a base profile
/// change: a node that becomes or remains deadline gets parameters consistent
/// with the deadline profile, and a node that goes from deadline to fair starts
/// a new fair activation when PI target eligibility is enabled.
fn update_base_profile_changed_dynamic_params<T: PiNodeState>(
    target: &mut T,
    target_old_ep: &EffectiveProfile,
    target_new_ep: &EffectiveProfile,
    ctx: impl FnOnce() -> PiTargetContext,
) {
    // Make sure the start, finish, and time slice parameters are consistent with
    // the bandwidth parameters of the deadline profile. Consistency in fair
    // profiles is handled by `Scheduler::adjust_fair_bandwidth`, except for the
    // deadline-to-fair transition below.
    if target_new_ep.is_deadline() {
        let mono_now = ctx().mono_now;
        let deadline = target_new_ep.deadline();
        let target_relative_start_time = target.finish_time() - deadline.deadline_ns;
        // If either the original profile is fair, or the original profile is deadline and the
        // start_time calculated relative to the target's finish time is in the future, anchor
        // start_time to now to avoid a delay.
        if !target_old_ep.is_fair()
            && target.finish_time() != SchedTime::from_raw(0)
            && target_relative_start_time <= mono_now
        {
            target.set_start_time(target_relative_start_time);
        } else {
            // Carry over the consumed time-slice fraction so that a client cannot force its
            // capacity budget to be reset by transitioning to deadline mid-slice.
            // TODO(https://fxbug.dev/579947706): Extend the debt carryover to inter-slice transitions.
            let zero = SchedDuration::from_raw(0);
            let old_slice = target.time_slice_ns();
            let used_fraction = if old_slice > zero {
                let used = target.time_slice_used_ns().clamp(zero, old_slice);
                SchedUtilization::from(used / old_slice)
            } else {
                SchedUtilization::from_raw(0)
            };
            let used_ns = core::cmp::min(
                deadline.capacity_ns,
                SchedDuration::from(deadline.capacity_ns * used_fraction),
            );
            target.set_start_time(mono_now);
            target.set_finish_time(mono_now + deadline.deadline_ns);
            target.set_time_slice_ns(deadline.capacity_ns);
            target.set_time_slice_used_ns(used_ns);
        }
    } else if target_old_ep.is_deadline() && pi_target_eligibility_enabled() {
        // The target just became a fair node. Start a new fair activation now
        // so that it does not wait out the remainder of its stale deadline
        // activation.
        reset_pi_fair_activation(target, ctx());
    }
}

/// Called when a thread (`upstream`) in a graph whose target is a different
/// `Thread` (`target`) changes its base profile in order to update the target's
/// new effective profile, position in container, and dynamic scheduling
/// parameters.
///
/// # Safety
/// - `upstream` and `target` must point to distinct, valid, initialized `Thread`s whose locks
///   (and the lock of any wait queue `target` is blocked in) are held by an active
///   `ChainLockTransaction`, with no conflicting borrow of either thread's `SchedulerState`.
/// - Interrupts and preemption must be disabled, and no scheduler `queue_lock_` may be held.
unsafe fn pi_upstream_thread_base_profile_changed_thread(
    upstream: *const Thread,
    target: *mut Thread,
) {
    let _trace = local_ktrace_begin_scope!(COMMON, "sched_pi: base profile changed");
    // The base profile of a thread upstream of this target node has changed. We need to
    // do the following:
    //
    // 1) Recompute the target's effective profile.
    // 2) Handle any bookkeeping updates for the scheduler's state, if the target
    //    is a thread which is either RUNNING or READY, and therefore has a
    //    scheduler assigned to it.
    // 3) Handle any updates to the target's dynamic scheduling parameters (e.g.,
    //    start time, finish time, time slice remaining).
    debug_assert!(!core::ptr::eq(upstream, target));
    // SAFETY: `upstream` and `target` are distinct, valid, and locked by the caller with no
    // conflicting `SchedulerState` borrows.
    unsafe {
        (*Thread::scheduler_state_raw(target))
            .effective_profile
            .assert_dirty_state(EffectiveProfile::DIRTY_FLAG_INHERITED_DIRTY);
        (*Thread::scheduler_state_raw(upstream))
            .effective_profile
            .assert_dirty_state(EffectiveProfile::DIRTY_FLAG_CLEAN);
    }
    // SAFETY: `target` is valid and locked (along with any blocking wait queue), interrupts are
    // disabled, no `queue_lock_` is held, and no conflicting `SchedulerState` borrow is live.
    unsafe {
        pi_common_thread(target, |target_state, target_old_ep, target_new_ep, ctx| {
            update_base_profile_changed_dynamic_params(
                target_state,
                target_old_ep,
                target_new_ep,
                || ctx,
            );
        });
    }
}

/// Called when a thread (`upstream`) in a graph whose target is an
/// `OwnedWaitQueue` (`target`) changes its base profile in order to update the
/// target's new effective profile, position in container, and dynamic
/// scheduling parameters.
///
/// # Panics
/// Panics if `target`'s `inherited_scheduler_state_storage` is `None`.
///
/// # Safety
/// - `upstream` must point to a valid, initialized `Thread`, and both `upstream` and `target`
///   must have their locks held by an active `ChainLockTransaction` with preemption disabled.
/// - No conflicting `ChainLockProof` or live borrow of `upstream`'s `SchedulerState` or `target`'s
///   `inherited_scheduler_state_storage` `KCell` or pointed-to `WaitQueueInheritedSchedulerState`
///   may exist across the call.
unsafe fn pi_upstream_thread_base_profile_changed_owq(
    upstream: *const Thread,
    target: &OwnedWaitQueue,
) {
    let _trace = local_ktrace_begin_scope!(COMMON, "sched_pi: base profile changed");
    // SAFETY: `upstream` is valid and locked by the caller with no conflicting `SchedulerState`
    // borrow.
    unsafe {
        (*Thread::scheduler_state_raw(upstream))
            .effective_profile
            .assert_dirty_state(EffectiveProfile::DIRTY_FLAG_CLEAN);
    }
    // SAFETY: `target` is locked by the caller with no conflicting proof or storage borrow.
    unsafe {
        pi_common_owq(
            target,
            |target_iss, target_old_ep, target_new_ep| {
                update_base_profile_changed_dynamic_params(
                    target_iss,
                    target_old_ep,
                    target_new_ep,
                    PiTargetContext::current_detached,
                );
            },
            None,
        );
    }
}

/// Joins an upstream thread to a target thread in the PI graph.
///
/// # Safety
/// - `upstream` and `target` must point to distinct, valid, initialized `Thread`s whose locks
///   (and the lock of any wait queue `target` is blocked in) are held by an active
///   `ChainLockTransaction`, with no conflicting borrow of either thread's `SchedulerState`.
/// - Interrupts and preemption must be disabled, and no scheduler `queue_lock_` may be held.
unsafe fn pi_join_thread_thread(upstream: *const Thread, target: *mut Thread) {
    let _trace = local_ktrace_begin_scope!(COMMON, "sched_pi: join");
    debug_assert!(!core::ptr::eq(upstream, target));
    // SAFETY: `upstream` and `target` are distinct, valid, and locked by the caller with no
    // conflicting `SchedulerState` borrows.
    unsafe {
        (*Thread::scheduler_state_raw(target))
            .effective_profile
            .assert_dirty_state(EffectiveProfile::DIRTY_FLAG_INHERITED_DIRTY);
        (*Thread::scheduler_state_raw(upstream))
            .effective_profile
            .assert_dirty_state(EffectiveProfile::DIRTY_FLAG_CLEAN);
    }
    // SAFETY: `target` and `upstream` are distinct, valid, and locked (along with any blocking
    // wait queue of `target`), interrupts are disabled, no `queue_lock_` is held, and no
    // conflicting `SchedulerState` borrow is live (`upstream_state` and `target_state` belong to
    // distinct threads).
    unsafe {
        pi_common_thread(target, |target_state, target_old_ep, target_new_ep, ctx| {
            let upstream_state = &*Thread::scheduler_state_raw(upstream);
            join_node_to_pi_graph_impl(
                upstream_state,
                target_state,
                target_old_ep,
                target_new_ep,
                || ctx,
            );
        });
    }
}

/// Joins an upstream thread to a target OwnedWaitQueue in the PI graph.
///
/// # Panics
/// Panics if `target`'s `inherited_scheduler_state_storage` is `None`.
///
/// # Safety
/// - `upstream` must point to a valid, initialized `Thread`, and both `upstream` and `target` must
///   have their locks held by an active `ChainLockTransaction` with preemption disabled.
/// - No conflicting `ChainLockProof` or live borrow of `upstream`'s `SchedulerState` or `target`'s
///   `inherited_scheduler_state_storage` `KCell` or pointed-to `WaitQueueInheritedSchedulerState`
///   may exist across the call.
unsafe fn pi_join_thread_owq(upstream: *const Thread, target: &OwnedWaitQueue) {
    let _trace = local_ktrace_begin_scope!(COMMON, "sched_pi: join");
    // SAFETY: `upstream` is valid and locked by the caller with no conflicting `SchedulerState`
    // borrow.
    unsafe {
        (*Thread::scheduler_state_raw(upstream))
            .effective_profile
            .assert_dirty_state(EffectiveProfile::DIRTY_FLAG_CLEAN);
    }
    // SAFETY: `upstream` and `target` are locked with no conflicting proof or borrow;
    // `SchedulerState` and `WaitQueueInheritedSchedulerState` are distinct subobjects on `Thread`,
    // so `upstream_state` never aliases `target_iss`.
    unsafe {
        pi_common_owq(
            target,
            |target_iss, target_old_ep, target_new_ep| {
                let upstream_state = &*Thread::scheduler_state_raw(upstream);
                join_node_to_pi_graph_impl(
                    upstream_state,
                    target_iss,
                    target_old_ep,
                    target_new_ep,
                    PiTargetContext::current_detached,
                );
            },
            None,
        );
    }
}

/// Joins an upstream OwnedWaitQueue to a target thread in the PI graph.
///
/// # Panics
/// Panics if `upstream`'s `inherited_scheduler_state_storage` is `None`.
///
/// # Safety
/// - `target` must point to a valid, initialized `Thread`, and `upstream`, `target`, and any wait
///   queue `target` is blocked in must have their locks held by an active `ChainLockTransaction`.
/// - Interrupts and preemption must be disabled, and no scheduler `queue_lock_` may be held.
/// - No conflicting `ChainLockProof` or live borrow of `target`'s `SchedulerState` or `upstream`'s
///   `inherited_scheduler_state_storage` `KCell` or pointed-to `WaitQueueInheritedSchedulerState`
///   may exist across the call.
unsafe fn pi_join_owq_thread(upstream: &OwnedWaitQueue, target: *mut Thread) {
    let _trace = local_ktrace_begin_scope!(COMMON, "sched_pi: join");
    // SAFETY: `target` is valid and locked by the caller with no conflicting `SchedulerState`
    // borrow.
    unsafe {
        (*Thread::scheduler_state_raw(target))
            .effective_profile
            .assert_dirty_state(EffectiveProfile::DIRTY_FLAG_INHERITED_DIRTY);
    }
    // SAFETY: `upstream` and `target` are valid and locked (along with any blocking wait queue of
    // `target`), interrupts are disabled, no `queue_lock_` is held, and no conflicting proof or
    // borrow is live (`SchedulerState` and `WaitQueueInheritedSchedulerState` are distinct
    // subobjects on `Thread`, so `upstream_iss` never aliases `target_state`).
    unsafe {
        pi_common_thread(target, |target_state, target_old_ep, target_new_ep, ctx| {
            let upstream_iss = owq_inherited_state(upstream).as_ref();
            join_node_to_pi_graph_impl(
                upstream_iss,
                target_state,
                target_old_ep,
                target_new_ep,
                || ctx,
            );
        });
    }
}

/// Joins an upstream OwnedWaitQueue to a target OwnedWaitQueue in the PI graph.
///
/// # Panics
/// Panics if `upstream`'s or `target`'s `inherited_scheduler_state_storage` is `None`.
///
/// # Safety
/// - `upstream` and `target` must refer to distinct `OwnedWaitQueue`s whose locks are both held by
///   an active `ChainLockTransaction` with preemption disabled.
/// - No conflicting `ChainLockProof` or live borrow of either queue's
///   `inherited_scheduler_state_storage` `KCell` or pointed-to `WaitQueueInheritedSchedulerState`
///   may exist across the call.
unsafe fn pi_join_owq_owq(upstream: &OwnedWaitQueue, target: &OwnedWaitQueue) {
    let _trace = local_ktrace_begin_scope!(COMMON, "sched_pi: join");
    debug_assert!(!core::ptr::eq(upstream, target));
    // SAFETY: `upstream` and `target` are distinct locked `OwnedWaitQueue`s with no conflicting
    // proof or borrow; distinct locked queues never share `WaitQueueInheritedSchedulerState`
    // storage, so `upstream_iss` does not alias `target_iss`.
    unsafe {
        pi_common_owq(
            target,
            |target_iss, target_old_ep, target_new_ep| {
                let upstream_iss = owq_inherited_state(upstream).as_ref();
                join_node_to_pi_graph_impl(
                    upstream_iss,
                    target_iss,
                    target_old_ep,
                    target_new_ep,
                    PiTargetContext::current_detached,
                );
            },
            None,
        );
    }
}

/// Splits an upstream thread from a target thread in the PI graph.
///
/// # Safety
/// - `upstream` and `target` must point to distinct, valid, initialized `Thread`s whose locks
///   (and the lock of any wait queue `target` is blocked in) are held by an active
///   `ChainLockTransaction`, with no conflicting borrow of either thread's `SchedulerState`.
/// - Interrupts and preemption must be disabled, and no scheduler `queue_lock_` may be held.
unsafe fn pi_split_thread_thread(upstream: *mut Thread, target: *mut Thread) {
    let _trace = local_ktrace_begin_scope!(COMMON, "sched_pi: split");
    debug_assert!(!core::ptr::eq(upstream, target));
    // SAFETY: `upstream` and `target` are distinct, valid, and locked by the caller with no
    // conflicting `SchedulerState` borrows.
    unsafe {
        (*Thread::scheduler_state_raw(target))
            .effective_profile
            .assert_dirty_state(EffectiveProfile::DIRTY_FLAG_INHERITED_DIRTY);
        (*Thread::scheduler_state_raw(upstream))
            .effective_profile
            .assert_dirty_state(EffectiveProfile::DIRTY_FLAG_CLEAN);
    }
    // SAFETY: `target` and `upstream` are distinct, valid, and locked (along with any blocking
    // wait queue of `target`), interrupts are disabled, no `queue_lock_` is held, and no
    // conflicting `SchedulerState` borrow is live (`upstream_state` and `target_state` belong to
    // distinct threads).
    unsafe {
        pi_common_thread(target, |target_state, target_old_ep, target_new_ep, ctx| {
            let upstream_state = &mut *Thread::scheduler_state_raw(upstream);
            split_node_from_pi_graph_impl(
                upstream_state,
                target_state,
                target_old_ep,
                target_new_ep,
                || ctx,
            );
        });
    }
}

/// Splits an upstream thread from a target OwnedWaitQueue in the PI graph.
///
/// # Panics
/// Panics if `target`'s `inherited_scheduler_state_storage` is `None`.
///
/// # Safety
/// - `upstream` must point to a valid, initialized `Thread`, and both `upstream` and `target` must
///   have their locks held by an active `ChainLockTransaction` with preemption disabled.
/// - No conflicting `ChainLockProof` or live borrow of `upstream`'s `SchedulerState` or `target`'s
///   `inherited_scheduler_state_storage` `KCell` or pointed-to `WaitQueueInheritedSchedulerState`
///   may exist across the call.
unsafe fn pi_split_thread_owq(
    upstream: *mut Thread,
    target: &OwnedWaitQueue,
    old_target_ep: Option<&EffectiveProfile>,
) {
    let _trace = local_ktrace_begin_scope!(COMMON, "sched_pi: split");
    // SAFETY: `upstream` is valid and locked by the caller with no conflicting `SchedulerState`
    // borrow.
    unsafe {
        (*Thread::scheduler_state_raw(upstream))
            .effective_profile
            .assert_dirty_state(EffectiveProfile::DIRTY_FLAG_CLEAN);
    }
    // SAFETY: `upstream` and `target` are locked with no conflicting proof or borrow;
    // `SchedulerState` and `WaitQueueInheritedSchedulerState` are distinct subobjects on `Thread`,
    // so `upstream_state` never aliases `target_iss`.
    unsafe {
        pi_common_owq(
            target,
            |target_iss, target_old_ep, target_new_ep| {
                let upstream_state = &mut *Thread::scheduler_state_raw(upstream);
                split_node_from_pi_graph_impl(
                    upstream_state,
                    target_iss,
                    target_old_ep,
                    target_new_ep,
                    PiTargetContext::current_detached,
                );
            },
            old_target_ep,
        );
    }
}

/// Splits an upstream OwnedWaitQueue from a target thread in the PI graph.
///
/// # Panics
/// Panics if `upstream`'s `inherited_scheduler_state_storage` is `None`.
///
/// # Safety
/// - `target` must point to a valid, initialized `Thread`, and `upstream`, `target`, and any wait
///   queue `target` is blocked in must have their locks held by an active `ChainLockTransaction`.
/// - Interrupts and preemption must be disabled, and no scheduler `queue_lock_` may be held.
/// - No conflicting `ChainLockProof` or live borrow of `target`'s `SchedulerState` or `upstream`'s
///   `inherited_scheduler_state_storage` `KCell` or pointed-to `WaitQueueInheritedSchedulerState`
///   may exist across the call.
unsafe fn pi_split_owq_thread(upstream: &OwnedWaitQueue, target: *mut Thread) {
    let _trace = local_ktrace_begin_scope!(COMMON, "sched_pi: split");
    // SAFETY: `target` is valid and locked by the caller with no conflicting `SchedulerState`
    // borrow.
    unsafe {
        (*Thread::scheduler_state_raw(target))
            .effective_profile
            .assert_dirty_state(EffectiveProfile::DIRTY_FLAG_INHERITED_DIRTY);
    }
    // SAFETY: `upstream` and `target` are valid and locked (along with any blocking wait queue of
    // `target`), interrupts are disabled, no `queue_lock_` is held, and no conflicting proof or
    // borrow is live (`SchedulerState` and `WaitQueueInheritedSchedulerState` are distinct
    // subobjects on `Thread`, so `upstream_iss` never aliases `target_state`).
    unsafe {
        pi_common_thread(target, |target_state, target_old_ep, target_new_ep, ctx| {
            let upstream_iss = owq_inherited_state(upstream).as_mut();
            split_node_from_pi_graph_impl(
                upstream_iss,
                target_state,
                target_old_ep,
                target_new_ep,
                || ctx,
            );
        });
    }
}

/// Splits an upstream OwnedWaitQueue from a target OwnedWaitQueue in the PI graph.
///
/// # Panics
/// Panics if `upstream`'s or `target`'s `inherited_scheduler_state_storage` is `None`.
///
/// # Safety
/// - `upstream` and `target` must refer to distinct `OwnedWaitQueue`s whose locks are both held by
///   an active `ChainLockTransaction` with preemption disabled.
/// - No conflicting `ChainLockProof` or live borrow of either queue's
///   `inherited_scheduler_state_storage` `KCell` or pointed-to `WaitQueueInheritedSchedulerState`
///   may exist across the call.
unsafe fn pi_split_owq_owq(
    upstream: &OwnedWaitQueue,
    target: &OwnedWaitQueue,
    old_target_ep: Option<&EffectiveProfile>,
) {
    let _trace = local_ktrace_begin_scope!(COMMON, "sched_pi: split");
    debug_assert!(!core::ptr::eq(upstream, target));
    // SAFETY: `upstream` and `target` are distinct locked `OwnedWaitQueue`s with no conflicting
    // proof or borrow; distinct locked queues never share `WaitQueueInheritedSchedulerState`
    // storage, so `upstream_iss` does not alias `target_iss`.
    unsafe {
        pi_common_owq(
            target,
            |target_iss, target_old_ep, target_new_ep| {
                let upstream_iss = owq_inherited_state(upstream).as_mut();
                split_node_from_pi_graph_impl(
                    upstream_iss,
                    target_iss,
                    target_old_ep,
                    target_new_ep,
                    PiTargetContext::current_detached,
                );
            },
            old_target_ep,
        );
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

/// Reset this CPU's preemption timer to fire at `deadline`.
///
/// `now` is the time that was latched when the CPU entered the scheduler.
///
/// # Safety
/// Must be called with interrupts disabled.
// Keep out of line so timer/platform programming does not expand `reschedule_common`'s frame.
#[inline(never)]
unsafe fn preempt_reset(now: zx_types::zx_instant_mono_t, deadline: zx_types::zx_instant_mono_t) {
    let _trace = local_ktrace_begin_scope!(
        DETAILED,
        "preempt_reset",
        "now" => now,
        "deadline" => deadline,
    );
    // Setting a preemption time that's prior to the point at which the CPU
    // entered the scheduler indicates at worst a bug, or at best a wasted
    // reschedule.
    //
    // What do we mean by wasted reschedule? When leaving the scheduler, if the
    // preemption timer was set to a point prior to entering the scheduler, it
    // will immediately fire once we've re-enabled interrupts. When it fires,
    // we'll then re-enter the scheduler (provided that preemption is not
    // disabled) without running the current task for any appreciable amount of
    // time. Instead, we should have set the preemption timer to a point that's
    // after the latched entry time and avoided an unnecessary interrupt and trip
    // through the scheduler.
    //
    // TODO(https://fxbug.dev/42182770): For now, simply count the number of times
    // this happens. Once we have eliminated all causes of "preemption time in
    // the past" (whether they are bugs or simply missed optimization
    // opportunities) replace this counter with a `debug_assert!`.
    //
    // Aside from simple bugs, how can we end up with a preemption time that's
    // earlier than the time at which we last entered the scheduler? Consider the
    // case where the current thread, A, is blocking and the run queue contains
    // just one thread, B, that's deadline scheduled and whose finish time has
    // already elapsed. In other words, B's finish time is earlier than the time
    // at which we last entered the scheduler. In this case, we'll end up
    // scheduling B and setting the preemption timer to B's finish time. Longer
    // term, we should consider resetting or reactivating all eligible tasks whose
    // finish times would be earlier than the point at which we entered the
    // scheduler. See also `COUNTER_DEADLINE_PAST`.
    if deadline < now {
        COUNTER_PREEMPT_PAST.add(1);
    }
    // SAFETY: Interrupts are disabled by the caller, and `PerCpu::get_current()` returns the
    // calling CPU's `PerCpu`, so this is the current CPU's timer queue.
    unsafe { PerCpu::get_current().timer_queue.preempt_reset(InstantMono(deadline)) };
}

impl Scheduler {
    /// Updates bandwidth reservation cache and power level control during reschedule.
    ///
    /// # Safety
    ///
    /// - `self` must be the current CPU's `Scheduler` with interrupts disabled and `queue_lock_`
    ///   held **untracked** (via `cpp_scheduler_lock_queue` / `lock_queue` / `QueueLockGuard`, not
    ///   via lockdep-tracked `ksync::lock!`) (`TA_REQ(queue_lock_)`).
    /// - No other scheduler `queue_lock_` or power-controller lock may be held on the current CPU.
    /// - Caller invariants must tolerate `queue_lock_` being temporarily released and re-acquired.
    unsafe fn reschedule_power_control(&self, now: SchedTime, next_is_idle: bool) {
        // SAFETY: `self`'s `queue_lock_` is held by the caller.
        if unsafe { self.power_level_control_is_enabled() } {
            // After the current thread has been potentially removed from this
            // scheduler, clear or prune the bandwidth demand cache and re-evaluate the
            // current power level.
            // SAFETY:
            // - `self`'s `queue_lock_` is held by the caller, satisfying the `# Safety`
            //   preconditions of `critical_deadline_queue()` and `deadline_queue()`.
            // - `self.state` holds initialized `RunQueue` fields, and `queue_lock_` prevents
            //   concurrent mutation or `&mut RunQueue` aliasing while dereferencing those
            //   pointers to `&RunQueue` for `is_empty()`.
            let clear_cache = unsafe {
                next_is_idle
                    && (*self.critical_deadline_queue()).is_empty()
                    && (*self.deadline_queue()).is_empty()
            };
            // SAFETY: `self`'s `queue_lock_` is held exclusively, synchronizing access
            // to `bandwidth_reservation_cache`.
            let utilization_to_remove = unsafe {
                let cache = &mut (*self.state.get()).bandwidth_reservation_cache;
                let removed = if clear_cache { cache.clear() } else { cache.prune(now) };
                if removed > SchedUtilization::from_raw(0) {
                    self.export_reservation_tids();
                }
                removed
            };
            if utilization_to_remove > SchedUtilization::from_raw(0) {
                local_ktrace_instant!(
                    QUEUE,
                    "clear/prune",
                    "utilization_to_remove" => utilization_to_remove,
                );
                // SAFETY: `self`'s `queue_lock_` is held.
                unsafe {
                    self.update_total_deadline_utilization(SchedUtilization::from_raw(
                        -utilization_to_remove.raw_value(),
                    ));
                }
            }

            // Expire variable demand reservations. These are pruned by time only, never cleared
            // on idle: carrying a periodic thread's demand across the idle gap between its jobs
            // is their purpose. The cache keeps its own total, so only the exported values need
            // refreshing when something expired.
            // SAFETY: `self`'s `queue_lock_` is held exclusively.
            let variable_expired =
                unsafe { (*self.state.get()).variable_reservation_cache.prune(now) };
            if variable_expired > SchedUtilization::from_raw(0) {
                // SAFETY: `self`'s `queue_lock_` is held.
                unsafe { self.trace_fair_demand() };
            }

            // SAFETY: Caller guarantees `self`'s `queue_lock_` is held untracked with interrupts
            // disabled, no other `queue_lock_` or power-controller lock is held on the current CPU,
            // and caller invariants tolerate `queue_lock_` being temporarily released and
            // re-acquired by `send_pending_power_level_request`.
            unsafe {
                // Evaluate changing the processing rate when the required utilization
                // moves outside the bounds of the current power level. All of the
                // processors in the same domain must be re-evaluated to determine whether
                // an actual rate change should occur.
                self.power_level_control_reevaluate_if_needed();

                // Send a pending power level request before updating the processing rate.
                //
                // WARNING: This call temporarily drops the queue lock when calling the
                // fast-path power level controller. Do not split updates to different
                // values across this call that need to be coherently read from another CPU
                // and synchronized using the queue lock. Doing so creates an incomplete
                // critical section that can result in incoherent reads of the values
                // updated in different acquisitions of the queue lock.
                let reschedule_mask = self.send_pending_power_level_request();
                if reschedule_mask != 0 {
                    // Reschedule the other CPUs affected by the power level change. The
                    // current CPU is filtered out by `mp::reschedule`.
                    super::mp::reschedule(reschedule_mask, 0);
                }
            }
        }
    }

    /// Computes the next preemption time for `result.next_thread`.
    ///
    /// # Safety
    /// The caller must ensure `self`'s `queue_lock_` and `next_thread`'s lock are
    /// held (`TA_REQ(queue_lock_, next_thread->get_lock())`), `current_thread` is a
    /// valid `Thread` pointer, and `result` was produced by
    /// `reschedule_common_helper` for this reschedule.
    unsafe fn calculate_preemption_time(
        &self,
        current_thread: *mut Thread,
        result: &RustRescheduleResult,
        now: SchedTime,
        processing_rate_updated: bool,
    ) -> SchedTime {
        let next_thread = result.next_thread;
        // SAFETY: `next_thread` is valid.
        let next_state_ptr = unsafe { Thread::scheduler_state_raw(next_thread) };
        let next_is_idle = result.next_is_idle;
        let timeslice_expired = result.timeslice_expired;

        // SAFETY: `queue_lock_` is held and `next_thread` was selected to run on this CPU.
        unsafe { self.update_fair_starvation_clock(now, next_thread, next_is_idle) };

        // Each path below must set the preemption time.
        // TODO(eieio): Debug assert that the value set is >= now.
        let mut preemption_time_ns;

        if next_is_idle {
            let _trace_stop_preemption = local_ktrace_begin_scope!(DETAILED, "idle");
            // SAFETY: `next_thread`'s lock and `queue_lock_` are held.
            let target = unsafe {
                (*next_state_ptr).last_started_running = now;

                // If there are no tasks to run in the future or there is idle/power work to
                // perform, disable the preemption timer. Otherwise, set the preemption
                // time to the earliest eligible time.
                let target = if self.has_pending_power_work() {
                    SchedTime::from_raw(zx_types::ZX_TIME_INFINITE)
                } else {
                    self.get_next_eligible_time()
                };
                self.set_target_preemption_time_ns(target);
                target
            };
            preemption_time_ns = target;
        } else if timeslice_expired || current_thread != next_thread {
            let trace_start_preemption = local_ktrace_begin_scope!(DETAILED, "next_slice");

            // Re-compute the time slice and ideal preemption time for the new thread
            // based on the latest state.
            // SAFETY: `next_thread`'s lock and `queue_lock_` are held.
            let target = unsafe {
                let target = self.next_thread_timeslice(next_thread, now);
                self.set_target_preemption_time_ns(target);
                // Update the incoming thread's runtime stats to record the amount of time
                // that it spent in the run queue when switching to a different thread.
                if current_thread != next_thread {
                    Thread::update_runtime_stats_ptr(next_thread, (*next_state_ptr).state);
                }
                (*next_state_ptr).last_started_running = now;
                self.set_start_of_current_time_slice_ns(now);
                self.set_scheduled_weight_total(self.weight_total());
                target
            };

            // Adjust the preemption time to account for a deadline thread becoming
            // eligible before the current time slice expires.
            // SAFETY: `next_thread`'s lock and `queue_lock_` are held.
            preemption_time_ns = unsafe {
                if (*next_state_ptr).effective_profile.is_fair() {
                    self.clamp_fair_to_deadline(target, now)
                } else {
                    self.clamp_deadline_to_relief(
                        self.clamp_to_earlier_deadline(target, next_thread),
                        now,
                    )
                }
            };
            debug_assert!(preemption_time_ns <= target);

            ktrace::end_scope!(
                trace_start_preemption,
                "preemption_time" => preemption_time_ns,
                "target preemption time" => target,
            );

            // Emit a flow end event to match the flow begin event emitted when the
            // thread was enqueued. Emitting in this scope ensures that thread just
            // came from the run queue (and is not the idle thread).
            // SAFETY: `next_thread` is valid and its lock is held.
            let (flow_id, tid) =
                unsafe { ((*next_state_ptr).flow_id, Thread::tid_ptr(next_thread)) };
            local_ktrace_flow_end!(
                FLOW,
                "sched_latency",
                flow_id,
                "tid" => tid,
            );
        } else {
            let trace_continue = local_ktrace_begin_scope!(DETAILED, "continue");
            debug_assert_eq!(current_thread, next_thread);

            // Update the target preemption time for consistency with the updated CPU
            // processing rate.
            // TODO(eieio): Eventually update the effective bandwidth for all threads.
            // SAFETY: `next_thread`'s lock and `queue_lock_` are held.
            unsafe {
                if processing_rate_updated && (*next_state_ptr).effective_profile.is_deadline() {
                    let target = self.next_thread_timeslice(next_thread, now);
                    self.set_target_preemption_time_ns(target);
                }
            }

            // The current thread should continue to run. A throttled deadline thread
            // might become eligible before the current time slice expires. Figure out
            // whether to set the preemption time earlier to switch to the newly
            // eligible thread.
            //
            // The preemption time should be set earlier when either:
            //   * Current is a fair thread and a deadline thread will become eligible
            //     before its time slice expires.
            //   * Current is a deadline thread and a deadline thread with an earlier
            //     deadline will become eligible before its time slice expires.
            //
            // Note that the target preemption time remains set to the ideal
            // preemption time for the current task, even if the preemption timer is set
            // earlier. If a task that becomes eligible is stolen before the early
            // preemption is handled, this logic will reset to the original target
            // preemption time.
            // SAFETY: `next_thread`'s lock and `queue_lock_` are held.
            let target = unsafe { self.target_preemption_time_ns() };
            // SAFETY: `next_thread`'s lock and `queue_lock_` are held.
            preemption_time_ns = unsafe {
                if (*next_state_ptr).effective_profile.is_fair() {
                    self.clamp_fair_to_deadline(target, now)
                } else {
                    self.clamp_deadline_to_relief(
                        self.clamp_to_earlier_deadline(target, next_thread),
                        now,
                    )
                }
            };
            debug_assert!(preemption_time_ns <= target);

            ktrace::end_scope!(
                trace_continue,
                "preemption_time" => preemption_time_ns,
                "target preemption time" => target,
            );
        }

        // Make sure the bandwidth demand cache will get pruned if there are
        // remaining valid entries.
        // SAFETY: `self`'s `queue_lock_` is held.
        if unsafe { self.power_level_control_is_enabled() } {
            // SAFETY: `self`'s `queue_lock_` is held exclusively.
            preemption_time_ns = unsafe {
                let state = self.state.get();
                let clamped = (*state)
                    .bandwidth_reservation_cache
                    .clamp_to_next_finish_time(preemption_time_ns);
                // Variable reservations must expire on time even while this CPU is idle, since an
                // unexpired reservation keeps the domain's processing rate up.
                (*state).variable_reservation_cache.clamp_to_next_finish_time(clamped)
            };
        }

        debug_assert_ne!(preemption_time_ns, SchedTime::min());
        preemption_time_ns
    }

    /// Completes the post-context-switch lock handoff on the current CPU.
    ///
    /// # Safety
    /// - Interrupts must be disabled on the current CPU.
    /// - An active `ChainLockTransaction` on the current CPU must hold both
    ///   `previous_thread`'s lock and `current_thread`'s lock with the reserved
    ///   scheduler token (`TA_REQ(chainlock_transaction_token)`,
    ///   `TA_REL(previous_thread()->get_lock())`).
    /// - `saved_state` must belong to a live, stack-pinned `ChainLockTransaction`
    ///   on `current_thread`'s stack.
    unsafe fn lock_handoff_internal(saved_state: &SavedState, current_thread: *mut Thread) {
        debug_assert!(crate::arch_rs::ints_disabled());
        // SAFETY: Interrupts are disabled, so `curr_cpu_num()` is stable and its
        // `Scheduler` is initialized.
        let scheduler = unsafe { scheduler_get(crate::arch_rs::curr_cpu_num()) };
        // SAFETY: Interrupts are disabled and `scheduler` is the current CPU's
        // initialized `Scheduler`. `previous_thread` is only accessed on the local
        // CPU with interrupts disabled, so a relaxed load + store suffices without
        // an atomic RMW.
        let previous_thread = unsafe {
            let prev = (*(*scheduler).state.get())
                .previous_thread
                .load(core::sync::atomic::Ordering::Relaxed);
            (*(*scheduler).state.get())
                .previous_thread
                .store(core::ptr::null_mut(), core::sync::atomic::Ordering::Relaxed);
            prev
        };
        debug_assert!(!previous_thread.is_null());

        // SAFETY: The caller guarantees that an active `ChainLockTransaction` holds
        // both `previous_thread`'s lock and `current_thread`'s lock with the
        // reserved token, and that `saved_state` belongs to a live, stack-pinned
        // `ChainLockTransaction` on `current_thread`'s stack.
        unsafe {
            let token = ChainLockTransaction::assert_active();
            let prev_lock = thread_get_lock(previous_thread);
            (*prev_lock).assert_acquired(&token);
            ChainLockTransaction::active_ref(&token).assert_num_locks_held(2);
            ChainLockTransaction::restore_state(*saved_state);
            let curr_lock = thread_get_lock(current_thread);
            (*curr_lock).sync_token(&token);
            (*prev_lock).sync_token(&token);
            (*prev_lock).release(&token);
        }
    }

    /// Performs the architecture and VMM context switch from `current_thread` to
    /// `next_thread` and completes the lock handoff when `current_thread` resumes.
    ///
    /// # Safety
    /// - `self` must be the current CPU's `Scheduler`, with interrupts disabled,
    ///   `queue_lock_` unlocked, and the calling CPU's kernel architectural and
    ///   per-CPU state initialized.
    /// - `current_thread` and `next_thread` must be distinct (`current_thread !=
    ///   next_thread`) pointers to live, valid `Thread`s whose locks are both held
    ///   by the active `ChainLockTransaction` on the current CPU using the reserved
    ///   scheduler token (`saved_state`), with no conflicting `ChainLockProof` or
    ///   live borrow of `current_thread`'s lock-protected state.
    /// - `current_thread` must be the calling CPU's current thread, and `next_thread`
    ///   must be ready to run (not running on any CPU) with a valid initialized
    ///   `ArchThread` (valid saved context-switch stack frame, extended/FPU/vector
    ///   state, canonical segment bases, and validated debug state) and remain live
    ///   for as long as it is installed as the calling CPU's current thread.
    /// - `saved_state` must refer to a `ChainLockTransaction` pinned on
    ///   `current_thread`'s stack across the context switch.
    unsafe fn context_switch(
        &self,
        current_thread: *mut Thread,
        next_thread: *mut Thread,
        saved_state: &SavedState,
        end_inner_trace: Option<ktrace::KTraceScope<'static, 0>>,
        end_outer_trace: Option<&mut dyn ktrace::ErasedScope>,
    ) {
        // SAFETY: Both `current_thread` and `next_thread` are valid and locked by
        // the caller, and interrupts are disabled on `self`'s CPU.
        let (current_aspace, next_aspace) = unsafe {
            // Trace the activation of the next thread before context switching.
            sched_trace_context_switch(current_thread, next_thread, self.this_cpu());

            // We invoke the context switch functions before context switching, so that
            // they have a chance to correctly perform the actions required. Doing so
            // after context switching may lead to an invalid CPU state.
            Thread::call_context_switch_fn_locked_ptr(current_thread);
            Thread::call_context_switch_fn_locked_ptr(next_thread);

            // Notes about Thread aspace rules:
            //
            // Typically, it is only safe for the current thread to access its aspace
            // member directly, as only a running thread can change its own aspace, and
            // if a thread is running, then its process must also be alive and therefore
            // its aspace must also be alive.
            //
            // Context switching is a bit of an edge case. The current thread is
            // becoming the next thread. Both aspaces must still be alive (even if the
            // current thread is in the process of becoming rescheduled for the very
            // last time as it exits), and neither one can change its own aspace right
            // now (they are not really running).
            //
            // Because of this, it should be OK for us to directly access the aspaces
            // during the context switch, without needing to either check the thread's
            // state, or add any references to the VmAspace object.
            (
                super::thread::active_aspace(current_thread),
                super::thread::active_aspace(next_thread),
            )
        };
        if current_aspace != next_aspace {
            // SAFETY: Interrupts are disabled, and `current_aspace != next_aspace`. A running
            // thread's `Thread::aspace` is the user address space loaded in hardware (kept so by
            // `vmm::set_active_aspace` and by this switch), so `current_aspace` is loaded on this
            // CPU and kept alive across its final switch (see `Thread::aspace` rule #6).
            // `next_thread`'s process (or, for a kernel thread, the caller that attached the
            // aspace) keeps `next_aspace` initialized (`Type::User` or `Type::LowKernel`) and
            // alive while it is loaded, i.e. until the next switch away from `next_thread`. Both
            // references are only used for the duration of the call.
            unsafe {
                crate::vm::vmm::context_switch(current_aspace.as_ref(), next_aspace.as_ref());
            }
        }

        super::stats::inc_context_switches();

        // Prevent the scheduler durations from spanning the context switch.
        // Some context switches do not resume within this method on the other
        // thread, which results in unterminated durations. All of the callers
        // with durations tail-call this method, so terminating the duration
        // here should not cause significant inaccuracy of the outer duration.
        // The inner scope is owned and ends on drop; the outer scope is owned by the
        // C++ caller and ended through its erased callback.
        drop(end_inner_trace);
        if let Some(scope) = end_outer_trace {
            scope.end();
        }

        if SCHEDULER_QUEUE_TRACING_ENABLED {
            let arg0: u64 = 0;
            let arg1: u64 = core::cmp::min(self.this_cpu() as u64, 0xF) << 16;
            ktrace::cpu_instant!(
                "kernel:probe",
                "tqe_afinish",
                "arg0" => arg0,
                "arg1" => arg1,
            );
        }

        // SAFETY: Interrupts are disabled, `self` is the current CPU's `Scheduler` with
        // initialized per-CPU and kernel architectural state, `current_thread` (this
        // CPU's current thread, with no conflicting `ChainLockProof` or live borrow of
        // its lock-protected state) and `next_thread` (distinct, not running on any CPU,
        // with a valid initialized `ArchThread`, and remaining live while installed as
        // current thread) are both locked with the reserved scheduler token saved in
        // `saved_state`. After `crate::arch_rs::arch_context_switch` returns on
        // `current_thread`'s stack, `current_thread` is a valid non-null pointer to the
        // newly switched-to live current thread with interrupts disabled (guaranteeing
        // exclusive access to its `rseq_accessor_`), and `Self::lock_handoff_internal`
        // looks up the new CPU's `Scheduler` rather than using `self` or `next_thread`.
        unsafe {
            // Time for the context switch. Before actually performing the switch,
            // record the current thread as the "previous thread" for the next thread
            // becoming scheduled. The next thread needs to know which thread preceded
            // it in order to drop its lock before unwinding, and our current stack is
            // not going to be available to it.
            debug_assert!(
                (*self.state.get())
                    .previous_thread
                    .load(core::sync::atomic::Ordering::Relaxed)
                    .is_null()
            );
            (*self.state.get())
                .previous_thread
                .store(current_thread, core::sync::atomic::Ordering::Relaxed);
            crate::arch_rs::arch_context_switch(current_thread, next_thread);

            // We made it to the other side of the switch. We have switched stacks, so
            // the local variable meanings have become redefined.
            //
            // ++ The value of `current_thread` after the context switch is the value of
            //    `next_thread` before the switch.
            // ++ The value of `next_thread` after the context switch is the thread that
            //    the new `current_thread` context-switched to the last time it ran
            //    through here. We don't even know if this thread exists now, so its
            //    value is junk.
            // ++ The value of `current_thread` before the switch has been stashed in
            //    this scheduler's `previous_thread` member.

            // If the new current thread has a restartable sequence registered, we
            // need to signal the thread to check for the restartable sequence before
            // it returns to userspace.
            ThreadPtr::from_raw(current_thread)
                .unwrap_unchecked()
                .signal_check_restartable_sequence_if_needed();

            // We need to drop the old current thread's lock, while continuing to hold
            // the new current thread's lock as we unwind.
            // `Self::lock_handoff_internal` will take care of dropping the previous
            // `current_thread`'s lock.
            Self::lock_handoff_internal(saved_state, current_thread);
        }
    }

    /// Common logic for reschedule API.
    ///
    /// # Safety
    /// The caller must ensure that:
    /// - `self` is the current CPU's `Scheduler` with interrupts disabled and
    ///   `queue_lock_` not held (`TA_EXCL(queue_lock_)`).
    /// - `current_thread` is the current CPU's active thread (`current_get()`),
    ///   and its lock is the only lock held by an active, finalized
    ///   `ChainLockTransaction`
    ///   (`TA_REQ(chainlock_transaction_token, current_thread->get_lock())`), with
    ///   no conflicting `ChainLockProof` or live borrow of `current_thread`'s
    ///   lock-protected state.
    unsafe fn reschedule_common(
        &self,
        current_thread: *mut Thread,
        end_outer_trace: Option<&mut dyn ktrace::ErasedScope>,
    ) {
        let mut trace = local_ktrace_begin_scope!(DETAILED, "reschedule_common");
        debug_assert_eq!(current_thread, super::thread::current_get());
        let current_cpu = crate::arch_rs::curr_cpu_num();
        debug_assert_eq!(current_cpu, self.this_cpu());

        // No spinlocks should be held as we come into a reschedule operation. Only
        // the current thread's lock should be held.
        debug_assert_eq!(crate::arch_rs::ops::num_spinlocks_held(), 0);
        debug_assert!(!crate::arch_rs::blocking_disallowed());

        // SAFETY: The caller guarantees an active `ChainLockTransaction` on the
        // current CPU.
        let token = unsafe { ChainLockTransaction::assert_active() };
        ChainLockTransaction::active_ref(&token).assert_num_locks_held(1);
        super::stats::inc_reschedules();

        // Prepare for rescheduling by backing up the chain lock context and switching
        // to the special "sched token" which we use during reschedule operations in
        // order to guarantee that we will win arbitration with other active
        // transactions which are not reschedule operations. We will restore this
        // context at the end of the operation (whether we context switched or not).
        let saved_state = ChainLockTransaction::save_state_and_use_reserved_token(&token);
        // SAFETY: `current_thread` is valid and its lock is held by the active
        // transaction, which now uses the reserved token.
        let curr_lock = unsafe {
            let curr_lock = thread_get_lock(current_thread);
            (*curr_lock).sync_token(&token);
            curr_lock
        };

        // Process all threads in the `save_state_list`. We do this before performing any
        // other reschedule operation.
        // SAFETY: Interrupts are disabled, `queue_lock_` is not held, and the active
        // transaction holds the reserved scheduler token.
        unsafe {
            self.process_save_state_list();
        }

        let sched_ptr = self as *const Scheduler as *mut Scheduler;
        // SAFETY: `sched_ptr` is valid, interrupts are disabled, and `queue_lock_` is
        // not currently held.
        unsafe {
            cpp_scheduler_lock_queue(sched_ptr);
        }

        // Sample the current time after acquiring the queue lock to avoid large skews
        // between accounting based on now and trace events that should occur
        // approximately now.
        let now_ticks = sample_mono_time_and_boot_ticks();
        let now = now_ticks.mono_time;
        let boot_ticks = now_ticks.boot_ticks;

        // SAFETY: `self`'s `queue_lock_` and `current_thread`'s lock are held with the
        // reserved scheduler token.
        let result = unsafe { self.reschedule_common_helper(current_thread, now, boot_ticks) };

        let next_thread = result.next_thread;
        let (curr_is_idle, next_is_idle) = (result.curr_is_idle, result.next_is_idle);
        // SAFETY: `self` is the current CPU's `Scheduler` with interrupts disabled, `queue_lock_`
        // is held untracked (acquired via `cpp_scheduler_lock_queue` above), no other `queue_lock_`
        // or power-controller lock is held on the current CPU (`num_spinlocks_held() == 0` on
        // entry), and `reschedule_common` tolerates `queue_lock_` being temporarily released and
        // re-acquired before updating the processing rate and CPU stats below.
        unsafe {
            self.reschedule_power_control(now, next_is_idle);
        }

        // Update the current processing rate only after any uses in the reschedule
        // path above to ensure the scale is applied consistently over the interval
        // between reschedules (i.e. not earlier than the requested update).
        //
        // Updating the processing rate also results in updating the target preemption
        // time below when the current thread is deadline scheduled.
        //
        // TODO(eieio): Shed load when total utilization is above the processing rate.
        // SAFETY: `self`'s `queue_lock_` is held.
        let (previous_processing_rate, processing_rate_updated) =
            unsafe { (self.processing_rate(), self.update_processing_rate(boot_ticks)) };

        // CRITICAL: Maintain Coherency of Idle and Busy States
        //
        // Apply the following rules:
        //
        //   2. Transition Update: If the CPU's idle state changes, upon re-acquiring
        //      the lock, stats MUST be updated again using FRESH time samples.
        //   3. Processing Rate Update: If the CPU's processing rate changes, upon
        //      re-acquiring the lock, stats MUST be updated again using FRESH time
        //      samples.
        //
        // See `update_cpu_stats_segment` for the full set of coherency rules.
        //
        // The queue lock has been released and re-acquired one or more times, each of
        // which may have been interposed by another CPU sampling the critical values
        // and forward projecting idle or normalized busy time. If there is transition
        // to/from idle or the processing rate changed while non-idle, advance the CPU
        // stats to cover the segment since the initial update.
        self.set_idle(next_is_idle);
        if next_is_idle != curr_is_idle || (!curr_is_idle && processing_rate_updated) {
            // SAFETY: `queue_lock_` is held.
            unsafe {
                self.update_cpu_stats_segment(
                    sample_mono_time(),
                    Self::to_cpu_stats_segment_type(curr_is_idle),
                    previous_processing_rate,
                );
            }
        }

        // SAFETY: `queue_lock_` and `next_thread`'s lock are held, and the state
        // pointer and idle flag were latched from `next_thread` by the helper.
        let preemption_time_ns = unsafe {
            self.calculate_preemption_time(current_thread, &result, now, processing_rate_updated)
        };
        // SAFETY: Interrupts are disabled on `current_cpu`.
        unsafe {
            preempt_reset(now.raw_value(), preemption_time_ns.raw_value());
        }

        // Assert that there is no path beside running the idle thread can leave the
        // preemption timer unarmed. However, the preemption timer may or may not be
        // armed when running the idle thread.
        // SAFETY: Interrupts are disabled on `current_cpu`, and `PerCpu::get_current()` returns
        // the calling CPU's `PerCpu`, so this is the current CPU's timer queue.
        debug_assert!(next_is_idle || unsafe { PerCpu::get_current().timer_queue.preempt_armed() });

        // Almost done, we need to handle the actual context switch (if any).
        if result.need_context_switch {
            // SAFETY: Both `current_thread` and `next_thread` are locked, and
            // `queue_lock_` is held prior to `cpp_scheduler_unlock_queue`.
            unsafe {
                local_ktrace_instant!(
                    DETAILED,
                    "switch_threads",
                    "total threads" => self.runnable_task_count(),
                    "total weight" => self.weight_total().raw_value(),
                    "current thread time slice" =>
                        (*Thread::scheduler_state_raw(current_thread)).remaining_time_slice_ns(),
                    "next thread time slice" =>
                        (*Thread::scheduler_state_raw(next_thread)).remaining_time_slice_ns(),
                );
                self.trace_thread_queue_event(ktrace::intern_string!("tqe_astart"), next_thread);
                // Release queue lock before context switching.
                cpp_scheduler_unlock_queue(sched_ptr);

                // Finish the migration of the current thread, if pending.
                if result.current_is_migrating {
                    let target_cpu =
                        Self::find_active_scheduler_for_thread(current_thread, |thread, target| {
                            // The target can be this CPU: an affinity migration whose
                            // soft-affinity targets deactivated in the meantime falls back to
                            // hard affinity, and a demand-driven migration can find the larger
                            // CPU it was aiming for filled up. The thread is then simply
                            // re-inserted here and runs after the next reschedule.
                            target.insert(now, thread, Placement::Migration);
                        });
                    if target_cpu == current_cpu {
                        // The thread stayed on `current_cpu`: skip `MigrateStage::Save`, and
                        // send a self-IPI (`mp::reschedule` masks out the local CPU) so
                        // `current_cpu` re-evaluates its run queue after the context switch
                        // below.
                        super::mp::reschedule_self();
                    } else {
                        Thread::call_migrate_fn_locked_ptr(current_thread, MigrateStage::Save);
                        super::mp::reschedule(cpu_num_to_mask(target_cpu), 0);
                    }
                }
            }

            // SAFETY: `self` is `current_cpu`'s `Scheduler` with interrupts disabled,
            // `queue_lock_` unlocked above, and kernel/per-CPU architectural state
            // initialized; `current_thread` (`current_get()`, with no conflicting
            // `ChainLockProof` or live borrow of its lock-protected state) and
            // `next_thread` (distinct runnable/idle thread selected by
            // `reschedule_common_helper`, not running on any CPU, with a valid
            // initialized `ArchThread`, remaining live while installed as current
            // thread) are both locked under `saved_state` (pinned on `current_thread`'s
            // stack).
            unsafe {
                self.context_switch(
                    current_thread,
                    next_thread,
                    &saved_state,
                    trace.take(),
                    end_outer_trace,
                );
            }
        } else {
            // Restore the transaction state and drop the queue lock before unwinding.
            // SAFETY: `saved_state` is valid, `curr_lock` is held, and `queue_lock_` is
            // held on `sched_ptr`.
            unsafe {
                ChainLockTransaction::restore_state(saved_state);
                (*curr_lock).sync_token(&token);
                cpp_scheduler_unlock_queue(sched_ptr);
            }
        }
    }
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

/// Releases the lock held by the previous and current threads after a context
/// switch. This must be called by trampoline routines at some point before
/// jumping to the current thread's entry point.
///
/// # Safety
/// Must be called on thread trampoline entry with interrupts disabled and an
/// active `ChainLockTransaction` holding both `previous_thread`'s and
/// `current_thread`'s locks with the reserved scheduler token.
pub(crate) unsafe fn trampoline_lock_handoff() {
    // SAFETY: The thread trampoline runs with the transaction registered by the
    // reschedule that switched to this thread.
    let token = unsafe { ChainLockTransaction::assert_active() };

    // Construct the fake chainlock transaction we will be restoring. It should:
    //
    // 1) Not attempt to register itself with the per-cpu data structure. There
    //    should already be a registered CLT, and attempting to instantiate a new
    //    one using the typical constructor would trigger an ASSERT. This should
    //    look like a transaction which had been sitting on a stack, but swapped
    //    out using `save_state_and_use_reserved_token` at some point in the past.
    // 2) Report that there are currently two locks held (because there are).
    //    We have the previously running thread's lock, and the current (new)
    //    thread's lock held (obtained by `Scheduler::reschedule_common`).
    // 3) Report that the transaction has been finalized, as it would have been
    //    had we come in via `Scheduler::reschedule_common`.
    let tx = ChainLockTransaction::new_unregistered(clt_tag!("Trampoline"), 2, true);

    // Assert that the current thread's lock was "acquired" here. It was
    // actually acquired during the context switch from
    // `Scheduler::reschedule_common`, but we now need to release it before letting
    // the new thread run. The currently registered CLT should be using the
    // scheduler token that was used to acquire the new thread's lock during
    // `Scheduler::reschedule_common`.
    let current_thread = super::thread::current_get();
    // SAFETY: `current_thread` is valid and its lock is held by the active
    // `ChainLockTransaction` with the reserved scheduler token.
    let curr_lock = unsafe { thread_get_lock(current_thread) };
    // SAFETY: `curr_lock` is valid and held by the active transaction.
    unsafe {
        (*curr_lock).assert_acquired(&token);
    }

    // Now perform our lock handoff. This will release our previous
    // thread's lock, and restore the transaction we just instantiated as
    // the active transaction, and replace the current thread's lock's
    // token with the new non-scheduler token.
    let saved_state = tx.save_state_initial(&token);
    // SAFETY: `tx` stays at this stack address (it is not moved after
    // `save_state_initial`), interrupts are disabled, and both `previous_thread`'s
    // and `current_thread`'s locks are held with the reserved token.
    unsafe {
        Scheduler::lock_handoff_internal(&saved_state, current_thread);

        // Finally, we just need to release the current thread's lock and we
        // are finished.
        (*curr_lock).release(&token);
    }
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
pub unsafe fn unblock_common(
    thread: *mut Thread,
    now: SchedTime,
    unblock_type: UnblockType,
) -> RescheduleTargets {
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

/// Margin by which a candidate's projected deficit must improve on the current target's for
/// the difference to count, as a fraction of one CPU (2^-7, about 0.8%). Keeps CPU selection
/// from reacting to noise in the demand estimates, and from leaving a cluster for a negligible
/// gain. Must exceed the truncation error of `K_RECIPROCAL_DEFAULT_FAIR_PERIOD` (about 0.35%)
/// and be smaller than `DEMAND_MIGRATION_EPSILON`, so that a thread marked for demand-driven
/// migration shows a real deficit on CPUs of the class it is leaving.
const PLACEMENT_DEFICIT_MARGIN: SchedUtilization = SchedUtilization::from_raw(1 << 24);

/// Margin by which a fair thread's projected share on an idle CPU in another cluster must
/// exceed its projected share where it is queued for that CPU to steal it, as a fraction of
/// one CPU (2^-4, about 6%). Approximates the cost of losing cache affinity when crossing
/// clusters; same-cluster steals are not subject to it.
const STEAL_SHARE_MARGIN: SchedUtilization = SchedUtilization::from_raw(1 << 27);

/// Margin within which two candidates' projected fair headroom is treated as equal when
/// ordering them for a fair thread with variable demand placement enabled, as a fraction of one
/// CPU (2^-4, about 6%). Headroom includes the capacity the candidate's other fair threads leave
/// unused, which is the complement of a sum of runtime estimates; for threads that run in brief
/// bursts between blocking (IPC servers and clients) those estimates are tiny and change on
/// every activation, so busy CPUs differ in headroom by noise. Without the margin the strictly
/// best candidate wins and the thread lands on a different busy CPU almost every wakeup, losing
/// the cache affinity that an exact tie would have preserved (the last CPU is evaluated first).
const PLACEMENT_HEADROOM_MARGIN: SchedUtilization = SchedUtilization::from_raw(1 << 27);

/// Returns true if a candidate is available to a fair thread: it is idle, or its projected fair
/// `headroom` for the thread covers the thread's demand. A thread whose demand is not yet known
/// (zero estimate, or variable demand placement disabled) is taken as needing
/// `PLACEMENT_UNKNOWN_DEMAND_FLOOR` rather than nothing; a thread whose demand is known to be
/// light keeps its own figure, so a small core that can supply it is not ruled out. Used by the
/// `headroom` placement affinity policy; false for deadline threads.
fn fair_candidate_available(
    is_idle: bool,
    headroom: SchedUtilization,
    demand: &ThreadDemand,
) -> bool {
    let required = if demand.woken_thread_variable_utilization == SchedUtilization::from_raw(0) {
        PLACEMENT_UNKNOWN_DEMAND_FLOOR
    } else {
        demand.woken_thread_variable_utilization
    };
    is_idle || (demand.is_fair && headroom >= required)
}

/// Returns the processing rate a fair thread of weight `weight` with estimated demand `demand`
/// can expect on a CPU with maximum rate `max_rate`, whose runnable fair threads have total
/// weight `fair_weight_total`, whose constant (deadline) demand is `deadline_utilization`,
/// and whose other fair threads currently consume `fair_utilization` (when known).
///
/// Weighted fair sharing entitles the thread to its weight's share of the capacity left after
/// constant demand, squeezing the other fair threads if they currently use more than their
/// shares. When `fair_utilization` is `Some(u)` and those threads use less than their shares,
/// the thread can take what they leave unused (`surplus - u`); when `fair_utilization` is
/// `None`, consumption is unknown or intentionally ignored and only the weight entitlement
/// counts. The thread cannot use more than its own demand, and never gets more than the
/// capacity left after constant demand.
///
/// The result is in the same units as `demand`; `demand - share` is the thread's projected
/// deficit on the CPU, which is zero where it fits and positive where it does not.
fn projected_fair_share(
    demand: SchedUtilization,
    weight: SchedWeight,
    max_rate: SchedProcessingRate,
    deadline_utilization: SchedUtilization,
    fair_utilization: Option<SchedUtilization>,
    fair_weight_total: SchedWeight,
) -> SchedUtilization {
    let zero = SchedUtilization::from_raw(0);
    let surplus = core::cmp::max(
        SchedUtilization::from_raw(max_rate.raw_value()) - deadline_utilization,
        zero,
    );
    let unused = match fair_utilization {
        Some(u) => core::cmp::max(surplus - u, zero),
        None => zero,
    };
    // weight / (fair_weight_total + weight) of the surplus. Surplus is at most 2^31 and a
    // thread's weight at most about 2^11 (see `K_PRIORITY_TO_WEIGHT_TABLE`), so the product
    // fits in i64. Should it not (a weight of 2^32 or more), scale the weight and the total
    // down together until the total fits in 31 bits; the ratio is preserved to within the
    // dropped bits and the product then fits without i128 division.
    let total_weight = fair_weight_total.raw_value().saturating_add(weight.raw_value());
    let entitlement = if total_weight > 0 {
        let (s, w) = (surplus.raw_value(), weight.raw_value());
        let share = match s.checked_mul(w) {
            Some(product) => product / total_weight,
            None => {
                let shift = 33u32.saturating_sub(total_weight.leading_zeros());
                let scaled_total = total_weight >> shift;
                if scaled_total > 0 { s * (w >> shift) / scaled_total } else { s }
            }
        };
        SchedUtilization::from_raw(share)
    } else {
        surplus
    };
    core::cmp::min(demand, core::cmp::min(surplus, core::cmp::max(unused, entitlement)))
}

/// Returns true if an idle CPU (`stealer_max_rate`, `stealer_deadline_util`) should steal a
/// queued fair thread (`thread_demand`, `thread_weight`) from `source` (`source_max_rate`,
/// `source_deadline_util`, `source_other_fair_util`, `source_weight`). `thread_demand` is zero
/// when variable demand placement is disabled; `source_other_fair_util` is the measured
/// consumption of the source's other fair threads and is used either way.
///
/// First, the stealer must be able to supply the thread's demand within
/// `PLACEMENT_DEFICIT_MARGIN` (`thread_demand - share_here <= PLACEMENT_DEFICIT_MARGIN`).
/// Allowing `PLACEMENT_DEFICIT_MARGIN` lets near-identical performance domains steal from each
/// other while still blocking steals of threads marked with `DEMAND_MIGRATION_EPSILON` to leave
/// a smaller CPU class.
///
/// Within the same cluster, fitting is sufficient. Across clusters, stealing costs cache
/// affinity, so the thread must gain more than `STEAL_SHARE_MARGIN` either in projected share
/// (`share_here > share_there + STEAL_SHARE_MARGIN`) or in entitlement
/// (`entitlement_here > entitlement_there + STEAL_SHARE_MARGIN`: the stealer's weight-only
/// entitlement against the source's fair headroom given its other threads' consumption, both
/// ignoring transient source
/// deadline utilization). Merely fitting (`thread_demand <= share_here`) does not justify
/// crossing clusters, which would otherwise let an idle little core pull a light or moderate
/// fair thread off a mid or big core on every brief preemption.
///
/// Both tests account for what the source's other fair threads actually consume, which the
/// scheduler measures whether or not variable demand placement is enabled. That is what lets
/// them tell a crowded source from a momentarily shared one: five equal threads time-sharing a
/// big core leave each of them a fifth of it, so an idle mid core with more than that steals one;
/// a heavier thread briefly preempting a lone thread on a mid core consumes almost nothing of
/// the period, so the thread remains entitled to nearly the whole mid core and an idle little
/// core does not pull it. Judging the source by weight alone did the latter; judging it by rate
/// alone did neither.
#[allow(clippy::too_many_arguments)]
fn should_steal_fair(
    thread_demand: SchedUtilization,
    thread_weight: SchedWeight,
    same_cluster: bool,
    stealer_max_rate: SchedProcessingRate,
    stealer_deadline_util: SchedUtilization,
    source_max_rate: SchedProcessingRate,
    source_deadline_util: SchedUtilization,
    source_other_fair_util: SchedUtilization,
    source_weight: SchedWeight,
) -> bool {
    let zero = SchedUtilization::from_raw(0);
    let no_weight = SchedWeight::from_raw(0);
    // The stealer is about to idle: the thread would have it to itself, after constant demand.
    let share_here = projected_fair_share(
        thread_demand,
        thread_weight,
        stealer_max_rate,
        stealer_deadline_util,
        None,
        no_weight,
    );
    if thread_demand - share_here > PLACEMENT_DEFICIT_MARGIN {
        return false;
    }
    if same_cluster {
        return true;
    }

    let other_weight = core::cmp::max(source_weight - thread_weight, no_weight);
    let share_there = projected_fair_share(
        thread_demand,
        thread_weight,
        source_max_rate,
        source_deadline_util,
        Some(source_other_fair_util),
        other_weight,
    );
    if share_here > share_there + STEAL_SHARE_MARGIN {
        return true;
    }

    // Entitlements with the demand taken as a full CPU, for when the thread's demand is unknown
    // or already met on both sides: what the thread could claim there given what the others
    // consume and its weight share. The source's deadline load is deliberately left out of its
    // entitlement: the stealer is idle, so its own entitlement is its whole rate less its
    // deadline commitments, while the source's runnable deadline utilization jumps whenever a
    // deadline thread wakes or blocks there.
    let entitlement_here = projected_fair_share(
        K_THREAD_UTILIZATION_MAX,
        thread_weight,
        stealer_max_rate,
        stealer_deadline_util,
        None,
        no_weight,
    );
    let entitlement_there = projected_fair_share(
        K_THREAD_UTILIZATION_MAX,
        thread_weight,
        source_max_rate,
        zero,
        Some(source_other_fair_util),
        other_weight,
    );
    entitlement_here > entitlement_there + STEAL_SHARE_MARGIN
}

zr::static_assert!(PLACEMENT_DEFICIT_MARGIN.raw_value() < DEMAND_MIGRATION_EPSILON.raw_value());

// Utility type that tracks values related to the thread being placed when
// finding a target CPU for a waking or migrating thread.
struct ThreadDemand {
    /// Constant (declared) bandwidth demand of the woken thread. Zero for fair threads.
    woken_thread_utilization: SchedUtilization,
    /// Constant (declared) bandwidth demand of the current thread, for synchronous wakeups:
    /// its contribution to its own CPU's deadline utilization, which `candidate_load` removes
    /// from that CPU because the current thread is about to block. Zero for a fair current
    /// thread and for normal wakeups.
    current_thread_utilization: SchedUtilization,
    /// Constant bandwidth demand the woken thread is about to inherit, for a synchronous wakeup
    /// by a deadline current thread: a channel call's caller blocks on its callee as soon as it
    /// has woken it, and the callee then runs with the caller's deadline utilization added to
    /// its own (capped at one CPU in `get_effective_utilization`). This follows the callee to
    /// whichever CPU it is placed on, including the caller's own CPU after `candidate_load`
    /// has removed the caller from it. Zero for a fair current thread and for normal wakeups.
    inherited_utilization: SchedUtilization,
    /// Variable (estimated) bandwidth demand of the woken thread. Zero for deadline threads,
    /// for a fair thread placed as the deadline thread it is about to become (see `is_fair`),
    /// and when variable demand placement is disabled.
    woken_thread_variable_utilization: SchedUtilization,
    /// The current thread's contribution to its own CPU's variable (fair) utilization, for
    /// synchronous wakeups, removed from that CPU by `candidate_load`. A CPU's variable
    /// utilization totals the runtime estimates of all its threads, so this is set for a
    /// deadline current thread as well. Zero for normal wakeups and when variable demand
    /// placement is disabled.
    current_thread_variable_utilization: SchedUtilization,
    /// Weight of the woken thread if fair, used to project its share of a candidate's surplus
    /// capacity against the fair threads already runnable there. Zero for deadline threads.
    woken_thread_weight: SchedWeight,
    /// Weight of the current thread if fair, for synchronous wakeups. Zero for a deadline
    /// current thread and for normal wakeups. See `candidate_load`.
    current_thread_weight: SchedWeight,
    woken_thread_finish_time: SchedTime,
    woken_thread_last_cpu: CpuNum,
    /// The woken thread's tid, used with `woken_thread_reservation_slot`'s exported tid to tell
    /// whether its deadline reservation is still present on `woken_thread_reservation_cpu`.
    woken_thread_tid: u64,
    /// CPU holding the woken thread's deadline bandwidth reservation
    /// (`SchedulerState::deadline_reservation_cpu`), or `NO_RESERVATION_CPU`; set only for a
    /// thread that is still deadline scheduled.
    woken_thread_reservation_cpu: u8,
    /// Cache slot of that reservation (`SchedulerState::deadline_reservation_slot`).
    woken_thread_reservation_slot: u8,
    /// Utilization held by that reservation (`SchedulerState::deadline_reservation_utilization`):
    /// what the last CPU's exported deadline utilization still includes for this thread and
    /// what `insert` will withdraw, which can differ from `woken_thread_utilization` if the
    /// thread's profile changed while it was blocked.
    woken_thread_reserved_utilization: SchedUtilization,
    /// Logical cluster of `woken_thread_last_cpu`, or `usize::MAX` if it has none.
    woken_thread_last_cluster: usize,
    current_thread_cpu: CpuNum,
    /// True if the thread is placed as a fair thread. For a synchronous wakeup this also
    /// requires the current thread to be fair: a synchronous wakeup is a channel call, whose
    /// callee inherits the caller's profile as soon as the caller blocks on it, so a fair
    /// callee of a deadline caller is placed as the deadline thread it is about to become.
    is_fair: bool,
    /// Whether variable demand participates in this placement. Latched once per placement
    /// from the boot option so that every candidate is evaluated consistently.
    variable_demand_enabled: bool,
    /// Whether a waking deadline thread treats a CPU with no other deadline utilization as
    /// running it immediately, on par with an idle CPU. Latched once per placement from the
    /// boot option so that every candidate is evaluated consistently.
    deadline_wake_affinity: bool,
    /// The fair placement affinity policy, latched once per placement (see
    /// `fair_placement_affinity`).
    fair_placement_affinity: boot_options::FairPlacementAffinity,
    /// The CPU to start the search from instead of the last CPU, if any: the target a pending
    /// demand-driven migration was aiming for.
    preferred_cpu: CpuNum,
    /// Time until which the woken thread's variable demand may still be reserved on its last
    /// CPU, or `SchedTime::min()` if it cannot be. See `variable_demand_reservation_enabled`.
    /// Latched whenever reservations are enabled, whether or not variable demand placement is.
    woken_thread_variable_reserved_until: SchedTime,
    /// The variable demand `Scheduler::remove` reserved for the woken thread on its last CPU,
    /// or zero. Valid with `woken_thread_variable_reserved_until`; unlike
    /// `woken_thread_variable_utilization` it does not depend on variable demand placement.
    woken_thread_variable_reservation: SchedUtilization,
}

impl ThreadDemand {
    /// Returns the variable bandwidth demand a fair thread with the given expected
    /// runtime is estimated to place on a CPU, or zero if variable demand placement is
    /// disabled. The estimate is bounded so that a single thread never claims more than
    /// the full capacity of a CPU.
    fn variable_utilization(
        expected_runtime_ns: SchedDuration,
        variable_demand_enabled: bool,
    ) -> SchedUtilization {
        if !variable_demand_enabled {
            return SchedUtilization::from_raw(0);
        }
        let utilization =
            SchedUtilization::from(K_RECIPROCAL_DEFAULT_FAIR_PERIOD * expected_runtime_ns);
        core::cmp::min(utilization, K_THREAD_UTILIZATION_MAX)
    }

    /// Returns the demand used to place a thread that saturated a CPU with the given maximum
    /// processing rate: the larger of its estimate and just above that maximum rate, so that
    /// only CPUs with a higher maximum rate and room for it are feasible.
    fn migration_placement_utilization(
        estimated: SchedUtilization,
        saturated_cpu_max_rate: SchedProcessingRate,
    ) -> SchedUtilization {
        let floor = SchedUtilization::from_raw(saturated_cpu_max_rate.raw_value())
            + DEMAND_MIGRATION_EPSILON;
        // A CPU at the maximum rate (or one whose thermal cap lifted after the queue lock
        // dropped) must not produce a demand above one CPU.
        core::cmp::min(core::cmp::max(estimated, floor), K_THREAD_UTILIZATION_MAX)
    }

    /// Returns the thread demand parameters for the given thread and unblock type.
    /// When the unblock type is synchronous, values from the current thread are
    /// also considered.
    ///
    /// # Safety
    /// `woken_thread` must point to a valid `Thread` whose lock is held by the
    /// caller, and interrupts must be disabled.
    unsafe fn get(woken_thread: *const Thread, unblock_type: UnblockType) -> Self {
        // SAFETY: `woken_thread` is valid and its lock is held by the caller.
        let woken_state = unsafe { &*Thread::scheduler_state_raw(woken_thread) };
        let woken_thread_finish_time = woken_state.finish_time;
        // SAFETY: `woken_thread` is valid.
        let woken_thread_tid = unsafe { Thread::tid_ptr(woken_thread) };
        // A reservation is only consulted for a thread that is still deadline scheduled; a
        // thread that became fair while blocked has its record cleared on insertion anyway.
        let woken_thread_reservation_cpu = if woken_state.effective_profile.is_deadline() {
            woken_state.deadline_reservation_cpu
        } else {
            NO_RESERVATION_CPU
        };
        let woken_thread_reservation_slot = woken_state.deadline_reservation_slot;
        let woken_thread_reserved_utilization = woken_state.deadline_reservation_utilization;
        let variable_demand_enabled = variable_demand_placement_enabled();
        let deadline_wake_affinity = deadline_wake_affinity_enabled();
        let fair_placement_affinity = fair_placement_affinity();
        let mut preferred_cpu = INVALID_CPU;
        let woken_thread_weight = if woken_state.effective_profile.is_fair() {
            woken_state.effective_profile.weight
        } else {
            SchedWeight::from_raw(0)
        };
        // A thread that has never run is treated as belonging to the current CPU's cluster,
        // which is also where the search for it starts.
        let affinity_cpu = if woken_state.last_cpu != INVALID_CPU {
            woken_state.last_cpu
        } else {
            crate::arch_rs::curr_cpu_num()
        };
        // SAFETY: `affinity_cpu` is a valid CPU number and `cluster` is immutable after init.
        let woken_thread_last_cluster =
            unsafe { (*(*scheduler_get(affinity_cpu)).state.get()).cluster };
        // A reservation of the woken thread's demand on its last CPU, if `Scheduler::remove`
        // made one when it blocked (a thread that left its CPU ready has none). `remove`
        // reserves whenever reservations are enabled, so the reservation is latched on that
        // condition and not on variable demand placement, which the `queue-time` placement
        // policy does not need.
        let (woken_thread_variable_reserved_until, woken_thread_variable_reservation) =
            if (variable_demand_enabled || variable_demand_reservation_enabled())
                && woken_state.effective_profile.is_fair()
                && woken_state.variable_reservation_cpu != NO_RESERVATION_CPU
                && woken_state.variable_reservation_cpu as CpuNum == woken_state.last_cpu
            {
                (
                    woken_state.variable_reservation_until,
                    Self::variable_utilization(woken_state.expected_runtime_ns, true),
                )
            } else {
                (SchedTime::min(), SchedUtilization::from_raw(0))
            };
        let (woken_utilization, woken_variable_utilization) = if woken_state
            .effective_profile
            .is_deadline()
        {
            (woken_state.effective_profile.deadline().utilization, SchedUtilization::from_raw(0))
        } else {
            let estimated = Self::variable_utilization(
                woken_state.expected_runtime_ns,
                variable_demand_enabled,
            );
            // A thread removed from its CPU for demand-driven migration saturated that CPU, so
            // its demand is at least what that CPU could supply at its maximum rate, and the
            // estimate (which cannot exceed what the CPU actually supplied) under-reads it.
            // Place it as demanding slightly more than that maximum rate so that only CPUs with
            // a higher maximum rate, and room for it, are feasible.
            let pending = variable_demand_enabled
                && woken_state.demand_migration_pending
                && woken_state.last_cpu != INVALID_CPU;
            if pending {
                preferred_cpu = woken_state.demand_migration_target as CpuNum;
                // SAFETY: `last_cpu` is a valid CPU number, and `exported_max_processing_rate`
                // is an atomic shadow value safe for lock-free cross-CPU reads.
                let last_cpu_max_rate = unsafe {
                    SchedProcessingRate::from_raw(
                        (*(*scheduler_get(woken_state.last_cpu)).state.get())
                            .exported_max_processing_rate
                            .load(),
                    )
                };
                (
                    SchedUtilization::from_raw(0),
                    Self::migration_placement_utilization(estimated, last_cpu_max_rate),
                )
            } else {
                (SchedUtilization::from_raw(0), estimated)
            }
        };

        // Bandwidth demand is based only on the woken thread for the normal
        // unblock type.
        if unblock_type == UnblockType::Normal {
            let demand = Self {
                woken_thread_utilization: woken_utilization,
                current_thread_utilization: SchedUtilization::from_raw(0),
                inherited_utilization: SchedUtilization::from_raw(0),
                woken_thread_variable_utilization: woken_variable_utilization,
                current_thread_variable_utilization: SchedUtilization::from_raw(0),
                woken_thread_weight,
                current_thread_weight: SchedWeight::from_raw(0),
                woken_thread_finish_time,
                woken_thread_last_cpu: woken_state.last_cpu,
                woken_thread_tid,
                woken_thread_reservation_cpu,
                woken_thread_reservation_slot,
                woken_thread_reserved_utilization,
                woken_thread_last_cluster,
                current_thread_cpu: INVALID_CPU,
                is_fair: woken_state.effective_profile.is_fair(),
                variable_demand_enabled,
                deadline_wake_affinity,
                fair_placement_affinity,
                preferred_cpu,
                woken_thread_variable_reserved_until,
                woken_thread_variable_reservation,
            };
            local_ktrace_instant!(
                QUEUE,
                "ThreadDemand::Get",
                "woken_thread_finish_time" => demand.woken_thread_finish_time,
                "woken_thread_last_cpu" => demand.woken_thread_last_cpu,
                "woken_thread_utilization" => demand.woken_thread_utilization,
                "current_thread_utilization" => demand.current_thread_utilization,
                "woken_thread_variable_utilization" => demand.woken_thread_variable_utilization,
            );
            return demand;
        }

        // Bandwidth demand depends on both the woken and current threads for the
        // synchronous unblock type.
        let current_thread = super::thread::current_get();
        // SAFETY: The current CPU's scheduler is initialized.
        let scheduler = unsafe { scheduler_get(crate::arch_rs::curr_cpu_num()) };

        // Briefly acquire the queue lock for the current scheduler, where the
        // current thread is running, to allow read-only access to the relevant
        // scheduler state.
        // SAFETY: `scheduler` is valid, interrupts are disabled, and `queue_lock_`
        // is not already held. We project `current_thread`'s `SchedulerState` and
        // `EffectiveProfile` via raw pointers because `current_thread`'s lock is not
        // held here.
        let (
            current_utilization,
            current_variable_utilization,
            current_thread_cpu,
            current_is_fair,
            current_weight,
        ) = unsafe {
            let _guard = QueueLockGuard::acquire(scheduler);
            (*scheduler).assert_in_scheduler(current_thread);
            let current_state_ptr = Thread::scheduler_state_raw(current_thread);
            let current_ep_ptr = &raw const (*current_state_ptr).effective_profile;
            debug_assert_eq!((*current_state_ptr).curr_cpu, (*scheduler).this_cpu());

            let curr_discipline = EffectiveProfile::discipline_raw(current_ep_ptr);
            // The current thread's runtime estimate is part of its CPU's variable utilization
            // whatever its discipline (see `fair_demand`), so it is latched for both so that
            // `candidate_load` can remove it.
            let variable_util = Self::variable_utilization(
                (*current_state_ptr).expected_runtime_ns,
                variable_demand_enabled,
            );
            let util = if curr_discipline == SchedDiscipline::Deadline {
                EffectiveProfile::deadline_raw(current_ep_ptr).utilization
            } else {
                SchedUtilization::from_raw(0)
            };
            let weight = EffectiveProfile::weight_or_raw(current_ep_ptr, SchedWeight::from_raw(0));
            let cpu = (*current_state_ptr).curr_cpu;
            let is_fair = curr_discipline == SchedDiscipline::Fair;
            (util, variable_util, cpu, is_fair, weight)
        };

        // A callee of a deadline caller inherits the caller's deadline as soon as the caller
        // blocks on it, so it is placed as a deadline thread carrying the caller's utilization
        // on top of its own, and its runtime estimate is not counted as variable demand (a
        // deadline thread's demand is its declared utilization).
        let (inherited_utilization, woken_variable_utilization) = if current_is_fair {
            (SchedUtilization::from_raw(0), woken_variable_utilization)
        } else {
            (current_utilization, SchedUtilization::from_raw(0))
        };
        let demand = Self {
            woken_thread_utilization: woken_utilization,
            current_thread_utilization: current_utilization,
            inherited_utilization,
            woken_thread_variable_utilization: woken_variable_utilization,
            current_thread_variable_utilization: current_variable_utilization,
            woken_thread_weight,
            current_thread_weight: current_weight,
            woken_thread_finish_time,
            woken_thread_last_cpu: woken_state.last_cpu,
            woken_thread_tid,
            woken_thread_reservation_cpu,
            woken_thread_reservation_slot,
            woken_thread_reserved_utilization,
            woken_thread_last_cluster,
            current_thread_cpu,
            is_fair: woken_state.effective_profile.is_fair() && current_is_fair,
            variable_demand_enabled,
            deadline_wake_affinity,
            fair_placement_affinity,
            preferred_cpu,
            woken_thread_variable_reserved_until,
            woken_thread_variable_reservation,
        };
        local_ktrace_instant!(
            QUEUE,
            "ThreadDemand::Get",
            "woken_thread_finish_time" => demand.woken_thread_finish_time,
            "woken_thread_last_cpu" => demand.woken_thread_last_cpu,
            "woken_thread_utilization" => demand.woken_thread_utilization,
            "current_thread_utilization" => demand.current_thread_utilization,
            "woken_thread_variable_utilization" => demand.woken_thread_variable_utilization,
            "current_thread_variable_utilization" => demand.current_thread_variable_utilization,
        );
        demand
    }

    /// Returns true if the woken thread's variable demand is still reserved on `cpu_num` at
    /// `now` (see `Scheduler::remove`): a fair thread's demand stays in its last CPU's total for
    /// one fair period after it blocks when reservations are enabled, so it must not be added
    /// again there; otherwise variable demand leaves the CPU's total immediately on block or
    /// removal for migration and is never double counted.
    fn variable_demand_reserved_on(
        &self,
        cpu_num: CpuNum,
        power_level_control_enabled: bool,
        now: SchedTime,
    ) -> bool {
        power_level_control_enabled
            && cpu_num == self.woken_thread_last_cpu
            && self.woken_thread_variable_reserved_until > now
    }

    /// Returns true if the woken deadline thread recorded a reservation on `cpu_num`, its last
    /// CPU, under power level control (see `Scheduler::remove`). Whether the reservation is
    /// still present is decided by the CPU's exported slot (`deadline_demand_reserved_on`),
    /// not by the finish time: a reservation past its finish time stays in the CPU's exported
    /// deadline utilization until that CPU next prunes, and `insert` withdraws it regardless.
    fn deadline_demand_cached_on(
        &self,
        cpu_num: CpuNum,
        power_level_control_enabled: bool,
    ) -> bool {
        power_level_control_enabled
            && cpu_num == self.woken_thread_last_cpu
            && self.woken_thread_reservation_cpu as CpuNum == cpu_num
    }

    /// Returns true if the woken thread's deadline reservation may still be in `cpu_num`'s
    /// cache (`deadline_demand_cached_on`) and the cache's exported slot confirms it is
    /// (`reservation_present`, read by the caller from that CPU's scheduler). The cache is
    /// cleared when its CPU idles with no deadline work queued and entries are evicted under
    /// pressure, so the finish time alone over-reports the reservation.
    fn deadline_demand_reserved_on(
        &self,
        cpu_num: CpuNum,
        power_level_control_enabled: bool,
        reservation_present: bool,
    ) -> bool {
        reservation_present && self.deadline_demand_cached_on(cpu_num, power_level_control_enabled)
    }

    /// Returns the effective demand the thread would place on the given CPU,
    /// accounting for cached demand by the woken thread.
    fn get_effective_utilization(
        &self,
        cpu_num: CpuNum,
        power_level_control_enabled: bool,
        now: SchedTime,
    ) -> SchedUtilization {
        // The woken thread's deadline demand is added on every candidate, including its last
        // CPU: where its reservation is still present there, `CandidatePlacement::project`
        // takes it out of that CPU's baseline instead, so the required-rate (and therefore
        // energy) delta of placing the thread is the same on every candidate and the last CPU
        // is not favored merely because the demand was already counted there. Variable (fair)
        // demand still reserved on the last CPU (`now` is sampled once per candidate by the
        // caller) is not added again. For a synchronous wakeup the current thread's own demand
        // is not added anywhere: it is about to block, and `candidate_load` removes it from the
        // CPU it is running on; what a deadline caller hands to its callee through inheritance
        // does follow the callee to every candidate (`inherited_utilization`).
        let woken_thread_variable_demand_likely_reserved =
            self.variable_demand_reserved_on(cpu_num, power_level_control_enabled, now);
        let total_utilization = self.woken_thread_utilization
            + self.inherited_utilization
            + (if !woken_thread_variable_demand_likely_reserved {
                self.woken_thread_variable_utilization
            } else {
                SchedUtilization::from_raw(0)
            });

        core::cmp::min(total_utilization, K_THREAD_UTILIZATION_MAX)
    }

    /// Returns the load of candidate `cpu_num` to evaluate the thread against, given the
    /// CPU's exported constant (deadline) utilization, variable (fair) utilization, and
    /// runnable fair weight.
    ///
    /// Every synchronous wakeup comes from a channel call, whose caller blocks as soon as it
    /// has woken the callee, so the current thread's own demand and weight are about to leave
    /// its CPU. They are removed from that CPU's load here so the callee is placed on the CPU
    /// as it will be once the caller blocks; otherwise a caller that fills its CPU (a saturated
    /// deadline thread, or a busy fair thread) pushes its callee to another CPU, costing an IPI
    /// per call. Other CPUs are not adjusted and, since the caller is leaving, are not charged
    /// with its demand either (see `get_effective_utilization`). For normal wakeups
    /// `current_thread_cpu` is `INVALID_CPU` and no candidate is adjusted.
    ///
    /// The results are clamped at zero: the current thread's values are latched under its CPU's
    /// queue lock before the candidate search and the exported totals are read after it is
    /// reacquired, so a profile change by another CPU in between can make them inconsistent,
    /// and the exported variable utilization is truncated fixed point.
    fn candidate_load(
        &self,
        cpu_num: CpuNum,
        deadline_utilization: SchedUtilization,
        fair_utilization: SchedUtilization,
        fair_weight_total: SchedWeight,
    ) -> (SchedUtilization, SchedUtilization, SchedWeight) {
        if self.current_thread_cpu == INVALID_CPU || cpu_num != self.current_thread_cpu {
            return (deadline_utilization, fair_utilization, fair_weight_total);
        }
        let zero = SchedUtilization::from_raw(0);
        (
            core::cmp::max(deadline_utilization - self.current_thread_utilization, zero),
            core::cmp::max(fair_utilization - self.current_thread_variable_utilization, zero),
            core::cmp::max(
                fair_weight_total - self.current_thread_weight,
                SchedWeight::from_raw(0),
            ),
        )
    }

    fn initial_cpu(&self) -> CpuNum {
        if self.current_thread_cpu != INVALID_CPU {
            self.current_thread_cpu
        } else if self.preferred_cpu != INVALID_CPU {
            self.preferred_cpu
        } else {
            self.woken_thread_last_cpu
        }
    }
}

/// Load of a candidate CPU as read from the shadows its `Scheduler` exports.
#[derive(Clone, Copy)]
struct CandidateLoad {
    processing_rate: SchedProcessingRate,
    max_processing_rate: SchedProcessingRate,
    deadline_utilization: SchedUtilization,
    /// Variable (fair) utilization: the runtime estimates of all of the CPU's threads over
    /// the default fair period, plus reserved demand (see `Scheduler::fair_demand`).
    fair_utilization: SchedUtilization,
    fair_weight_total: SchedWeight,
    /// True if the woken thread's deadline reservation is present in this CPU's cache (its
    /// recorded slot still exports its tid); see `ThreadDemand::deadline_demand_reserved_on`.
    woken_reservation_present: bool,
}

/// Latches a potential candidate placement for the thread and essential values
/// for making comparisons with other candidates. Dynamic values are exposed by
/// each `Scheduler` instance as relaxed atomics to avoid queue lock contention,
/// since these values are subject to change as soon as the queue lock is
/// dropped, and the comparisons only require approximate consistency. Latching
/// the values ensures that each comparison of a particular candidate with other
/// candidates uses the same values.
///
/// Candidates are compared on bandwidth demand rather than on queue length. Demand accounts
/// for threads that will run on the candidate during the period but happen not to be queued
/// at this instant, such as a deadline thread between jobs, which queue length cannot see;
/// and it is normalized, so candidates of different capacity compare directly.
#[derive(Clone, Copy)]
struct CandidatePlacement {
    is_valid: bool,
    cpu: CpuNum,
    cluster: usize,
    /// True if the candidate is idle, i.e. the thread would run immediately.
    is_idle: bool,
    /// True if the candidate is in the woken thread's last cluster.
    is_last_cluster: bool,
    /// Estimated queue time of the candidate's runnable fair threads at its current processing
    /// rate, less the woken thread's own reservation on its last CPU and, when variable demand
    /// placement is enabled, the current thread's share on a synchronous wakeup. Zero for an
    /// idle candidate and for a deadline wakeup. Used by the `queue-time` placement affinity
    /// policy; see `queue_time_from_load`.
    queue_time_ns: SchedDuration,
    /// For a fair thread, true if the candidate is idle or its projected fair headroom covers
    /// the thread's demand (at least `PLACEMENT_UNKNOWN_DEMAND_FLOOR`), i.e. the thread would get
    /// what it needs there without waiting out a busier CPU's work. Used by the `headroom`
    /// placement affinity policy. See `fair_candidate_available`.
    is_available: bool,
    processing_rate: SchedProcessingRate,
    max_processing_rate: SchedProcessingRate,
    /// Total processing rate required including fair demand (`deadline + fair + thread`), used
    /// for energy estimation and operating-point selection in `evaluate`.
    required_processing_rate: SchedProcessingRate,
    /// Processing rate required by constant demand and the woken thread alone
    /// (`cpu_deadline_utilization + thread_utilization`), used for deadline admission
    /// (`is_admissible` / `capacity_shortfall`) because fair demand is compressible.
    deadline_required_processing_rate: SchedProcessingRate,
    deadline_utilization: SchedUtilization,
    /// Candidate fair utilization after `candidate_load` (zero when variable demand placement
    /// is disabled). Breaks ties among deadline candidates so CPUs with less fair work to
    /// squeeze are preferred.
    fair_utilization: SchedUtilization,
    /// For a fair thread, how much of its demand the candidate cannot supply under weighted
    /// fair sharing of the capacity left after constant demand (see `projected_fair_share`).
    /// Zero for deadline threads, whose feasibility is `capacity_shortfall`.
    fair_deficit: SchedUtilization,
    /// For a fair thread, the processing rate it could claim on this candidate if its demand
    /// were a full CPU (`max(unused, entitlement)` when variable demand is enabled, or
    /// `entitlement` when disabled). Orders candidates whose `fair_deficit` ties.
    fair_headroom: SchedUtilization,
    /// For a fair thread, its weight-only share of the candidate's post-deadline capacity
    /// (`surplus * w / (W + w)`). Breaks ties when `fair_headroom` is equal.
    fair_entitlement: SchedUtilization,
    estimated_power_delta_nw: u64,
}

impl CandidatePlacement {
    fn empty() -> Self {
        Self {
            is_valid: false,
            cpu: INVALID_CPU,
            cluster: 0,
            is_idle: false,
            is_last_cluster: false,
            queue_time_ns: SchedDuration::from_raw(0),
            is_available: false,
            processing_rate: SchedProcessingRate::from_raw(0),
            max_processing_rate: SchedProcessingRate::from_raw(0),
            required_processing_rate: SchedProcessingRate::from_raw(0),
            deadline_required_processing_rate: SchedProcessingRate::from_raw(0),
            deadline_utilization: SchedUtilization::from_raw(0),
            fair_utilization: SchedUtilization::from_raw(0),
            fair_deficit: SchedUtilization::from_raw(0),
            fair_headroom: SchedUtilization::from_raw(0),
            fair_entitlement: SchedUtilization::from_raw(0),
            estimated_power_delta_nw: 0,
        }
    }

    /// Projects the thread's placement on a candidate CPU from the candidate's load, without
    /// the energy estimate (see `evaluate`). Returns the candidate and the processing rate it
    /// requires before the thread is added. Pure, so that unit tests exercise the same
    /// arithmetic as placement. `now` is sampled once per candidate by the caller so the
    /// deadline and variable reservation checks agree.
    fn project(
        cpu_num: CpuNum,
        cluster: usize,
        is_idle: bool,
        load: CandidateLoad,
        demand: &ThreadDemand,
        power_level_control_enabled: bool,
        now: SchedTime,
    ) -> (Self, SchedProcessingRate) {
        // The processing rate currently required by the candidate is the constant/deadline
        // bandwidth demand of its threads plus, when variable demand placement is enabled,
        // the estimated variable/fair bandwidth demand of its threads. For a synchronous
        // wakeup the current thread's share of its own CPU's load is excluded, since it is
        // about to block (see `ThreadDemand::candidate_load`).
        let (cpu_deadline_utilization, measured_fair_utilization, cpu_fair_weight_total) = demand
            .candidate_load(
                cpu_num,
                load.deadline_utilization,
                load.fair_utilization,
                load.fair_weight_total,
            );
        let cpu_fair_utilization = if demand.variable_demand_enabled {
            measured_fair_utilization
        } else {
            SchedUtilization::from_raw(0)
        };
        // The candidate's measured fair load orders candidates under the `queue-time` policy
        // whether or not variable demand takes part in the projections below. An idle CPU has
        // no queue time even if blocked threads' reservations are still counted in its load,
        // and a deadline thread does not queue behind fair work. The woken thread's own
        // reservation on its last CPU is not queue time it would wait behind and is taken out
        // (the current thread's share is taken out by `candidate_load` only when variable
        // demand placement latched it).
        let queue_time_ns = if !demand.is_fair || is_idle {
            SchedDuration::from_raw(0)
        } else {
            let fair_utilization =
                if demand.variable_demand_reserved_on(cpu_num, power_level_control_enabled, now) {
                    core::cmp::max(
                        measured_fair_utilization - demand.woken_thread_variable_reservation,
                        SchedUtilization::from_raw(0),
                    )
                } else {
                    measured_fair_utilization
                };
            queue_time_from_load(fair_utilization, load.processing_rate)
        };
        // The competing deadline load on the candidate: where the woken thread's own
        // reservation is still present on its last CPU it is part of
        // `cpu_deadline_utilization` and is taken out, so that the thread's demand is then
        // added on the same footing as on every other candidate (see
        // `get_effective_utilization`), and `runs_at_once` and the tie-break see the other
        // threads only. The amount taken out is what was reserved, which is what `insert`
        // withdraws; the thread's utilization now may differ if its profile changed while it
        // was blocked.
        let other_deadline_utilization = if demand.deadline_demand_reserved_on(
            cpu_num,
            power_level_control_enabled,
            load.woken_reservation_present,
        ) {
            core::cmp::max(
                cpu_deadline_utilization - demand.woken_thread_reserved_utilization,
                SchedUtilization::from_raw(0),
            )
        } else {
            cpu_deadline_utilization
        };
        let current_required_processing_rate = other_deadline_utilization + cpu_fair_utilization;

        // Add the bandwidth demand for the thread.
        let thread_utilization =
            demand.get_effective_utilization(cpu_num, power_level_control_enabled, now);
        let deadline_required_processing_rate = other_deadline_utilization + thread_utilization;
        let new_required_processing_rate = current_required_processing_rate + thread_utilization;

        // For a fair thread, project its share of the candidate under weighted fair sharing.
        // Where the thread's own demand is still reserved on the candidate (its last CPU, see
        // `variable_demand_reserved_on`), that reserved amount is part of `cpu_fair_utilization`
        // and is taken out so the projection is against the other threads' consumption only.
        let (fair_deficit, fair_headroom, fair_entitlement) = if demand.is_fair {
            let thread_demand = demand.woken_thread_variable_utilization;
            let other_fair_utilization = if demand.variable_demand_enabled {
                Some(
                    if demand.variable_demand_reserved_on(cpu_num, power_level_control_enabled, now)
                    {
                        core::cmp::max(
                            cpu_fair_utilization - thread_demand,
                            SchedUtilization::from_raw(0),
                        )
                    } else {
                        cpu_fair_utilization
                    },
                )
            } else {
                None
            };
            let share = projected_fair_share(
                thread_demand,
                demand.woken_thread_weight,
                load.max_processing_rate,
                cpu_deadline_utilization,
                other_fair_utilization,
                cpu_fair_weight_total,
            );
            let headroom = projected_fair_share(
                K_THREAD_UTILIZATION_MAX,
                demand.woken_thread_weight,
                load.max_processing_rate,
                cpu_deadline_utilization,
                other_fair_utilization,
                cpu_fair_weight_total,
            );
            let entitlement = projected_fair_share(
                K_THREAD_UTILIZATION_MAX,
                demand.woken_thread_weight,
                load.max_processing_rate,
                cpu_deadline_utilization,
                None,
                cpu_fair_weight_total,
            );
            (thread_demand - share, headroom, entitlement)
        } else {
            let zero = SchedUtilization::from_raw(0);
            (zero, zero, zero)
        };

        let candidate = Self {
            is_valid: true,
            cpu: cpu_num,
            cluster,
            is_idle,
            is_last_cluster: cluster == demand.woken_thread_last_cluster,
            queue_time_ns,
            is_available: fair_candidate_available(is_idle, fair_headroom, demand),
            processing_rate: load.processing_rate,
            max_processing_rate: load.max_processing_rate,
            required_processing_rate: new_required_processing_rate,
            deadline_required_processing_rate,
            deadline_utilization: other_deadline_utilization,
            fair_utilization: cpu_fair_utilization,
            fair_deficit,
            fair_headroom,
            fair_entitlement,
            estimated_power_delta_nw: 0,
        };
        (candidate, current_required_processing_rate)
    }

    /// Latches key values from the given CPU, demand, and power domain set.
    ///
    /// # Safety
    /// `cpu_num` must be a valid CPU number, and `local_scheduler` must point to
    /// the current CPU's `Scheduler` with its `queue_lock_` held.
    unsafe fn evaluate(
        cpu_num: CpuNum,
        demand: &ThreadDemand,
        local_scheduler: *const Scheduler,
        power_level_control_enabled: bool,
    ) -> Self {
        // SAFETY: `cpu_num` is a valid CPU number.
        let scheduler = unsafe { scheduler_get(cpu_num) };
        let sched_state = unsafe { (*scheduler).state.get() };
        // SAFETY: `cluster` is immutable after init, and `exported_*` fields are
        // `RelaxedAtomicI64` safe for concurrent cross-CPU reads without `scheduler`'s lock.
        let (load, cluster) = unsafe {
            (
                CandidateLoad {
                    processing_rate: SchedProcessingRate::from_raw(
                        (*sched_state).exported_processing_rate.load(),
                    ),
                    max_processing_rate: SchedProcessingRate::from_raw(
                        (*sched_state).exported_max_processing_rate.load(),
                    ),
                    deadline_utilization: SchedUtilization::from_raw(
                        (*sched_state).exported_deadline_utilization.load(),
                    ),
                    fair_utilization: SchedUtilization::from_raw(
                        (*sched_state).exported_fair_utilization.load(),
                    ),
                    fair_weight_total: SchedWeight::from_raw(
                        (*sched_state).exported_fair_weight_total.load(),
                    ),
                    woken_reservation_present: demand.woken_thread_reservation_cpu as CpuNum
                        == cpu_num
                        && (*scheduler).reservation_slot_holds(
                            demand.woken_thread_reservation_slot,
                            demand.woken_thread_tid,
                        ),
                },
                (*sched_state).cluster,
            )
        };
        let is_idle = peek_is_idle(cpu_num);

        let (mut candidate, current_required_processing_rate) = Self::project(
            cpu_num,
            cluster,
            is_idle,
            load,
            demand,
            power_level_control_enabled,
            SchedTime::from_raw(crate::platform_rs::timer::current_mono_time().0),
        );
        let new_required_processing_rate = candidate.required_processing_rate;
        let cpu_processing_rate = load.processing_rate;

        // Estimated energy cost comparisons are only necessary in heterogeneous /
        // multi-domain systems. In strict SMP systems, where all CPUs have the same
        // power / performance characteristics and operating point changes affect
        // all CPUs simultaneously, only demand and processing rate requirements
        // need to be considered for task placement and admission control. However,
        // this condition may change to track and maintain deeper idle states in the
        // future.
        // TODO(eieio): Account for deeper idle states when making task placement
        // decisions.
        // SAFETY: `local_scheduler` is valid and its `queue_lock_` is held by the caller.
        let power_domain_set =
            unsafe { (*(*local_scheduler).tail_ptr()).power_state.power_domain_set() };
        if power_domain_set.count() > 1 {
            // Compute the power delta if there is a change in the required processing
            // rate. The addition of deadline / constant bandwidth demand will always
            // increase the required processing rate, but fair / variable bandwidth
            // demand may or may not increase the required processing rate.
            let required_processing_rate_delta =
                new_required_processing_rate - current_required_processing_rate;
            if required_processing_rate_delta != SchedProcessingRate::from_raw(0) {
                // The current power cost for each individual processor in the power
                // domain, including this candidate placement.
                let current_power_cost =
                    lookup_power_cost(power_domain_set, cpu_num, cpu_processing_rate);

                // If the task fits on the candidate without changing the processing rate,
                // estimate the power delta based only on the new demand. Otherwise, if the
                // candidate will become oversubscribed at the current rate, a higher
                // compatible rate must be selected, if one exists, and the estimated power
                // delta must include the effect on the entire domain.
                if new_required_processing_rate <= cpu_processing_rate {
                    let power_cost = FastFixed::<i64, 0>::from_raw(current_power_cost as i64);
                    candidate.estimated_power_delta_nw =
                        FastFixed::<i64, 0>::from(required_processing_rate_delta * power_cost)
                            .raw_value() as u64;
                } else {
                    let domain_utilization =
                        power_domain_set.lookup_total_normalized_utilization(cpu_num);
                    let new_power_cost =
                        lookup_power_cost(power_domain_set, cpu_num, new_required_processing_rate);

                    let new_power_cost = FastFixed::<i64, 0>::from_raw(new_power_cost as i64);
                    let current_power_cost =
                        FastFixed::<i64, 0>::from_raw(current_power_cost as i64);
                    candidate.estimated_power_delta_nw = FastFixed::<i64, 0>::from(
                        (domain_utilization + required_processing_rate_delta) * new_power_cost
                            - domain_utilization * current_power_cost,
                    )
                    .raw_value() as u64;
                }
            }
        }

        local_ktrace_instant!(
            QUEUE,
            "evaluate",
            "cpu" => cpu_num,
            "idle" => is_idle,
            "actual rate" => cpu_processing_rate,
            "max rate" => load.max_processing_rate,
            "deadline utilization" => load.deadline_utilization,
            "fair utilization" => load.fair_utilization,
            "fair weight total" => load.fair_weight_total.raw_value(),
            "current required rate" => current_required_processing_rate,
            "new required rate" => new_required_processing_rate,
            "fair deficit" => candidate.fair_deficit,
            "fair headroom" => candidate.fair_headroom,
            "estimated power delta nw" => candidate.estimated_power_delta_nw,
        );

        candidate
    }

    fn is_admissible(&self) -> bool {
        self.deadline_required_processing_rate <= self.max_processing_rate
    }

    fn capacity_shortfall(&self) -> SchedProcessingRate {
        if self.is_admissible() {
            SchedProcessingRate::from_raw(0)
        } else {
            self.deadline_required_processing_rate - self.max_processing_rate
        }
    }

    /// Returns the amount of the thread's demand this candidate cannot supply: for a fair
    /// thread its projected deficit under weighted sharing (which already accounts for the
    /// candidate's deadline load and for squeezing its other fair threads), for a deadline
    /// thread the capacity shortfall. Zero means the thread fits.
    fn deficit(&self, demand: &ThreadDemand) -> SchedUtilization {
        if demand.is_fair {
            self.fair_deficit
        } else {
            SchedUtilization::from_raw(self.capacity_shortfall().raw_value())
        }
    }

    /// Returns true if an admissible deadline thread placed on this candidate runs immediately,
    /// without waiting behind competing deadline work.
    ///
    /// When `demand.deadline_wake_affinity` is enabled, the thread's last CPU also qualifies
    /// while busy with fair work only (`deadline_utilization == 0` after `candidate_load`, net
    /// of the thread's own cached demand), because a deadline thread preempts fair work
    /// immediately and the last CPU is the cache-warm choice. Other busy CPUs do not qualify, so
    /// that when the last CPU is unavailable or has competing deadline work the search still
    /// reaches an idle CPU. `deadline_utilization == 0` is a conservative proxy for "no runnable
    /// deadline thread": under power level control another blocked deadline thread's cached
    /// demand keeps the candidate from being treated as running at once.
    fn runs_at_once(&self, demand: &ThreadDemand) -> bool {
        self.is_idle
            || (demand.deadline_wake_affinity
                && self.cpu == demand.woken_thread_last_cpu
                && self.deadline_utilization == SchedUtilization::from_raw(0))
    }

    /// Returns true if the load balancing objectives and constraints are
    /// sufficiently met that candidate selection can stop on this candidate.
    fn is_sufficient(&self, demand: &ThreadDemand) -> bool {
        self.is_sufficient_with_policy(demand, demand.fair_placement_affinity)
    }

    /// `is_sufficient` under an explicit fair placement affinity `policy`.
    fn is_sufficient_with_policy(
        &self,
        demand: &ThreadDemand,
        policy: boot_options::FairPlacementAffinity,
    ) -> bool {
        let fits = self.deficit(demand) == SchedUtilization::from_raw(0);

        // Bypass the remaining conditions for synchronous wakeups. For normal wakeups, the
        // current thread's CPU will be INVALID_CPU to indicate that it should not affect the
        // placement decision.
        if self.cpu == demand.current_thread_cpu {
            return fits;
        }

        // For a fair thread, any idle CPU in the thread's own cluster that fits its demand is
        // good enough to stop the search: no CPU outside the cluster can rank higher under
        // `is_better_than`, and within the cluster all CPUs share the same capacity and power
        // domain.
        //
        // If the estimated power is non-zero (i.e. there is an active energy model), a deadline
        // thread keeps searching so the search converges on the lowest power candidate that
        // also meets the admission control criteria.
        // TODO(https://fxbug.dev/448196664): Consider adding a configurable
        // threshold to terminate the search if the estimated power cost is
        // acceptably low.
        if demand.is_fair {
            match policy {
                // An unloaded CPU is good enough wherever it is: the search order visits the
                // last CPU and its cluster first, so the first candidate under the threshold is
                // the nearest one.
                boot_options::FairPlacementAffinity::QueueTime => {
                    fits && self.queue_time_ns <= INTRA_CLUSTER_THRESHOLD
                }
                _ => fits && self.is_idle && self.is_last_cluster,
            }
        } else {
            fits && self.runs_at_once(demand) && self.estimated_power_delta_nw == 0
        }
    }

    /// Returns the leading tie-break keys for a fair thread under `policy` (lower is better):
    ///
    /// - `cluster`: last cluster, then idle. A busy CPU in the last cluster beats an idle CPU
    ///   elsewhere, which keeps cache affinity but leaves a thread whose demand is not yet
    ///   known behind other work in a small cluster.
    /// - `idle`: idle, then last cluster. Any idle CPU beats a busy CPU in the last
    ///   cluster, including an idle CPU of a slower class.
    /// - `headroom`: available (idle, or projected headroom covers the demand), then last
    ///   cluster, then idle. Keeps light threads in their cluster, but on a heterogeneous device
    ///   it kept too many waking threads behind busy CPUs (see the boot option).
    /// - `queue-time` (default): not a tuple; see `is_better_than_with_policy`, which orders by
    ///   estimated queue time within a cluster and leaves the last cluster only above
    ///   `INTER_CLUSTER_THRESHOLD`.
    fn fair_affinity_criteria(
        &self,
        policy: boot_options::FairPlacementAffinity,
    ) -> (bool, bool, bool) {
        match policy {
            boot_options::FairPlacementAffinity::Cluster => {
                (!self.is_last_cluster, !self.is_idle, false)
            }
            boot_options::FairPlacementAffinity::Idle => {
                (!self.is_idle, !self.is_last_cluster, false)
            }
            boot_options::FairPlacementAffinity::Headroom => {
                (!self.is_available, !self.is_last_cluster, !self.is_idle)
            }
            // Unreachable for the comparison (handled before the tuple); order by idle for the
            // trace key and any future caller.
            boot_options::FairPlacementAffinity::QueueTime => {
                (!self.is_idle, !self.is_last_cluster, false)
            }
        }
    }

    /// Returns true if this candidate is a better alternative than the current target.
    fn is_better_than(&self, current_target: &Self, demand: &ThreadDemand) -> bool {
        self.is_better_than_with_policy(current_target, demand, demand.fair_placement_affinity)
    }

    /// `is_better_than` under an explicit fair placement affinity `policy`.
    fn is_better_than_with_policy(
        &self,
        current_target: &Self,
        demand: &ThreadDemand,
        policy: boot_options::FairPlacementAffinity,
    ) -> bool {
        local_ktrace_instant!(
            QUEUE,
            "compare",
            "Current cpu" => current_target.cpu,
            "Current cluster" => current_target.cluster as u64,
            "Current deficit" => current_target.deficit(demand),
            "Current idle" => current_target.is_idle,
            "Candidate cpu" => self.cpu,
            "Candidate cluster" => self.cluster as u64,
            "Candidate deficit" => self.deficit(demand),
            "Candidate idle" => self.is_idle,
        );

        // Feasibility first: the candidate that leaves less of the thread's demand unmet wins,
        // when the difference is more than noise. This is what keeps a thread off a CPU that
        // cannot supply it, regardless of cluster. The noise margin applies to the projected
        // fair share only; a deadline thread's demand is exact, so any shortfall separates a
        // CPU that cannot admit it from one that can.
        let candidate_deficit = self.deficit(demand);
        let current_deficit = current_target.deficit(demand);
        let margin =
            if demand.is_fair { PLACEMENT_DEFICIT_MARGIN } else { SchedUtilization::from_raw(0) };
        if candidate_deficit + margin < current_deficit {
            return true;
        }
        if current_deficit + margin < candidate_deficit {
            return false;
        }

        if demand.is_fair {
            if policy == boot_options::FairPlacementAffinity::QueueTime {
                // A CPU in the thread's last cluster with at most `INTER_CLUSTER_THRESHOLD`
                // queued beats any other CPU: cache affinity is kept unless the whole cluster
                // is loaded. Otherwise the least estimated queue time wins (an idle CPU has
                // none), the last cluster breaking ties, then the least deadline load. The key
                // is a strict weak ordering whichever cluster the search started in.
                let key = |c: &Self| {
                    (
                        !(c.is_last_cluster && c.queue_time_ns <= INTER_CLUSTER_THRESHOLD),
                        c.queue_time_ns,
                        !c.is_last_cluster,
                        c.deadline_utilization,
                    )
                };
                return key(self) < key(current_target);
            }

            // Among candidates that serve the thread about equally well, weigh the last
            // cluster (cache affinity) against CPUs that are available now according to the
            // placement affinity policy (see `fair_affinity_criteria`), then prefer the lowest
            // power cost, then the largest projected fair headroom and weight entitlement, then
            // the least deadline-loaded.
            let candidate_lead =
                (self.fair_affinity_criteria(policy), self.estimated_power_delta_nw);
            let current_lead = (
                current_target.fair_affinity_criteria(policy),
                current_target.estimated_power_delta_nw,
            );
            if candidate_lead != current_lead {
                return candidate_lead < current_lead;
            }

            // With variable demand, headroom carries the unused capacity of the candidate's other
            // fair threads, which is noisy for threads that run in brief bursts; differences
            // within `PLACEMENT_HEADROOM_MARGIN` are a tie so that the earlier candidate (the
            // thread's last CPU first) keeps its affinity. Without it, headroom is the discrete
            // weight entitlement and compares exactly.
            if demand.variable_demand_enabled {
                if self.fair_headroom > current_target.fair_headroom + PLACEMENT_HEADROOM_MARGIN {
                    return true;
                }
                if current_target.fair_headroom > self.fair_headroom + PLACEMENT_HEADROOM_MARGIN {
                    return false;
                }
            } else if self.fair_headroom != current_target.fair_headroom {
                return self.fair_headroom > current_target.fair_headroom;
            }

            let candidate_criteria =
                (core::cmp::Reverse(self.fair_entitlement), self.deadline_utilization);
            let current_criteria = (
                core::cmp::Reverse(current_target.fair_entitlement),
                current_target.deadline_utilization,
            );
            return candidate_criteria < current_criteria;
        }

        // Deadline threads are placed for power once they fit; the declared demand is exact,
        // so there is no projected share to compare. Because candidates are evaluated in
        // affinity order starting from the thread's last CPU and a candidate replaces the
        // target only when strictly better, an idle CPU elsewhere does not displace a last CPU
        // that `runs_at_once` when `deadline_wake_affinity` is enabled; suppress the
        // `fair_utilization` tie-breaker in that case to preserve that tie across power domains,
        // and otherwise prefer squeezing less fair work.
        let candidate_runs_at_once = self.runs_at_once(demand);
        let current_runs_at_once = current_target.runs_at_once(demand);
        let candidate_fair_tiebreak = if demand.deadline_wake_affinity && candidate_runs_at_once {
            SchedUtilization::from_raw(0)
        } else {
            self.fair_utilization
        };
        let current_fair_tiebreak = if demand.deadline_wake_affinity && current_runs_at_once {
            SchedUtilization::from_raw(0)
        } else {
            current_target.fair_utilization
        };
        let candidate_criteria = (
            self.estimated_power_delta_nw,
            self.deadline_utilization,
            !candidate_runs_at_once,
            candidate_fair_tiebreak,
        );
        let current_criteria = (
            current_target.estimated_power_delta_nw,
            current_target.deadline_utilization,
            !current_runs_at_once,
            current_fair_tiebreak,
        );

        candidate_criteria < current_criteria
    }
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
/// `current_thread` and `next_thread` must point to valid `Thread` instances,
/// their thread locks must be held exclusively, and no active references to
/// their `SchedulerState` may be held across this call.
unsafe fn sched_trace_context_switch(
    current_thread: *mut Thread,
    next_thread: *mut Thread,
    current_cpu: CpuNum,
) {
    // SAFETY: `current_thread` and `next_thread` are valid with their thread locks held
    // exclusively. Each `SchedulerState` borrow is a non-overlapping temporary expression
    // so `current_thread == next_thread` does not alias.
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
                (*Thread::scheduler_state_raw(current_thread))
                    .get_weight_or_packed_deadline_params()
            },
            "incoming_weight" => if Thread::is_idle_ptr(next_thread) {
                IDLE_WEIGHT
            } else {
                (*Thread::scheduler_state_raw(next_thread))
                    .get_weight_or_packed_deadline_params()
            },
        );
    }
}

/// Writes a thread wakeup record to the ktrace buffer. This is always enabled
/// so that user mode tracing can track which threads are waking.
///
/// # Safety
/// `thread` must point to a valid `Thread` whose thread lock is held exclusively,
/// no active references to its `SchedulerState` may be held across this call, and
/// the current CPU must have a valid current thread.
unsafe fn sched_trace_wakeup(thread: *mut Thread, target_cpu: CpuNum) {
    let current_thread = super::thread::current_get();
    // SAFETY: `thread` is valid with its lock held exclusively, and `current_thread` is valid
    // on the current CPU (`is_idle` and `tid` are immutable after thread initialization).
    unsafe {
        if !Thread::is_idle_ptr(current_thread) {
            ktrace::thread_wakeup!(
                "kernel:sched",
                target_cpu,
                Thread::tid_ptr(thread),
                "weight" => if Thread::is_idle_ptr(thread) {
                    IDLE_WEIGHT
                } else {
                    (*Thread::scheduler_state_raw(thread))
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
                    (*Thread::scheduler_state_raw(thread))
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

    /// # Safety
    /// The caller must ensure interrupts are disabled or preemption state is valid,
    /// and if a `ChainLockTransaction` is active, it holds either 0 locks or only
    /// `current_thread`'s lock (finalized, with no conflicting `ChainLockProof` or
    /// live borrow of `current_thread`'s lock-protected state).
    pub unsafe fn reschedule_mask(cpus_to_reschedule_mask: CpuMask) {
        // Does the local CPU need to be preempted?
        let local_mask = cpu_num_to_mask(crate::arch_rs::curr_cpu_num());
        let local_cpu = cpus_to_reschedule_mask & local_mask;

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

    /// A helper function used by `find_active_scheduler_for_thread` and
    /// `unblock_common`. Returns a target CPU to place the given thread on, but does
    /// not lock that scheduler, meaning that an active scheduler can become
    /// deactivated before the caller locks it.
    ///
    /// Typically, users will want to use `find_active_scheduler_for_thread` instead,
    /// which locks the selected scheduler and confirms it is still active (or is the
    /// thread's sole hard-pinned CPU while offline).
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// - `thread` points to a valid, initialized `Thread` that is not currently
    ///   enqueued in any `RunQueue`, with no live `&mut` references to `thread` or
    ///   its `SchedulerState`.
    /// - `thread`'s lock is held at least shared.
    /// - Interrupts are disabled, no scheduler's `queue_lock_` is held
    ///   (`TA_EXCL(queue_lock_)`), and per-CPU `Scheduler`s are initialized (and for
    ///   `UnblockType::Synchronous`, the current CPU has a valid current `Thread`).
    ///
    /// Guarantees that the returned `CpuNum` is an initialized CPU index in
    /// `0..PerCpu::processor_count()` (never `INVALID_CPU`, panicking if no valid
    /// target CPU exists).
    pub unsafe fn find_target_cpu(thread: *mut Thread, unblock_type: UnblockType) -> CpuNum {
        let trace = local_ktrace_begin_scope!(COMMON, "find_target");

        // Determine the set of CPUs the thread is allowed to run on.
        let current_cpu = crate::arch_rs::curr_cpu_num();
        let active_mask = peek_active_mask();
        let processor_count = PerCpu::processor_count();
        // SAFETY: `thread` is valid and its lock is held by the caller.
        let (available_mask, hard_affinity, soft_affinity) = unsafe {
            let thread_state = &*Thread::scheduler_state_raw(thread);
            (
                thread_state.get_target_cpu_mask(active_mask, processor_count),
                thread_state.hard_affinity,
                thread_state.soft_affinity,
            )
        };

        if available_mask == 0 {
            // SAFETY: `thread` is valid.
            unsafe { panic_no_available_cpu(thread, hard_affinity, soft_affinity, active_mask) };
        }

        local_ktrace_instant!(
            DETAILED,
            "target_mask",
            "online" => super::mp::get_online_mask(),
            "active" => active_mask,
        );

        // Evaluate the bandwidth demand of the woken thread, which will include the
        // bandwidth of the current thread for synchronous wakeups.
        // SAFETY: `thread` is valid and its lock is held by the caller.
        let demand = unsafe { ThreadDemand::get(thread, unblock_type) };

        // Find a suitable target CPU, usually starting at the last CPU the task ran
        // on, if any. Candidates are considered in order of best to worst potential
        // cache affinity.
        let last_cpu = demand.initial_cpu();
        let starting_cpu = if last_cpu != INVALID_CPU { last_cpu } else { current_cpu };

        // Loop over the search set for CPU the task last ran on to find a suitable
        // target.
        let mut target_queue = CandidatePlacement::empty();

        // Acquire the queue lock of the current CPU to ensure that the power domain
        // set for the current CPU doesn't change until the search is complete.
        // TODO(https://fxbug.dev/448191466): Move the energy model into the ZBI and
        // allocate power domain data structures only during early init, removing
        // the need for locking or snapshotting.
        // SAFETY: `current_cpu` is a valid CPU number.
        let scheduler = unsafe { scheduler_get(current_cpu) };
        // SAFETY: `scheduler` is valid, interrupts are disabled, and its `queue_lock_`
        // is not already held.
        let guard = unsafe { QueueLockGuard::acquire(scheduler) };

        // SAFETY: `scheduler` is valid and `guard` holds its `queue_lock_`.
        let power_level_control_enabled = unsafe { (*scheduler).power_level_control_is_enabled() };

        // SAFETY: `starting_cpu` is a valid CPU number (`< PerCpu::processor_count()`).
        let search_set = &unsafe { PerCpu::get(starting_cpu) }.search_set;

        for entry in search_set.const_iterator() {
            let candidate_cpu = entry.cpu;
            let candidate_available = (available_mask & cpu_num_to_mask(candidate_cpu)) != 0;

            if candidate_available {
                // SAFETY: `candidate_cpu` is valid, and `scheduler`'s `queue_lock_` is held by `_guard`.
                let candidate_queue = unsafe {
                    CandidatePlacement::evaluate(
                        candidate_cpu,
                        &demand,
                        scheduler,
                        power_level_control_enabled,
                    )
                };

                if !target_queue.is_valid || candidate_queue.is_better_than(&target_queue, &demand)
                {
                    target_queue = candidate_queue;

                    // Stop searching when the load balancing criteria have been sufficiently met.
                    if target_queue.is_sufficient(&demand) {
                        break;
                    }
                }
            }
        }

        drop(guard);

        if target_queue.cpu == INVALID_CPU {
            // SAFETY: `thread` is valid.
            unsafe { panic_no_available_cpu(thread, hard_affinity, soft_affinity, active_mask) };
        }

        // Locality is relative to the CPU the thread last ran on, not to where the search
        // started (which is the migration target during a demand-driven migration).
        let is_local = if unblock_type == UnblockType::Normal {
            demand.woken_thread_last_cpu == target_queue.cpu
        } else {
            demand.current_thread_cpu == target_queue.cpu
        };
        counter_wakeup_add(unblock_type == UnblockType::Synchronous, is_local);

        ktrace::end_scope!(
            trace,
            "last_cpu" => demand.woken_thread_last_cpu,
            "target_cpu" => target_queue.cpu,
        );

        target_queue.cpu
    }

    /// Attempts to steal work from other busy CPUs and move it to the local run
    /// queues. Returns a pointer to the stolen thread that is now associated with
    /// the local `Scheduler` instance, or a null thread pointer if no work was
    /// stolen.
    ///
    /// # Safety
    /// The caller must ensure `self` is the current CPU's `Scheduler`, that
    /// interrupts are disabled, and that `self`'s `queue_lock_` is NOT held.
    pub unsafe fn steal_work(
        &self,
        now: SchedTime,
        processing_rate: SchedProcessingRate,
    ) -> DequeueResult {
        let _trace = local_ktrace_begin_scope!(DETAILED, "StealWork");
        let current_cpu = self.this_cpu();
        let current_cpu_mask = cpu_num_to_mask(current_cpu);
        let active_cpu_mask = peek_active_mask();
        let variable_demand_enabled = variable_demand_placement_enabled();
        // SAFETY: `exported_*` fields are atomic shadow values.
        let (max_processing_rate, deadline_utilization) = unsafe {
            (
                SchedProcessingRate::from_raw(
                    (*self.state.get()).exported_max_processing_rate.load(),
                ),
                SchedUtilization::from_raw(
                    (*self.state.get()).exported_deadline_utilization.load(),
                ),
            )
        };

        let search_set = &PerCpu::get_current().search_set;

        let queue_time_policy =
            fair_placement_affinity() == boot_options::FairPlacementAffinity::QueueTime;
        for entry in search_set.const_iterator() {
            if entry.cpu != current_cpu && (active_cpu_mask & cpu_num_to_mask(entry.cpu)) != 0 {
                // SAFETY: `entry.cpu` is a valid CPU number.
                let scheduler = unsafe { scheduler_get(entry.cpu) };

                // SAFETY: `cluster` is immutable after init.
                let same_cluster = unsafe { (*self.state.get()).cluster } == entry.cluster;

                // Under the `queue-time` policy, only steal fair threads across clusters from a
                // CPU that has more than `INTER_CLUSTER_THRESHOLD` of estimated queue time; a
                // lightly loaded cluster keeps its threads' cache affinity. Deadline threads are
                // not affected: a CPU with deadline load is still visited for them, and only the
                // fair queue is left alone.
                let mut allow_fair_steal = true;
                if !same_cluster && queue_time_policy {
                    // SAFETY: `scheduler` is valid, and the `exported_*` fields are atomic
                    // shadows readable without its `queue_lock_`.
                    let (source_queue_time, source_deadline_utilization) = unsafe {
                        let state = (*scheduler).state.get();
                        (
                            queue_time_from_load(
                                SchedUtilization::from_raw(
                                    (*state).exported_fair_utilization.load(),
                                ),
                                SchedProcessingRate::from_raw(
                                    (*state).exported_processing_rate.load(),
                                ),
                            ),
                            (*state).exported_deadline_utilization.load(),
                        )
                    };
                    if source_queue_time <= INTER_CLUSTER_THRESHOLD {
                        if source_deadline_utilization == 0 {
                            continue;
                        }
                        allow_fair_steal = false;
                    }
                }

                // SAFETY: `scheduler` is valid, interrupts are disabled, and no `queue_lock_` is held.
                let _guard = unsafe { QueueLockGuard::acquire(scheduler) };

                // Check if the scheduler is still active. If it's not, ignore it because
                // `migrate_unpinned_threads` will move the threads off of it.
                // SAFETY: `scheduler` is valid and `_guard` holds its `queue_lock_`.
                if !unsafe { (*scheduler).is_scheduler_active_locked() } {
                    continue;
                }

                // TODO(b/430139320): Disabled until root cause of x64 pessimization is
                // understood and addressed.
                //
                // Only attempt to steal from CPUs that have more than one task, avoiding
                // unnecessary overhead when a task was just added to an idle CPU but the
                // CPU has not started running the new task (i.e. when this CPU wins the
                // race to acquire the target CPU's queue lock after the singular task is
                // queued).
                //
                // if unsafe { (*scheduler).runnable_task_count() } <= 1 {
                //     continue;
                // }

                // Returns true if the given thread can run on this CPU. We only need R/O
                // access to the thread's scheduler state, which we have because we are
                // holding the queue lock for a thread which belongs to that queue.
                let check_affinity = |thread: *mut Thread| -> bool {
                    // SAFETY: `thread` is enqueued in `scheduler`, whose `queue_lock_` is held,
                    // so its affinity masks are stable; the raw accessor avoids forming a
                    // reference because `thread`'s lock is not held.
                    let effective_cpu_mask = unsafe {
                        SchedulerState::get_effective_cpu_mask_raw(
                            Thread::scheduler_state_raw(thread),
                            active_cpu_mask,
                        )
                    };
                    (current_cpu_mask & effective_cpu_mask) != 0
                };

                // Common routine for stealing from a run queue.
                let steal_from_queue = |run_queue: *mut RunQueue,
                                        is_fair: bool,
                                        predicate: &dyn Fn(*mut Thread) -> bool|
                 -> Option<DequeueResult> {
                    let _trace_steal = local_ktrace_begin_scope!(COMMON, "sched_steal");

                    // Convert the monotonic eligible time to variable time and potentially
                    // snap the virtual timeline forward when stealing from the fair queue.
                    let mut eligible_time = now;
                    if is_fair {
                        // SAFETY: `scheduler`'s `queue_lock_` is held by `_guard`, which also
                        // synchronizes access to `run_queue`.
                        let front_opt = unsafe {
                            eligible_time = (*scheduler).monotonic_to_variable(eligible_time);
                            (*run_queue).front()
                        };
                        if let Some(earliest_thread) = front_opt {
                            // SAFETY: `earliest_thread` is enqueued in `scheduler`, whose
                            // `queue_lock_` is held. Project `start_time` via raw pointer.
                            let earliest_start = unsafe {
                                (*Thread::scheduler_state_raw(earliest_thread)).start_time
                            };
                            if eligible_time < earliest_start {
                                COUNTER_FAIR_TIMELINE_SNAP_COUNT.add(1);
                                let snap_time = earliest_start - eligible_time;
                                COUNTER_FAIR_TIMELINE_SNAP_TIME
                                    .add(snap_time.into_fixed().raw_value());

                                // SAFETY: `scheduler`'s `queue_lock_` is held by `_guard`.
                                unsafe {
                                    (*(*scheduler).state.get())
                                        .fair_affine_transform
                                        .snap(now, earliest_start);
                                }
                                eligible_time = earliest_start;
                            }
                        }
                    }

                    // SAFETY: `run_queue` belongs to `scheduler`, whose `queue_lock_` is held.
                    let thread = unsafe {
                        find_earliest_eligible_thread(&*run_queue, eligible_time, predicate)
                    };
                    if thread.is_null() {
                        return None;
                    }

                    // Remove the thread from the source run queue and record that it was
                    // stolen by this CPU.
                    // SAFETY: `thread` is enqueued in `run_queue` and `scheduler`'s `queue_lock_`
                    // is held by `_guard`.
                    unsafe {
                        debug_assert!(check_affinity(thread));
                        debug_assert!(!Thread::has_migrate_fn_ptr(thread));
                        debug_assert_eq!(
                            (*Thread::scheduler_queue_state_raw(thread)).disposition(),
                            QueueDisposition::Enqueued
                        );
                        pin_run_queue(run_queue).erase_raw(thread);
                        (*scheduler).remove(now, thread, current_cpu);
                        debug_assert_eq!(
                            (*Thread::scheduler_queue_state_raw(thread)).disposition(),
                            QueueDisposition::Stolen
                        );
                        (*scheduler).trace_thread_queue_event(
                            ktrace::intern_string!("tqe_deque_steal_work"),
                            thread,
                        );
                    }

                    if is_fair {
                        // SAFETY: `thread` was just stolen under `scheduler`'s `queue_lock_`.
                        // Project `start_time` and `finish_time` via raw pointer.
                        let (start_time, finish_time) = unsafe {
                            let state_ptr = Thread::scheduler_state_raw(thread);
                            ((*state_ptr).start_time, (*state_ptr).finish_time)
                        };
                        // SAFETY: `scheduler`'s `queue_lock_` is held by `_guard`.
                        let (mono_start, mono_finish) = unsafe {
                            (
                                (*scheduler).variable_to_monotonic(start_time),
                                (*scheduler).variable_to_monotonic(finish_time),
                            )
                        };
                        return Some(DequeueResult {
                            thread,
                            mono_start_time_ns: mono_start,
                            mono_finish_time_ns: mono_finish,
                        });
                    }

                    Some(DequeueResult::from_thread(thread))
                };

                // Returns true if the given thread in the run queue meets the criteria to
                // run on this CPU. Don't attempt to steal any threads which are
                // currently in the process of being scheduled.
                let deadline_predicate = |thread: *mut Thread| -> bool {
                    // SAFETY: `thread` is enqueued in `scheduler`, whose `queue_lock_` is held.
                    // We use `EffectiveProfile::deadline_raw` to avoid forming `&EffectiveProfile`
                    // without `thread`'s lock.
                    let is_scheduleable = unsafe {
                        let state_ptr = Thread::scheduler_state_raw(thread);
                        let ep_ptr = &raw const (*state_ptr).effective_profile;
                        EffectiveProfile::deadline_raw(ep_ptr).utilization <= processing_rate
                    };
                    // SAFETY: `thread` is valid and `scheduler`'s `queue_lock_` is held.
                    check_affinity(thread)
                        && is_scheduleable
                        && !unsafe { Thread::has_migrate_fn_ptr(thread) }
                };

                // Attempt to find a critical deadline thread that can run on this CPU.
                // SAFETY: `scheduler`'s `queue_lock_` is held by `_guard`.
                if let Some(res) = steal_from_queue(
                    unsafe { (*scheduler).critical_deadline_queue_mut() },
                    false,
                    &deadline_predicate,
                ) {
                    return res;
                }

                // Attempt to find a deadline thread that can run on this CPU.
                // SAFETY: `scheduler`'s `queue_lock_` is held by `_guard`.
                if let Some(res) = steal_from_queue(
                    unsafe { (*scheduler).deadline_queue_mut() },
                    false,
                    &deadline_predicate,
                ) {
                    return res;
                }

                // Attempt to find a fair thread that can run on this CPU.
                if !allow_fair_steal {
                    continue;
                }
                // Returns true if the given thread in the run queue meets the criteria to
                // run on this CPU (see `should_steal_fair`). When variable demand placement is
                // enabled, a fair thread whose estimated demand exceeds what this CPU can supply
                // within `PLACEMENT_DEFICIT_MARGIN` is left where it is: it is better off sharing
                // a larger CPU than owning this one, and stealing it would undo a placement or
                // demand-driven migration that put it there. This mirrors the deadline predicate
                // above.
                //
                // Crossing clusters costs the thread its cache affinity, so a thread is only
                // stolen from another cluster if its projected share on this CPU exceeds its
                // projected share where it is by `STEAL_SHARE_MARGIN`, or its weight-only
                // entitlement here exceeds its fair headroom there (given the source's other
                // threads' consumption, ignoring transient deadline load) by
                // `STEAL_SHARE_MARGIN`. Merely fitting on this CPU does not justify pulling a
                // momentarily preempted thread off a larger cluster.
                // SAFETY: `scheduler`'s `queue_lock_` is held by `_guard`.
                let (source_max_rate, source_deadline_util, source_fair_util, source_weight) = unsafe {
                    (
                        SchedProcessingRate::from_raw(
                            (*(*scheduler).state.get()).exported_max_processing_rate.load(),
                        ),
                        (*scheduler).normalized_utilization(),
                        (*scheduler).fair_demand(),
                        (*scheduler).weight_total(),
                    )
                };
                let fair_predicate = |thread: *mut Thread| -> bool {
                    // SAFETY: `thread` is enqueued in `scheduler`, whose `queue_lock_` is held,
                    // so its scheduler state is stable; project via raw pointer since `thread`'s
                    // lock is not held.
                    // The source's other fair threads' consumption is its measured fair demand
                    // less this thread's own estimate, whether or not variable demand placement
                    // uses that estimate for the thread's own demand.
                    let (thread_demand, thread_weight, source_other_fair_util) = unsafe {
                        let state_ptr = Thread::scheduler_state_raw(thread);
                        let thread_estimate = ThreadDemand::variable_utilization(
                            (*state_ptr).expected_runtime_ns,
                            true,
                        );
                        (
                            if variable_demand_enabled {
                                thread_estimate
                            } else {
                                SchedUtilization::from_raw(0)
                            },
                            (*state_ptr).effective_profile.weight,
                            core::cmp::max(
                                source_fair_util - thread_estimate,
                                SchedUtilization::from_raw(0),
                            ),
                        )
                    };
                    // SAFETY: `thread` is valid and `scheduler`'s `queue_lock_` is held.
                    check_affinity(thread)
                        && should_steal_fair(
                            thread_demand,
                            thread_weight,
                            same_cluster,
                            max_processing_rate,
                            deadline_utilization,
                            source_max_rate,
                            source_deadline_util,
                            source_other_fair_util,
                            source_weight,
                        )
                        && !unsafe { Thread::has_migrate_fn_ptr(thread) }
                };

                // SAFETY: `scheduler`'s `queue_lock_` is held by `_guard`.
                if let Some(res) = steal_from_queue(
                    unsafe { (*scheduler).fair_run_queue_mut() },
                    true,
                    &fair_predicate,
                ) {
                    return res;
                }
            }
        }

        DequeueResult::empty()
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

    /// Dumps the state of the run queue to stdout.
    ///
    /// # Safety
    /// Interrupts must be disabled, `queue_lock_` must not be held, and `stdout()` must be
    /// initialized.
    #[inline]
    pub unsafe fn dump(&self, queue_state_only: bool) {
        // SAFETY: Forwarded from the caller; `stdout()` points to `gStdout`.
        unsafe { self.dump_to(libc::stdio::stdout(), queue_state_only) };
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
    /// Used by routines in `kernel/thread.rs` who need to change the current thread's state, but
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

    /// Finds an appropriate CPU for `thread`, locks that scheduler, confirms that it
    /// is either active or is `thread`'s sole hard-pinned CPU while offline, and
    /// invokes `action(thread, target)` with `target`'s `queue_lock_` held.
    ///
    /// This method may search for a target CPU more than once if an unpinned
    /// thread's initially chosen scheduler becomes deactivated before it is locked.
    /// Returns `target`'s `CpuNum` if `target` is active, or `INVALID_CPU` if
    /// `target` is inactive (so callers do not send a reschedule IPI to an offline
    /// CPU).
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// - `thread` points to a valid, initialized `Thread` that is not currently
    ///   enqueued in any `RunQueue`, with no live `&mut` references to `thread` or
    ///   its `SchedulerState`.
    /// - `thread`'s lock is held at least shared.
    /// - Interrupts are disabled, no scheduler's `queue_lock_` is held
    ///   (`TA_EXCL(queue_lock_)`), and per-CPU `Scheduler`s are initialized.
    /// - `action` does not release `target`'s `queue_lock_` or invoke functions that
    ///   require `TA_EXCL(queue_lock_)`.
    ///
    /// Guarantees that `action` is invoked with the same `thread` pointer and a
    /// valid initialized `&Scheduler` whose `queue_lock_` is held with interrupts
    /// disabled and for which either `target.is_scheduler_active_locked()` holds or
    /// `thread`'s `hard_affinity` equals `cpu_num_to_mask(target.this_cpu())`, and
    /// that the returned `CpuNum` is `target.this_cpu()` when active or
    /// `INVALID_CPU` when inactive.
    pub unsafe fn find_active_scheduler_for_thread<F>(thread: *mut Thread, mut action: F) -> CpuNum
    where
        F: FnMut(*mut Thread, &Scheduler),
    {
        loop {
            // SAFETY: On entry and across retries (after `_target_queue_guard` drops
            // at the end of the block), `thread` is valid, not enqueued, and locked
            // without `&mut` aliases, interrupts remain disabled, no `queue_lock_` is
            // held, and per-CPU `Scheduler`s are initialized. `find_target_cpu`
            // returns an initialized CPU index `< PerCpu::processor_count()`, so
            // `scheduler_get(target_cpu)` yields a valid initialized `Scheduler`
            // whose `queue_lock_` is held by `_target_queue_guard` while `target` is
            // borrowed and `hard_affinity` is read under `thread`'s lock.
            unsafe {
                let target_cpu = Self::find_target_cpu(thread, UnblockType::Normal);
                let target_ptr = scheduler_get(target_cpu);
                let _target_queue_guard = QueueLockGuard::acquire(target_ptr);
                let target = &*target_ptr;
                let is_active = target.is_scheduler_active_locked();
                let is_pinned_to_target = !is_active && {
                    core::hint::cold_path();
                    (*Thread::scheduler_state_raw(thread)).hard_affinity
                        == cpu_num_to_mask(target_cpu)
                };
                if is_active || is_pinned_to_target {
                    action(thread, target);
                    return if is_active { target_cpu } else { INVALID_CPU };
                }
            }
            COUNTER_FIND_TARGET_CPU_RETRIES.add(1);
        }
    }

    /// Runs the migration functions of threads in the `save_state_list`, placing
    /// the threads in their target `RunQueue`s when done.
    ///
    /// Note that this method is called while holding the special "sched token"
    /// used during reschedule operations. As a result, it is an absolute
    /// requirement that any threads we lock in this method are not discoverable
    /// and lockable from another scheduler that is also holding the "sched token."
    /// Failure to meet this requirement will result in deadlock.
    ///
    /// # Safety
    /// The caller must ensure that:
    /// - Interrupts are disabled and `self`'s `queue_lock_` is not held (`TA_EXCL(queue_lock_)`).
    /// - An active `ChainLockTransaction` is registered on the current CPU using
    ///   the reserved scheduler token (`TA_REQ(chainlock_transaction_token)`).
    #[inline]
    pub unsafe fn process_save_state_list(&self) {
        debug_assert!(crate::arch_rs::ints_disabled());

        // Move the `save_state_list` to a local, stack allocated list. This allows us to relinquish
        // the `queue_lock` for the rest of the method.
        //
        // This runs on every reschedule. `cpp_scheduler_lock_queue` and
        // `cpp_scheduler_unlock_queue` are inlined across the language boundary, so the common
        // empty case is one call to `rust_monitored_spinlock_acquire`, a load and test of the list
        // head, and one call to `rust_monitored_spinlock_release`. Like every `QueueLockGuard`
        // acquisition, it takes the raw `MonitoredSpinLock`, which lockdep does not validate.
        // TODO(https://fxbug.dev/537458631)
        // SAFETY: `self` is valid, interrupts are disabled, and `queue_lock_` is not
        // held. `_guard` holds `queue_lock_` while checking and moving `save_state_list`.
        let local_save_state_list = unsafe {
            let sched_ptr = core::ptr::from_ref(self).cast_mut();
            let _guard = QueueLockGuard::acquire(sched_ptr);
            let tail = self.tail_ptr();
            if (*tail).save_state_list.is_empty() {
                return;
            }
            core::mem::take(&mut (*tail).save_state_list)
        };

        // SAFETY: `local_save_state_list` is non-empty, and the caller's requirements are
        // forwarded.
        unsafe { Self::process_save_state_list_slow(local_save_state_list) };
    }

    /// Slow path of `process_save_state_list`: migrates every thread in the
    /// (non-empty) list `local_save_state_list` and destroys the list.
    ///
    /// Kept out of line and cold so that the migration loop's stack usage and
    /// spills stay off the hot reschedule path.
    ///
    /// # Safety
    /// Same as `process_save_state_list`.
    #[cold]
    #[inline(never)]
    unsafe fn process_save_state_list_slow(mut local_save_state_list: SaveStateList) {
        // SAFETY: The caller guarantees an active `ChainLockTransaction` on the
        // current CPU.
        let token = unsafe { ChainLockTransaction::assert_active() };
        ChainLockTransaction::active_ref(&token)
            .restart(clt_tag!("Scheduler::ProcessSaveStateList (restart)"), &token);

        let current_cpu = crate::arch_rs::curr_cpu_num();
        let mut cpus_to_reschedule_mask: CpuMask = 0;
        while let Some(to_migrate) = local_save_state_list.pop_front() {
            let to_migrate = to_migrate.as_ptr();

            // Acquire the thread's lock without backing off using an explicit retry
            // loop because the current thread's lock is held and ChainLock::Acquire
            // asserts that no chain locks are currently held to avoid misuse in the
            // general case. We also currently hold the special "sched token", meaning
            // that we will win arbitration against any other chainlock transaction.
            //
            // This is safe to do here because we can guarantee that no other scheduler
            // holds or is attempting to acquire the locks of any of the threads in this
            // `save_state_list`. The only context in which schedulers attempt to acquire
            // the locks of threads in other schedulers is during the `steal_work`
            // routine. However, that routine only looks for threads in the `RunQueue`s
            // (not `save_state_list`s) and also does not steal threads that have
            // migration functions. Therefore, it is impossible for another scheduler to
            // be fighting over this thread's lock.
            // SAFETY: `to_migrate` is a valid `Thread` popped from `save_state_list`, so
            // its lock is valid; see above for why acquiring it without backoff while
            // holding the current thread's lock cannot deadlock.
            unsafe {
                let to_migrate_lock = thread_get_lock(to_migrate);
                while !(*to_migrate_lock).try_acquire_with_options(
                    AllowFinalized::No,
                    RecordBackoff::No,
                    &token,
                ) {
                    Self::arch_yield();
                }
            }

            // TODO(rudymathu): Threads placed in the `save_state_list` via an `unblock`
            // operation already performed a `find_target_cpu` call. In a future
            // optimization, we should be able to reuse that value here and avoid
            // another CPU search, provided that the CPU is still online and load
            // balancing constraints still hold.
            // SAFETY: `to_migrate`'s lock is held with interrupts disabled, and inside
            // the closure `target`'s `queue_lock_` is held.
            let target_cpu = unsafe {
                Self::find_active_scheduler_for_thread(to_migrate, |thread, target| {
                    let now = SchedTime::from_raw(crate::platform_rs::timer::current_mono_time().0);
                    target.insert(now, thread, Placement::Migration);
                })
            };

            // Only invoke the Save stage if the thread actually moved off `current_cpu`
            // (`find_active_scheduler_for_thread` can re-select `current_cpu` if
            // soft-affinity or unblocking target CPUs deactivated in the interim).
            if target_cpu != current_cpu {
                // SAFETY: `to_migrate` is valid and its lock is still held exclusively.
                unsafe { Thread::call_migrate_fn_locked_ptr(to_migrate, MigrateStage::Save) };
            }

            cpus_to_reschedule_mask |= cpu_num_to_mask(target_cpu);
            // SAFETY: `to_migrate` is valid and its lock was acquired above in this loop
            // iteration.
            unsafe { (*thread_get_lock(to_migrate)).release(&token) };
        }
        ChainLockTransaction::finalize(&token);

        // Issue reschedule IPIs to CPUs with migrated threads.
        if cpus_to_reschedule_mask != 0 {
            super::mp::reschedule(cpus_to_reschedule_mask, 0);
        }

        // The list is now empty; this ends its lifetime.
        drop(local_save_state_list);
    }

    /// Migrates any threads that can run on other CPUs off of the current CPU.
    ///
    /// # Safety
    ///
    /// The caller must ensure that the current CPU's `Scheduler` is initialized, interrupts are
    /// disabled, and no `ChainLockTransaction`, `queue_lock_`, or `Thread::get_list_lock()` is held
    /// (`TA_EXCL(chainlock_transaction_token, queue_lock_)`).
    pub unsafe fn migrate_unpinned_threads_curr_cpu() {
        // SAFETY: The caller guarantees the current CPU's `Scheduler` is initialized, interrupts
        // are disabled, and no `ChainLockTransaction`, `queue_lock_`, or `Thread::get_list_lock()`
        // is held.
        unsafe {
            let sched = scheduler_get(crate::arch_rs::curr_cpu_num());
            Self::migrate_unpinned_threads(sched);
        }
    }

    /// Migrates any threads that can run on other CPUs off of the current CPU.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// - `this` points to the current CPU's initialized `Scheduler`
    ///   (`(*this).this_cpu() == curr_cpu_num()`).
    /// - Interrupts are disabled.
    /// - No `ChainLockTransaction`, `queue_lock_`, or `Thread::get_list_lock()` is held
    ///   (`TA_EXCL(chainlock_transaction_token, queue_lock_)`).
    pub(crate) unsafe fn migrate_unpinned_threads(this: *mut Self) {
        let _trace = local_ktrace_begin_scope!(COMMON, "sched_migrate_unpinned");
        let current_cpu = crate::arch_rs::curr_cpu_num();
        // SAFETY: `this` points to an initialized `Scheduler`.
        debug_assert_eq!(unsafe { (*this).this_cpu() }, current_cpu);
        let mut cpus_to_reschedule_mask: CpuMask = 0;

        // Flag this scheduler as deactivating and inactive under `queue_lock_` so any
        // thread whose `last_cpu` is `current_cpu` that unblocks (or updates its CPU
        // affinity) with an unexecuted migration function during deactivation queues
        // onto `this`'s `save_state_list` without spinning on `thread_lock`, and has
        // its `Save` stage run on `current_cpu` before `save_state_list` is drained
        // and `cpu_deactivating` is cleared below.

        // SAFETY: `this` is the current CPU's initialized `Scheduler`, interrupts
        // are disabled, and neither `queue_lock_`, `Thread::get_list_lock()`, nor an
        // active `ChainLockTransaction` is held, and `current_cpu` is the current CPU
        // with `thread::init_early()` already completed. All reads and writes of
        // `cpu_deactivating` and `ACTIVE_SCHEDULERS` for `this` occur under `this`'s
        // `queue_lock_`, so `Ordering::Relaxed` is synchronized by `queue_lock_`.
        unsafe {
            {
                let _queue_guard = QueueLockGuard::acquire(this);
                (*(*this).state.get())
                    .cpu_deactivating
                    .store(true, core::sync::atomic::Ordering::Relaxed);

                // Flag this CPU as inactive under `queue_lock_` so new unpinned threads
                // are not placed onto its run queues while existing unpinned threads are
                // migrated off (threads hard-pinned exclusively to this CPU remain queued
                // here until it returns online).
                (*this).set_is_active(false);
            }

            // Call all migrate functions for non-running threads last run on the
            // current CPU (both blocked threads and any pinned READY threads that
            // will remain queued on this CPU while offline). Unpinned READY threads
            // and any threads pushed onto `save_state_list` while `cpu_deactivating`
            // is true will also have their Save stage invoked (idempotently via
            // `migrate_pending_`) as they are moved off this scheduler below.
            Thread::call_migrate_fn_for_cpu(current_cpu);
        }

        // Dequeue one migratable READY thread at a time under `queue_lock_` into
        // `QueueDisposition::Stolen` (`stolen_by = current_cpu`), mirroring
        // `steal_work`, before releasing `queue_lock_` to acquire the thread's
        // `ChainLock` and place it onto an active scheduler. Transitioning each
        // thread out of `Enqueued` before dropping `queue_lock_` prevents a
        // concurrent `Scheduler::set_cpu_affinity` on another CPU from racing to
        // dequeue, run, or exit the thread while `queue_lock_` is released.
        // `save_state_list` is drained afterward in the same critical section
        // that clears `cpu_deactivating`.
        let current_cpu_mask = cpu_num_to_mask(current_cpu);

        let finish_migrating_thread = |mut dequeue_result: DequeueResult,
                                       trace_save_state: bool|
         -> CpuNum {
            let thread = dequeue_result.thread;
            debug_assert!(!thread.is_null());

            // SAFETY: `thread` was just dequeued into `QueueDisposition::Stolen` (or
            // popped from `local_save_state_list`) and cannot be scheduled or exit
            // before `target.insert` below, so `thread` remains valid.
            let thread_lock = unsafe { &*thread_get_lock(thread) };
            single_chain_lock_guard!(
                _guard,
                IRQ_SAVE_OPTION,
                thread_lock,
                clt_tag!("Scheduler::MigrateUnpinnedThreads")
            );

            if trace_save_state && SCHEDULER_QUEUE_TRACING_ENABLED {
                // SAFETY: `this` is valid, interrupts are disabled, `this`'s
                // `queue_lock_` is not currently held, and holding both `_guard` and
                // `_queue_guard` synchronizes `trace_thread_queue_event`.
                unsafe {
                    let _queue_guard = QueueLockGuard::acquire(this);
                    (*this).trace_thread_queue_event(
                        ktrace::intern_string!("tqe_deque_migrate_unpinned_save_state"),
                        thread,
                    );
                }
            }

            // Apply any pending fair variable-to-monotonic timeline conversion now
            // that `thread`'s lock is held exclusively (skipped automatically if
            // `thread` transitioned to deadline while `queue_lock_` was dropped).
            // SAFETY: `thread` is valid, not enqueued in any `RunQueue`, and locked
            // exclusively by `_guard` with no aliasing references.
            unsafe { dequeue_result.update_thread_timeline() };

            // Call the Save stage of the thread's migration function if it last ran on
            // this CPU (`last_cpu` may be `INVALID_CPU` if `thread` has never run or
            // another CPU if a previous migration is already pending).
            // SAFETY: `thread` is valid and its lock is held exclusively by `_guard`.
            unsafe {
                if (*Thread::scheduler_state_raw(thread)).last_cpu == current_cpu {
                    Thread::call_migrate_fn_locked_ptr(thread, MigrateStage::Save);
                }
            }

            let insert_now = SchedTime::from_raw(crate::platform_rs::timer::current_mono_time().0);
            // SAFETY: `thread` is valid, `ThreadState::Ready`, non-idle, and not
            // enqueued in any `RunQueue`, with its lock held by `_guard`, no aliasing
            // references, interrupts disabled, and no `queue_lock_` held. Inside the
            // callback, `target`'s `queue_lock_` is held.
            unsafe {
                Self::find_active_scheduler_for_thread(thread, |thread, target| {
                    // Finish the transition and add the thread to the new target queue.
                    // The Restore stage of the migration function will be called on the
                    // new CPU the next time the thread becomes scheduled.
                    debug_assert!(
                        !core::ptr::eq(core::ptr::from_ref(target), this.cast_const())
                            || !target.is_scheduler_active_locked()
                    );
                    target.insert(insert_now, thread, Placement::Migration);
                })
            }
        };

        loop {
            // SAFETY:
            // - `QueueLockGuard::acquire(this)` / `(*this).*`: `this` is valid, interrupts are
            //   disabled, `queue_lock_` is not currently held, and `_queue_guard` holds `this`'s
            //   `queue_lock_` throughout the scan and `QueueDisposition::Stolen` dequeue.
            // - `&*run_queue`: `run_queue` points to an initialized `RunQueue` in `this`
            //   synchronized by `_queue_guard`, with no live `&mut RunQueue` during the
            //   `front_cursor()` scan (the shared borrow ends before
            //   `pin_run_queue(run_queue).erase_raw(found)`).
            // - `Thread::scheduler_state_raw` / `Thread::scheduler_queue_state_raw` /
            //   `pin_run_queue` / `erase_raw` / `remove`: `hard_affinity`, `start_time`, and
            //   `finish_time` are stable under `queue_lock_` for enqueued `Ready` threads, and
            //   projecting them via raw pointers avoids forming `&SchedulerState` without holding
            //   `consider`'s thread lock.
            let next_to_migrate = unsafe {
                let _queue_guard = QueueLockGuard::acquire(this);
                let dequeue_now =
                    SchedTime::from_raw(crate::platform_rs::timer::current_mono_time().0);

                let dequeue_from_queue = |run_queue: *mut RunQueue,
                                          is_fair: bool,
                                          trace_tag: &'static ktrace::InternedString|
                 -> Option<DequeueResult> {
                    let mut found: *mut Thread = core::ptr::null_mut();
                    let mut cursor = (&*run_queue).front_cursor();
                    while cursor.is_valid() {
                        let consider = cursor.as_raw_ptr();
                        cursor.move_next();

                        // Leave threads hard-pinned exclusively to `current_cpu` queued
                        // here until `current_cpu` returns online; migrate all others.
                        if (*Thread::scheduler_state_raw(consider)).hard_affinity
                            != current_cpu_mask
                        {
                            found = consider;
                            break;
                        }
                    }
                    if found.is_null() {
                        return None;
                    }

                    debug_assert_eq!(
                        (*Thread::scheduler_queue_state_raw(found)).disposition(),
                        QueueDisposition::Enqueued
                    );
                    pin_run_queue(run_queue).erase_raw(found);
                    (*this).remove(dequeue_now, found, current_cpu);
                    debug_assert_eq!(
                        (*Thread::scheduler_queue_state_raw(found)).disposition(),
                        QueueDisposition::Stolen
                    );
                    (*this).trace_thread_queue_event(trace_tag, found);

                    if is_fair {
                        let state_ptr = Thread::scheduler_state_raw(found);
                        let mono_start = (*this).variable_to_monotonic((*state_ptr).start_time);
                        let mono_finish = (*this).variable_to_monotonic((*state_ptr).finish_time);
                        Some(DequeueResult {
                            thread: found,
                            mono_start_time_ns: mono_start,
                            mono_finish_time_ns: mono_finish,
                        })
                    } else {
                        Some(DequeueResult::from_thread(found))
                    }
                };

                let deadline_tag = ktrace::intern_string!("tqe_deque_migrate_unpinned_deadline");
                dequeue_from_queue(
                    (*this).fair_run_queue_mut(),
                    true,
                    ktrace::intern_string!("tqe_deque_migrate_unpinned_fair"),
                )
                .or_else(|| {
                    dequeue_from_queue((*this).critical_deadline_queue_mut(), false, deadline_tag)
                })
                .or_else(|| dequeue_from_queue((*this).deadline_queue_mut(), false, deadline_tag))
            };

            let Some(dequeue_result) = next_to_migrate else {
                break;
            };
            let target_cpu = finish_migrating_thread(dequeue_result, false);
            cpus_to_reschedule_mask |= cpu_num_to_mask(target_cpu);
        }

        // SAFETY: `this` is valid, interrupts are disabled, and `queue_lock_` is not
        // currently held. Under `_queue_guard`, clearing `cpu_deactivating` while
        // taking `save_state_list` into `local_save_state_list` guarantees that no
        // subsequent `unblock_common` or `set_cpu_affinity` can push onto `this`'s
        // `save_state_list` while `this` remains inactive.
        let mut local_save_state_list = unsafe {
            let _queue_guard = QueueLockGuard::acquire(this);
            let state = (*this).state.get();
            debug_assert!((*state).cpu_deactivating.load(core::sync::atomic::Ordering::Relaxed));
            (*state).cpu_deactivating.store(false, core::sync::atomic::Ordering::Relaxed);
            core::mem::take(&mut (*(*this).tail_ptr()).save_state_list)
        };

        while let Some(thread) = local_save_state_list.pop_front() {
            let target_cpu =
                finish_migrating_thread(DequeueResult::from_thread(thread.as_ptr()), true);
            cpus_to_reschedule_mask |= cpu_num_to_mask(target_cpu);
        }
        // The list is now empty; this ends its lifetime.
        drop(local_save_state_list);

        drop(_trace);
        if cpus_to_reschedule_mask != 0 {
            // SAFETY: Interrupts are disabled and no locks are held.
            unsafe { Self::reschedule_mask(cpus_to_reschedule_mask) };
        }
    }

    /// Sets the mask of valid CPUs that `thread` may run on. If a new mask
    /// is set, the thread will be migrated to satisfy the new constraint.
    ///
    /// # Safety
    /// The caller must ensure `thread` points to a valid, initialized `Thread`, that
    /// no `ChainLockTransaction` is active, and that `thread`'s lock is not held
    /// (`TA_EXCL(chainlock_transaction_token, thread.get_lock())`).
    pub unsafe fn set_cpu_affinity(
        thread: *mut Thread,
        affinity: CpuMask,
        affinity_type: AffinityType,
    ) -> CpuMask {
        if cfg!(debug_assertions) {
            let active_mask = peek_active_mask();
            debug_assert!(
                affinity_type == AffinityType::Soft || (affinity & active_mask) != 0,
                "Attempted to set affinity mask to {:#x}, which has no overlap of active CPUs {:#x}.",
                affinity,
                active_mask
            );
        }

        // SAFETY: `thread` is a valid initialized `Thread` per caller contract.
        let thread_lock = unsafe { thread_get_lock(thread) };
        // SAFETY: `thread` is a valid initialized `Thread` per caller contract.
        let state_ptr = unsafe { Thread::scheduler_state_raw(thread) };

        ChainLockTransaction::until_done(
            IRQ_SAVE_OPTION,
            clt_tag!("Scheduler::SetCpuAffinity"),
            |token| -> TransactionResult<CpuMask> {
                // SAFETY: `thread_lock` is valid and this is the first lock acquired in `token`.
                unsafe { (*thread_lock).acquire_first_in_chain(token) };

                // Mutating the affinity mask in the scheduler state requires holding both
                // the thread lock and the container lock, if any.
                //
                // TODO(johngro): It is really easy to mess this requirement up. Is there a
                // better way to statically assert these requirements?
                //
                // TODO(eieio): Why does the wait queue lock need to be held when updating
                // the affinity mask of a blocked thread? Only scheduling needs to read the
                // affinity mask and make decisions based on it, and even then only tracing
                // needs to read the affinity mask while holding only the queue lock. How
                // are wait queues different than the no container case wrt affinity?
                // SAFETY: `thread_lock` is held exclusively.
                let thread_state = unsafe { (*state_ptr).state };

                // The thread was woken with a migration function pending while the
                // CPU it was headed for was deactivating: `unblock_common` set it
                // READY and pushed it on that CPU's `save_state_list` without
                // assigning a current CPU, and it stays there until that CPU's next
                // reschedule processes the list and places it through
                // `find_active_scheduler_for_thread`, which reads the affinity masks
                // under the thread lock. There is no container to synchronize with
                // and no run queue to move it between: just update the mask and let
                // the pending placement honor it.
                // SAFETY: `thread_lock` is held exclusively.
                if thread_state == ThreadState::Ready
                    && unsafe { (*state_ptr).curr_cpu } == INVALID_CPU
                {
                    ChainLockTransaction::finalize(token);
                    // SAFETY: `thread_lock` is held exclusively and `thread` is not in
                    // any run queue.
                    let previous_affinity =
                        unsafe { set_affinity(&mut *state_ptr, affinity, affinity_type) };
                    // SAFETY: `thread_lock` was acquired above in `token`.
                    unsafe { (*thread_lock).release(token) };
                    return TransactionResult::Value(previous_affinity);
                }

                // The thread container is a scheduler.
                if (thread_state == ThreadState::Running) || (thread_state == ThreadState::Ready) {
                    let trace = local_ktrace_begin_scope!(COMMON, "sched_migrate");
                    ChainLockTransaction::finalize(token);

                    // SAFETY: `thread_lock` is held exclusively.
                    let curr_cpu = unsafe { (*state_ptr).curr_cpu };
                    debug_assert_ne!(curr_cpu, INVALID_CPU);
                    let thread_cpu_mask = cpu_num_to_mask(curr_cpu);
                    let mut cpus_to_reschedule_mask = 0;
                    let mut find_new_target_cpu = false;
                    let previous_affinity;

                    {
                        // SAFETY: `curr_cpu` is a valid CPU number, interrupts are disabled by
                        // `IRQ_SAVE_OPTION`, and `queue_lock_` is not already held.
                        let (scheduler_ptr, _queue_guard, scheduler, disposition, stolen_by) = unsafe {
                            let scheduler_ptr = scheduler_get(curr_cpu);
                            let queue_guard = QueueLockGuard::acquire(scheduler_ptr);
                            let scheduler = &*scheduler_ptr;
                            scheduler.assert_in_scheduler(thread);
                            let queue_state = &*Thread::scheduler_queue_state_raw(thread);
                            (
                                scheduler_ptr,
                                queue_guard,
                                scheduler,
                                queue_state.disposition(),
                                queue_state.stolen_by,
                            )
                        };

                        // Set the affinity before determining if the thread needs to move.
                        // Evaluate staleness against `get_target_cpu_mask` so that a thread
                        // running or enqueued on a disallowed active CPU still migrates if its
                        // newly hard-pinned target CPU is currently offline, while a thread
                        // already queued on its sole offline pinned CPU stays put.
                        let processor_count = PerCpu::processor_count();
                        // SAFETY: Both `thread_lock` and `scheduler`'s `queue_lock_` are held.
                        let (prev_aff, target_cpu_mask) = unsafe {
                            let prev = set_affinity(&mut *state_ptr, affinity, affinity_type);
                            let target_mask = (*state_ptr)
                                .get_target_cpu_mask(peek_active_mask(), processor_count);
                            (prev, target_mask)
                        };
                        previous_affinity = prev_aff;
                        let stale_curr_cpu =
                            target_cpu_mask != 0 && (thread_cpu_mask & target_cpu_mask) == 0;

                        if thread_state == ThreadState::Running {
                            debug_assert_eq!(disposition, QueueDisposition::Associated);
                            if stale_curr_cpu {
                                cpus_to_reschedule_mask |= thread_cpu_mask;
                            }
                        } else {
                            debug_assert_eq!(thread_state, ThreadState::Ready);
                            debug_assert_ne!(disposition, QueueDisposition::Unassociated);

                            if disposition == QueueDisposition::Associated {
                                // The thread is transitioning to RUNNING: `curr_cpu` is correct.
                                COUNTER_UPDATE_IN_TRANSITION.add(1);
                                if stale_curr_cpu {
                                    cpus_to_reschedule_mask |= thread_cpu_mask;
                                }
                            } else if disposition == QueueDisposition::Stolen {
                                // The thread is being stolen: `curr_cpu` is incorrect, use
                                // `stolen_by`.
                                COUNTER_UPDATE_IN_TRANSITION.add(1);
                                debug_assert_ne!(stolen_by, INVALID_CPU);
                                let stealing_cpu_mask = cpu_num_to_mask(stolen_by);
                                let stale_stealing_cpu = target_cpu_mask != 0
                                    && (stealing_cpu_mask & target_cpu_mask) == 0;
                                if stale_stealing_cpu {
                                    cpus_to_reschedule_mask |= stealing_cpu_mask;
                                }
                            } else {
                                // The READY thread is waiting in the run queue: `curr_cpu` is
                                // correct.
                                debug_assert_eq!(disposition, QueueDisposition::Enqueued);
                                if stale_curr_cpu {
                                    let now = SchedTime::from_raw(
                                        crate::platform_rs::timer::current_mono_time().0,
                                    );
                                    // SAFETY: Both `thread_lock` and `scheduler`'s `queue_lock_`
                                    // are held while `thread` is enqueued on `scheduler`.
                                    unsafe {
                                        scheduler.erase_from_queue(thread);
                                        scheduler.remove_thread_locked(now, thread);
                                    }

                                    // Execute the migrate function inline if the thread is on the
                                    // local CPU. Otherwise, if the last CPU it ran on is active or
                                    // deactivating, add it to that scheduler's save state list and
                                    // reschedule if active to process the list.
                                    // SAFETY: `thread_lock` and `scheduler`'s `queue_lock_` are
                                    // held; this function holds `thread`'s lock through the raw
                                    // `thread_lock` only, so no proof or guard for it exists. For
                                    // `push_front_raw`, `thread` is non-null and cannot be
                                    // destroyed while it is in `save_state_list` (invariant 3 of
                                    // `RustSchedulerTail::save_state_list`).
                                    unsafe {
                                        if Thread::has_migrate_fn_ptr(thread)
                                            && {
                                                core::hint::cold_path();
                                                !Thread::migrate_pending_ptr(thread)
                                            }
                                            && (*state_ptr).last_cpu == curr_cpu
                                            && (*state_ptr).last_cpu
                                                != crate::arch_rs::curr_cpu_num()
                                        {
                                            let is_active = scheduler.is_scheduler_active_locked();
                                            if is_active || scheduler.is_cpu_deactivating_locked() {
                                                (*(*scheduler_ptr).tail_ptr())
                                                    .save_state_list
                                                    .push_front_raw(
                                                        core::ptr::NonNull::new_unchecked(thread),
                                                    );
                                                if is_active {
                                                    cpus_to_reschedule_mask |= thread_cpu_mask;
                                                }
                                            } else {
                                                find_new_target_cpu = true;
                                            }
                                        } else {
                                            find_new_target_cpu = true;
                                        }
                                    }
                                }
                            }
                        }
                    }

                    // Find a new target CPU for the thread.
                    if find_new_target_cpu {
                        // SAFETY: `thread_lock` is held exclusively.
                        debug_assert_eq!(unsafe { (*state_ptr).state }, ThreadState::Ready);
                        let current_cpu = crate::arch_rs::curr_cpu_num();

                        // Find a new CPU for the thread and add it to the queue.
                        // SAFETY: `thread` is valid with `thread_lock` held and interrupts
                        // disabled. Inside the callback, `target`'s `queue_lock_` is held.
                        let target_cpu = unsafe {
                            Self::find_active_scheduler_for_thread(thread, |thread, target| {
                                let now = SchedTime::from_raw(
                                    crate::platform_rs::timer::current_mono_time().0,
                                );
                                target.insert(now, thread, Placement::Migration);
                            })
                        };

                        // Call the migration function if the thread actually migrated away from
                        // `current_cpu` (`find_active_scheduler_for_thread` can re-select
                        // `current_cpu` if soft-affinity target CPUs deactivated after
                        // `queue_lock_` was released). This is a no-op if there is no migration
                        // function or the Save state has already been invoked.
                        // SAFETY: `state_ptr` belongs to `thread` and `thread_lock` is held
                        // exclusively.
                        if target_cpu != current_cpu
                            && unsafe { (*state_ptr).last_cpu } == current_cpu
                        {
                            // SAFETY: `thread` is valid and `thread_lock` is held exclusively.
                            unsafe {
                                Thread::call_migrate_fn_locked_ptr(thread, MigrateStage::Save);
                            }
                        }

                        // Reschedule both CPUs to handle the run queue changes.
                        cpus_to_reschedule_mask |= cpu_num_to_mask(target_cpu) | thread_cpu_mask;
                    }

                    ktrace::end_scope!(trace);
                    // SAFETY: `thread_lock` was acquired above in `token`.
                    unsafe { (*thread_lock).release(token) };
                    // SAFETY: Interrupts are disabled and `token` now holds 0 locks.
                    unsafe { Self::reschedule_mask(cpus_to_reschedule_mask) };
                    return TransactionResult::Value(previous_affinity);
                }

                // The thread container is a wait queue.
                // TODO(eieio): Why do we need to synchronize the affinity mask with the
                // wait queue?
                if thread_state == ThreadState::Blocked {
                    // SAFETY: `thread` is in `ThreadState::Blocked` and `thread_lock` is held; this
                    // function holds `thread`'s lock through the raw `thread_lock` only, so no
                    // proof or guard for it exists.
                    let wq_lock = unsafe {
                        let wq = thread_blocking_wait_queue(thread);
                        debug_assert!(!wq.is_null());
                        wait_queue_get_lock(wq)
                    };

                    // SAFETY: `wq_lock` is valid and `token` is active and unfinalized.
                    if !unsafe { (*wq_lock).acquire_or_backoff(token) } {
                        // SAFETY: `thread_lock` was acquired above in `token`.
                        unsafe { (*thread_lock).release(token) };
                        return Action::Backoff.into();
                    }

                    ChainLockTransaction::finalize(token);
                    // SAFETY: Both `thread_lock` and `wq_lock` are held exclusively.
                    let previous_affinity =
                        unsafe { set_affinity(&mut *state_ptr, affinity, affinity_type) };

                    // SAFETY: `wq_lock` and `thread_lock` were acquired above in `token`.
                    unsafe {
                        (*wq_lock).release(token);
                        (*thread_lock).release(token);
                    }
                    return TransactionResult::Value(previous_affinity);
                }

                // The thread has no container (e.g. SLEEPING, SUSPENDED).
                ChainLockTransaction::finalize(token);
                // SAFETY: `thread_lock` is held exclusively and `thread` has no container.
                let previous_affinity =
                    unsafe { set_affinity(&mut *state_ptr, affinity, affinity_type) };
                // SAFETY: `thread_lock` was acquired above in `token`.
                unsafe { (*thread_lock).release(token) };
                TransactionResult::Value(previous_affinity)
            },
        )
    }
}

/// Utility to set the correct affinity mask based on the affinity type.
/// Callers must hold the thread's lock and its container lock (if any) when
/// forming `state: &mut SchedulerState`.
fn set_affinity(
    state: &mut SchedulerState,
    mut affinity: CpuMask,
    affinity_type: AffinityType,
) -> CpuMask {
    match affinity_type {
        AffinityType::Hard => {
            core::mem::swap(&mut state.hard_affinity, &mut affinity);
        }
        AffinityType::Soft => {
            core::mem::swap(&mut state.soft_affinity, &mut affinity);
        }
    }
    affinity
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
/// - `thread` must point to a valid, initialized, non-idle `Thread` that is not in any scheduler
///   `RunQueue` or `SaveStateList`, whose lock is held by an active, finalized
///   `ChainLockTransaction` (`TA_REQ(chainlock_transaction_token)`, `TA_REL(thread->get_lock())`),
///   with no `ChainLockProof` or guard for it live, since this call releases that lock.
/// - Interrupts must be disabled, and no scheduler's `queue_lock_` may be held
///   (`TA_EXCL(queue_lock_)`).
unsafe fn unblock_raw(thread: *mut Thread) {
    let trace = local_ktrace_begin_scope!(COMMON, "sched_unblock");
    // SAFETY: The caller guarantees an active `ChainLockTransaction` on the current CPU.
    let token = unsafe { ChainLockTransaction::assert_active() };
    ChainLockTransaction::active_ref(&token).assert_finalized();
    let now = SchedTime::from_raw(crate::platform_rs::timer::current_mono_time().0);
    // SAFETY: `thread` is a valid `Thread` pointer and its lock is held by the caller, with no
    // proof or guard for it live (caller's contract).
    let targets = unsafe { unblock_common(thread, now, UnblockType::Normal) };
    // SAFETY: `thread` is a valid pointer to `Thread`.
    let lock = unsafe { thread_get_lock(thread) };
    // SAFETY: `lock` is a valid pointer to `ChainLock` and was held by the caller.
    unsafe { (*lock).release(&token) };
    drop(trace);
    // SAFETY: `Scheduler::reschedule_mask` is safe to call after releasing `thread`'s lock.
    unsafe { Scheduler::reschedule_mask(targets.mask()) };
}

/// Expects to receive a list of threads, all of whose locks are currently
/// held. It will drop each thread's lock after successfully assigning it to a
/// scheduler.
///
/// # Safety
/// - Every thread in `list` must be a valid, non-idle `Thread` whose lock is
///   held by an active, finalized `ChainLockTransaction`
///   (`TA_REQ(chainlock_transaction_token)`).
/// - Interrupts must be disabled.
unsafe fn unblock_list_raw(mut list: Pin<&mut UnblockList>) {
    let trace = local_ktrace_begin_scope!(COMMON, "sched_unblock_list");
    // SAFETY: The caller guarantees an active `ChainLockTransaction` on the current CPU.
    let token = unsafe { ChainLockTransaction::assert_active() };
    ChainLockTransaction::active_ref(&token).assert_finalized();
    let now = SchedTime::from_raw(crate::platform_rs::timer::current_mono_time().0);
    let mut reschedule_mask = 0;
    while let Some(thread) = list.as_mut().pop_back() {
        let thread = thread.as_ptr();
        // SAFETY: `thread` is a valid `Thread` popped from `list`.
        debug_assert!(!unsafe { Thread::is_idle_ptr(thread) });
        // SAFETY: `thread` is valid and its lock is held in `token`.
        let lock = unsafe { thread_get_lock(thread) };
        unsafe { (*lock).assert_acquired(&token) };
        // SAFETY: `thread` is valid and its lock is held, with no proof or guard for it live
        // (caller's contract).
        let targets = unsafe { unblock_common(thread, now, UnblockType::Normal) };
        reschedule_mask |= targets.mask();
        // SAFETY: `lock` is valid and held in `token`.
        unsafe { (*lock).release(&token) };
    }
    drop(trace);
    // SAFETY: All unblocked threads' locks have been released.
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
/// - `thread` must point to a valid, initialized, non-idle `Thread` that is not in any scheduler
///   `RunQueue` or `SaveStateList`, whose lock is held by an active, finalized
///   `ChainLockTransaction` (`TA_REQ(chainlock_transaction_token)`, `TA_REL(thread->get_lock())`),
///   with no `ChainLockProof` or guard for it live, since this call releases that lock.
/// - Interrupts must be disabled, and no scheduler's `queue_lock_` may be held
///   (`TA_EXCL(queue_lock_)`).
unsafe fn unblock_synchronous_raw(thread: *mut Thread) {
    let trace = local_ktrace_begin_scope!(COMMON, "sched_unblock_sync");
    // SAFETY: The caller guarantees an active `ChainLockTransaction` on the current CPU.
    let token = unsafe { ChainLockTransaction::assert_active() };
    ChainLockTransaction::active_ref(&token).assert_finalized();
    let now = SchedTime::from_raw(crate::platform_rs::timer::current_mono_time().0);
    // SAFETY: `thread` is valid and locked by the caller, with no proof or guard for it live
    // (caller's contract).
    let targets = unsafe { unblock_common(thread, now, UnblockType::Synchronous) };
    // SAFETY: `thread` is valid.
    let lock = unsafe { thread_get_lock(thread) };
    // SAFETY: `lock` is valid and held by the caller.
    unsafe { (*lock).release(&token) };
    drop(trace);

    // If there was a power level change we need to account for, reschedule those CPUs. But do not
    // reschedule the target CPU, if it is the current CPU.
    let current_cpu = crate::arch_rs::curr_cpu_num();
    if targets.target_cpu == current_cpu {
        // SAFETY: `Scheduler::reschedule_mask` is safe to call after releasing `thread`'s lock.
        unsafe { Scheduler::reschedule_mask(targets.cpus_to_reschedule) };
    } else {
        // SAFETY: `Scheduler::reschedule_mask` is safe to call after releasing `thread`'s lock.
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
    let sched = {
        // SAFETY: `current_thread` is valid and its lock is held by the caller, with no
        // conflicting reference or proof live; `state` is scoped to this block so no reference
        // remains live across `reschedule_common`.
        let state = unsafe { &mut *Thread::scheduler_state_raw(current_thread) };
        if state.effective_profile.is_fair() {
            // Update the virtual timeline in preparation for snapping the thread's
            // effective finish time to the current virtual time.
            let current_cpu = crate::arch_rs::curr_cpu_num();
            // SAFETY: `current_cpu` is a valid CPU number.
            let sched = unsafe { scheduler_get(current_cpu) };

            // If the thread is running in an eligible activation, expire the time slice
            // to push it into the next activation, potentially allowing other eligible
            // threads to run. However, if the start time is in the future, this thread
            // is running because there were no other eligible fair threads to run and
            // the eligible time was snapped forward. In that case, avoid pushing the
            // activation further into the future.
            let now = SchedTime::from_raw(crate::platform_rs::timer::current_mono_time().0);
            if state.start_time < now {
                state.time_slice_used_ns = state.time_slice_ns;
                Some(sched)
            } else {
                None
            }
        } else {
            None
        }
    };
    if let Some(sched) = sched {
        // SAFETY: `sched` and `current_thread` are valid, and `current_thread`'s
        // lock is the sole lock held in the active `ChainLockTransaction` with no
        // conflicting `ChainLockProof` or live borrow of its lock-protected state.
        unsafe {
            (*sched).reschedule_common(current_thread, trace.as_erased());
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

    {
        // SAFETY: `current_thread` is valid and its lock is held by the caller.
        let state = unsafe { &*Thread::scheduler_state_raw(current_thread) };
        debug_assert!(state.curr_cpu == current_cpu);
        debug_assert!(state.last_cpu == state.curr_cpu);
        debug_assert_eq!(state.state, ThreadState::Running);
    }

    // SAFETY: `current_cpu` is a valid CPU number.
    let sched = unsafe { scheduler_get(current_cpu) };
    // SAFETY: `sched` and `current_thread` are valid, and `current_thread`'s lock
    // is the sole lock held in the active `ChainLockTransaction` with no
    // conflicting `ChainLockProof` or live borrow of its lock-protected state.
    unsafe {
        (*sched).reschedule_common(current_thread, trace.as_erased());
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

    {
        // SAFETY: `current_thread` is valid and its lock is held by the caller.
        let state = unsafe { &*Thread::scheduler_state_raw(current_thread) };
        debug_assert!(state.curr_cpu == current_cpu);
        debug_assert!(state.last_cpu == state.curr_cpu);
    }

    // SAFETY: `current_cpu` is a valid CPU number.
    let sched = unsafe { scheduler_get(current_cpu) };
    // SAFETY: `sched` and `current_thread` are valid, and `current_thread`'s lock
    // is the sole lock held in the active `ChainLockTransaction` with no
    // conflicting `ChainLockProof` or live borrow of its lock-protected state.
    unsafe {
        (*sched).reschedule_common(current_thread, trace.as_erased());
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
        (*sched).reschedule_common(current_thread, trace.as_erased());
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
            ((*state_ptr).effective_profile.weight, (*state_ptr).expected_runtime_ns)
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
            let queue_state = &mut *Thread::scheduler_queue_state_raw(thread);

            let state = &mut *state_ptr;
            // We are becoming the idle thread. We should currently be running with a
            // fair (not deadline) profile, and we should not be holding any locks
            // (therefore, we should not be inheriting any profile pressure).
            debug_assert!(state.base_profile.is_fair());
            debug_assert_eq!(state.inherited_profile_values.total_weight.raw_value(), 0);
            debug_assert_eq!(state.inherited_profile_values.uncapped_utilization.raw_value(), 0);

            // We should also be the currently active thread on this core, but no
            // longer. We are about to either exit, or `unblock_idle`.
            debug_assert_eq!((*scheduler.state.get()).active_thread, thread);
            debug_assert!(scheduler.runnable_task_count() > 0);

            queue_state.on_remove(INVALID_CPU); // Set active to false.
            scheduler.set_active_thread(core::ptr::null_mut());

            let mut weight_total = scheduler.weight_total();
            weight_total -= state.effective_profile.weight;
            debug_assert!(weight_total.raw_value() >= 0);
            scheduler.set_weight_total(weight_total);

            let runnable_task_count = scheduler.runnable_task_count();
            scheduler.set_runnable_task_count(runnable_task_count - 1);

            let delta = SchedDuration::from_raw(-state.expected_runtime_ns.raw_value());
            scheduler.update_total_expected_runtime(delta);

            state
                .base_profile
                .set_fair_weight(SchedulerState::convert_priority_to_weight(IDLE_PRIORITY));
            state.effective_profile.mark_base_profile_changed();
            state.recompute_effective_profile();
        }
    }
}

/// Initializes a thread's scheduler state. See `Scheduler::initialize_thread`.
///
/// # Safety
/// - `thread` must point to a valid `Thread` whose lock is held exclusively by
///   the caller (`TA_REQ(thread->get_lock())`) before the thread is associated
///   with any scheduler or wait queue.
/// - `profile` must point to a valid, initialized `BaseProfile`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_kernel_scheduler_initialize_thread(
    thread: *mut Thread,
    profile: *const BaseProfile,
) {
    // SAFETY: Forwarded from the caller.
    unsafe { Scheduler::initialize_thread(thread, &*profile) };
}

impl Scheduler {
    /// Writes the CPU stats for the given CPU number to `out_stats`, forward
    /// projected to account for idle or normalized busy time elapsed since the
    /// last relevant state change.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `cpu_num` is a valid CPU number, that `out_stats`
    /// points to valid memory for a `CpuStats` structure, and that the target CPU's
    /// `queue_lock_` is not already held.
    unsafe fn project_cpu_stats(cpu_num: CpuNum, out_stats: *mut CpuStats) {
        debug_assert!((cpu_num as usize) < PerCpu::processor_count());

        // SAFETY: `cpu_num` is a valid CPU number, so `scheduler_get` and
        // `cpu_stats_get` return valid pointers.
        let (scheduler, percpu_stats_ptr) =
            unsafe { (scheduler_get(cpu_num), cpu_stats_get(cpu_num)) };

        // SAFETY: `scheduler` is valid and `queue_lock_` is not already held.
        let _guard = unsafe { QueueLockIrqSaveGuard::acquire(scheduler) };

        // Some CPU stats values are synchronized by the queue lock, while others are
        // updated via unsynchronized relaxed atomic writes. Copy word-by-word with
        // relaxed atomic loads to avoid formal data races on the unsynchronized
        // members, matching `concurrent::WellDefinedCopyFrom`.
        const WORD_COUNT: usize = {
            assert!(core::mem::size_of::<CpuStats>().is_multiple_of(core::mem::size_of::<u64>()));
            core::mem::size_of::<CpuStats>() / core::mem::size_of::<u64>()
        };
        let src_words = percpu_stats_ptr.cast::<core::sync::atomic::AtomicU64>();
        let dst_words = out_stats.cast::<u64>();
        for i in 0..WORD_COUNT {
            // SAFETY: Both `percpu_stats_ptr` and `out_stats` point to valid,
            // 8-byte-aligned `CpuStats` structs (`17 * 8 == 136` bytes).
            unsafe {
                let val = (*src_words.add(i)).load(core::sync::atomic::Ordering::Relaxed);
                dst_words.add(i).write(val);
            }
        }

        let now = SchedTime::from_raw(crate::platform_rs::timer::current_mono_time().0);
        // SAFETY: `out_stats` was initialized above and is exclusively owned by this call.
        let last_updated_instant = unsafe { (*out_stats).last_updated_instant };
        let duration_since_last_update_ns = now - SchedTime::from_raw(last_updated_instant);
        debug_assert!(
            duration_since_last_update_ns.raw_value() >= 0,
            "now={} last_updated_instant={} duration_since_last_update_ns={}",
            now.raw_value(),
            last_updated_instant,
            duration_since_last_update_ns.raw_value()
        );

        if peek_is_idle(cpu_num) {
            // SAFETY: `out_stats` is valid and exclusively owned by this call.
            unsafe {
                (*out_stats).idle_time += duration_since_last_update_ns.raw_value();
            }
        } else {
            // SAFETY: `scheduler` is valid and its `queue_lock_` is held by `_guard`.
            let rate = unsafe { (*scheduler).processing_rate() };
            let scaled = SchedDuration::from(duration_since_last_update_ns * rate).raw_value();
            // SAFETY: `out_stats` is valid and exclusively owned by this call.
            unsafe {
                (*out_stats).normalized_busy_time += scaled;
            }
        }
    }
}

/// `fmt::Write` adapter around a `*mut libc::stdio::FILE` that invokes [`libc::stdio::FILE::write_raw`]
/// without forming an exclusive `&mut FILE` reference over globally shared `FILE`s like `gStdout`.
struct RawFileWriter(*mut libc::stdio::FILE);

impl core::fmt::Write for RawFileWriter {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        // SAFETY: Construction of `RawFileWriter` in `dump_header`, `dump_thread`,
        // `dump_active_thread_to`, and `dump_fair_starvation` requires `self.0` to point to a
        // valid, initialized `FILE` whose `write` callback is sound to invoke for the duration of
        // the call.
        if unsafe { libc::stdio::FILE::write_raw(self.0, s.as_bytes()) } < 0 {
            Err(core::fmt::Error)
        } else {
            Ok(())
        }
    }
}

impl Scheduler {
    /// Writes the diagnostic header for this scheduler's queue state to `output_target`.
    ///
    /// Kept out of line so that its formatting temporaries are not live on the
    /// caller's frame while the run queues are walked under `queue_lock_`.
    ///
    /// # Safety
    /// The caller must hold `queue_lock_`, and `output_target` must point to a valid `FILE` for
    /// the duration of the call.
    #[inline(never)]
    unsafe fn dump_header(&self, output_target: *mut libc::stdio::FILE) {
        use core::fmt::Write;
        let state = self.state.get();
        let now = SchedTime::from_raw(crate::platform_rs::timer::current_mono_time().0);
        // SAFETY: The caller holds `queue_lock_`, synchronizing access to the run queues,
        // queued threads' `SchedulerState` fields, and `RustSchedulerState`.
        let (
            variable_now,
            min_weight,
            variable_eligible_time,
            monotonic_eligible_time,
            weight_total,
            min_utilization,
            norm_deadline_util,
            fair_period_raw,
            runnable_task_count,
            total_expected_runtime_raw,
            mono_ref_raw,
            var_ref_raw,
            slope,
        ) = unsafe {
            let variable_now = self.monotonic_to_variable(now);
            let mut min_weight = SchedWeight::from_raw(0);
            let mut variable_eligible_time = SchedTime::max();
            if !(*state).fair_run_queue.is_empty() {
                let root = (*state).fair_run_queue.root_cursor().as_raw_ptr();
                self.assert_in_scheduler(root);
                let root_state = Thread::scheduler_state_raw(root);
                min_weight = core::cmp::min(
                    (*state).active_thread_weight,
                    (*root_state).subtree_invariants.min_weight,
                );

                let front: &Thread = (*state).fair_run_queue.front().unwrap();
                self.assert_in_scheduler(front);
                let front_state = Thread::scheduler_state_raw(front);
                variable_eligible_time = (*front_state).start_time;
            }
            let monotonic_eligible_time = self.variable_to_monotonic(variable_eligible_time);
            let weight_total = (*state).weight_total;
            let min_utilization = if weight_total != SchedWeight::from_raw(0) {
                SchedUtilization::from(min_weight / weight_total)
            } else {
                SchedUtilization::from_raw(0)
            };
            let norm_deadline_util = self.normalized_utilization();
            (
                variable_now,
                min_weight,
                variable_eligible_time,
                monotonic_eligible_time,
                weight_total,
                min_utilization,
                norm_deadline_util,
                (*state).fair_period.raw_value(),
                (*state).runnable_task_count,
                (*state).total_expected_runtime_ns.raw_value(),
                (*state).fair_affine_transform.monotonic_reference_time.raw_value(),
                (*state).fair_affine_transform.variable_reference_time.raw_value(),
                (*state).fair_affine_transform.slope,
            )
        };
        // Fixed-point values are formatted through their `Display` impls so that the
        // formatting buffers live in the formatter's frame rather than here.
        let mut writer = RawFileWriter(output_target);
        let _ = write!(
            writer,
            "\tw_sum={} w_min={} T_v={} count={} ema_sum={}\n\
             \tU_{{c,sum}}={} U_{{v,min}}={}\n\
             \tnow={} vnow={} eligible={} veligible={}\n\
             \tmono_ref={} var_ref={} slope={}\n",
            weight_total,
            min_weight,
            fair_period_raw,
            runnable_task_count,
            total_expected_runtime_raw,
            norm_deadline_util,
            min_utilization,
            now.raw_value(),
            variable_now.raw_value(),
            monotonic_eligible_time.raw_value(),
            variable_eligible_time.raw_value(),
            mono_ref_raw,
            var_ref_raw,
            slope,
        );
    }

    /// Writes a single diagnostic line for `thread` to `output_target`.
    ///
    /// # Safety
    /// `thread` must point to a valid `Thread` associated with this scheduler,
    /// `output_target` must point to a valid `FILE` for the duration of the call,
    /// and the caller must hold `queue_lock_`.
    unsafe fn dump_thread(
        &self,
        output_target: *mut libc::stdio::FILE,
        thread: *const Thread,
        is_active: bool,
    ) {
        // SAFETY: `thread` is associated with this scheduler and `queue_lock_` is held.
        // We project fields through raw pointers rather than forming `&SchedulerState`
        // or `&EffectiveProfile` because `dirty_flags` and profile inputs may be
        // written concurrently under `thread`'s lock alone.
        let (
            discipline,
            weight,
            raw_start_time,
            raw_finish_time,
            time_slice_ns,
            remaining_time_slice_ns,
            expected_runtime_ns,
            effective_period,
        ) = unsafe {
            let state = Thread::scheduler_state_raw(thread);
            let ep = &raw const (*state).effective_profile;
            let raw_start_time = (*state).start_time;
            let raw_finish_time = (*state).finish_time;
            let time_slice_ns = (*state).time_slice_ns;
            let time_slice_used_ns = (*state).time_slice_used_ns;
            (
                EffectiveProfile::discipline_raw(ep),
                (*ep).weight,
                raw_start_time,
                raw_finish_time,
                time_slice_ns,
                time_slice_ns - time_slice_used_ns,
                (*state).expected_runtime_ns,
                raw_finish_time - raw_start_time,
            )
        };
        // Copied into its own local (not through the tuple above) so the name buffer
        // is materialized once on this frame.
        // SAFETY: `thread` is a valid `Thread`.
        let name = unsafe { thread_name(thread) };
        let prefix = if is_active { "->" } else { "  " };
        let mut writer = RawFileWriter(output_target);
        if discipline == SchedDiscipline::Fair {
            // A fair thread that is the active thread has start and finish
            // times on the monotonic timeline. All fair threads in run queues
            // have start and finish times on the variable timeline. Display all
            // start and finish times on the monotonic timeline for consistent
            // presentation.
            let start_time = if is_active {
                raw_start_time
            } else {
                // SAFETY: `queue_lock_` is held.
                unsafe { self.variable_to_monotonic(raw_start_time) }
            };
            let finish_time = if is_active {
                raw_finish_time
            } else {
                // SAFETY: `queue_lock_` is held.
                unsafe { self.variable_to_monotonic(raw_finish_time) }
            };
            let _ = writeln!(
                writer,
                "\t{} name={} weight={} start={} finish={} ts={} ema={} T_e={}",
                prefix,
                name,
                weight,
                start_time.raw_value(),
                finish_time.raw_value(),
                remaining_time_slice_ns.raw_value(),
                expected_runtime_ns.raw_value(),
                effective_period.raw_value(),
            );
        } else {
            // SAFETY: `thread` is a valid deadline thread associated with this scheduler
            // and `queue_lock_` is held.
            let (deadline, is_critical) = unsafe {
                let state = Thread::scheduler_state_raw(thread);
                let ep = &raw const (*state).effective_profile;
                (EffectiveProfile::deadline_raw(ep), self.is_critical_deadline_thread(thread))
            };
            let critical_str = if is_critical { "critical" } else { "" };
            let _ = writeln!(
                writer,
                "\t{} name={} deadline=({}, {}) start= {} finish= {} ts= {} ema= {} T_e= {} {}",
                prefix,
                name,
                deadline.capacity_ns.raw_value(),
                deadline.deadline_ns.raw_value(),
                raw_start_time.raw_value(),
                raw_finish_time.raw_value(),
                time_slice_ns.raw_value(),
                expected_runtime_ns.raw_value(),
                effective_period.raw_value(),
                critical_str,
            );
        }
    }
}

impl Scheduler {
    /// Dumps the state of the run queue to `output_target`.
    ///
    /// # Safety
    /// Interrupts must be disabled, `queue_lock_` must not be held on the calling CPU, no
    /// `ChainLockTransaction` may be active on the calling CPU, and `output_target` must point to a
    /// valid `FILE` for the duration of the call.
    pub unsafe fn dump_to(&self, output_target: *mut libc::stdio::FILE, queue_state_only: bool) {
        // We're about to acquire the `queue_lock` and write some things.
        // Depending on the output target, writing may end up calling `DLog::write`,
        // which may call `Event::Signal`, which may re-enter the Scheduler. If that
        // happens while we're holding the `queue_lock` that would be bad.
        // `DLog::write` has a hack that allows it to defer the Signal operation when
        // there's an active chain lock transaction. So even though we don't *need* a
        // chain lock transaction, we establish one anyway in order to leverage the
        // deferred Signal behavior and avoid a re-entrancy issue.
        //
        // TODO(https://fxbug.dev/331847876): Remove this hack once we have a better
        // solution to scheduler re-entrancy issues.
        ChainLockTransaction::until_done(
            NO_IRQ_SAVE_OPTION,
            clt_tag!("Scheduler::Dump"),
            |_token| {
                let sched = core::ptr::from_ref(self).cast_mut();
                // SAFETY: `self` is valid, interrupts are disabled by caller contract,
                // and `queue_lock_` is not already held.
                let _guard = unsafe { QueueLockGuard::acquire(sched) };

                // SAFETY: `_guard` holds `queue_lock_`.
                unsafe {
                    self.dump_header(output_target);
                }

                if !queue_state_only {
                    // SAFETY:
                    // - `_guard` holds `queue_lock_`, synchronizing access to `active_thread` and
                    //   the three run queues (`critical_deadline_run_queue`, `deadline_run_queue`,
                    //   and `fair_run_queue`) and ensuring no `&mut RunQueue` exists during the
                    //   iteration.
                    // - `self.state.get()` and `&*run_queue`: `self.state` holds initialized
                    //   `RunQueue` fields, so `&*run_queue` forms a valid shared reference for
                    //   `front_cursor()`.
                    // - `assert_in_scheduler` and `dump_thread`: `active_thread` (if non-null) and
                    //   each `thread` yielded by `front_cursor()` are valid `Thread`s belonging to
                    //   `self`, and neither call mutates the run queues or releases `queue_lock_`.
                    unsafe {
                        let state = self.state.get();
                        let active_thread = (*state).active_thread;
                        if !active_thread.is_null() {
                            self.assert_in_scheduler(active_thread);
                            self.dump_thread(output_target, active_thread, true);
                        }
                        for run_queue in [
                            &raw const (*state).critical_deadline_run_queue,
                            &raw const (*state).deadline_run_queue,
                            &raw const (*state).fair_run_queue,
                        ] {
                            let mut cursor = (&*run_queue).front_cursor();
                            while cursor.is_valid() {
                                let thread = cursor.as_raw_ptr();
                                self.assert_in_scheduler(thread);
                                self.dump_thread(output_target, thread, false);
                                cursor.move_next();
                            }
                        }
                    }
                }

                DONE
            },
        );
    }

    /// Dumps info about the currently active thread (if any) to `output_target`.
    ///
    /// # Safety
    /// Interrupts must be disabled, `queue_lock_` must not be held on the calling CPU, no
    /// `ChainLockTransaction` may be active on the calling CPU, and `output_target` must point to a
    /// valid `FILE` for the duration of the call.
    pub unsafe fn dump_active_thread_to(&self, output_target: *mut libc::stdio::FILE) {
        // See comment in `dump_to`.
        //
        // TODO(https://fxbug.dev/331847876): Remove this hack once we have a better
        // solution to scheduler re-entrancy issues.
        ChainLockTransaction::until_done(
            NO_IRQ_SAVE_OPTION,
            clt_tag!("Scheduler::DumpActiveThread"),
            |_token| {
                let sched = core::ptr::from_ref(self).cast_mut();
                // SAFETY: `self` is valid, interrupts are disabled by caller contract,
                // and `queue_lock_` is not already held.
                let _guard = unsafe { QueueLockGuard::acquire(sched) };
                // SAFETY: `output_target` is valid and `_guard` holds `queue_lock_`.
                unsafe {
                    let active_thread = (*self.state.get()).active_thread;
                    if !active_thread.is_null() {
                        self.assert_in_scheduler(active_thread);
                        let mut writer = RawFileWriter(output_target);
                        let _ = writeln!(
                            writer,
                            "thread: pid={} tid={}",
                            Thread::pid_ptr(active_thread),
                            Thread::tid_ptr(active_thread),
                        );
                        let ut = Thread::user_thread_ptr(active_thread);
                        if !ut.is_null() {
                            let mut name = [0u8; zx_types::ZX_MAX_NAME_LEN];
                            let status = (*ut).process().get_name(&mut name);
                            debug_assert!(status.is_ok());
                            let name_bytes = crate::kernel::thread::name_buf_as_bytes(&name);
                            let _ = writeln!(
                                writer,
                                "process: name={}",
                                zr::from_utf8_lossy(name_bytes)
                            );
                        }
                    }
                }
                DONE
            },
        );
    }
}

/// Converts a boot option in milliseconds to nanoseconds, saturating instead of wrapping.
fn fair_starvation_ms_to_ns(ms: u64) -> i64 {
    i64::try_from(ms).unwrap_or(i64::MAX).saturating_mul(1_000_000)
}

/// Returns the window over which fair threads are guaranteed their relief share, from
/// `kernel.lockup-detector.fair-starvation-relief-window-ms`. See `Scheduler::fair_relief_owed`.
fn fair_relief_window_ns() -> i64 {
    let window_ms = boot_options::BootOptions::get()
        .lockup_detector_fair_starvation_relief_window_ms
        .clamp(1, 1_000);
    fair_starvation_ms_to_ns(window_ms)
}

/// Returns `kernel.lockup-detector.fair-starvation-relief-percent`, clamped to its range.
fn fair_relief_percent() -> i64 {
    i64::from(
        boot_options::BootOptions::get()
            .lockup_detector_fair_starvation_relief_percent
            .clamp(1, 50),
    )
}

/// A continuing starvation episode is reported again after this many thresholds.
const FAIR_STARVATION_REPEAT_THRESHOLDS: i64 = 10;

/// A starvation episode that `FairStarvationCpuState::poll` found due for a report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FairStarvationEpisode {
    /// How long fair threads have gone without running.
    starved_ns: i64,
    /// The deadline thread that is known to have run for more than half of the episode, or 0
    /// if there is none.
    culprit_tid: u64,
    /// Whether the report armed a relief cool-down.
    relief_armed: bool,
}

/// Per-CPU state of the fair starvation check. Each entry is only accessed with its CPU's
/// `queue_lock_` held; the atomics are for interior mutability, not for sharing. Entries are
/// aligned so that CPUs do not share cache lines.
///
/// The logic lives in methods that take the time and the scheduler's observations as arguments,
/// so that it can be tested without a scheduler.
#[repr(align(64))]
struct FairStarvationCpuState {
    /// When this CPU last began running deadline threads with fair threads queued, without
    /// running a fair thread since. 0 when fair threads are not being starved.
    starved_since: RelaxedAtomicI64,
    /// The value of `starved_since` for the episode that was last reported.
    reported_since: RelaxedAtomicI64,
    /// When the last report was made.
    last_report: RelaxedAtomicI64,
    /// The leader of a weighted majority vote over the deadline threads that ran during the
    /// episode, its lead, and how long it has run since it took the lead. See `vote`.
    culprit_tid: RelaxedAtomicU64,
    culprit_vote_ns: RelaxedAtomicI64,
    culprit_run_ns: RelaxedAtomicI64,
    /// When the relief cool-down ends. 0 when relief is not armed.
    relief_until: RelaxedAtomicI64,
    /// The start of the current relief window and the time fair threads have run in it.
    relief_window_start: RelaxedAtomicI64,
    relief_window_fair_ns: RelaxedAtomicI64,
}

zr::static_assert!(core::mem::size_of::<FairStarvationCpuState>() == 128);

impl FairStarvationCpuState {
    const fn new() -> Self {
        Self {
            starved_since: RelaxedAtomicI64::new(0),
            reported_since: RelaxedAtomicI64::new(0),
            last_report: RelaxedAtomicI64::new(0),
            culprit_tid: RelaxedAtomicU64::new(0),
            culprit_vote_ns: RelaxedAtomicI64::new(0),
            culprit_run_ns: RelaxedAtomicI64::new(0),
            relief_until: RelaxedAtomicI64::new(0),
            relief_window_start: RelaxedAtomicI64::new(0),
            relief_window_fair_ns: RelaxedAtomicI64::new(0),
        }
    }

    /// Updates the starvation clock after a thread was selected to run at `now`. `starving` is
    /// true when a deadline thread was selected while fair threads are queued. The clock starts
    /// when that first happens and stops when a fair thread is selected or none is waiting.
    fn update_clock(&self, now: i64, starving: bool) {
        let since = self.starved_since.load();
        if !starving {
            // Most reschedules find nothing starving; do not dirty the cache line for them.
            if since != 0 {
                self.starved_since.store(0);
            }
        } else if since == 0 {
            self.start_clock(now);
        }
    }

    /// Starts a starvation episode at `now`.
    fn start_clock(&self, now: i64) {
        self.starved_since.store(now);
        self.culprit_tid.store(0);
        self.culprit_vote_ns.store(0);
        self.culprit_run_ns.store(0);
    }

    /// One step of a weighted majority vote (Boyer-Moore): returns the new leader, its lead, and
    /// how long it has run since it took the lead, after `tid` ran for `runtime`.
    ///
    /// A thread that ran for more than half of the total time ends up as the leader. If no
    /// thread did, the leader is an arbitrary one of them, so the leader alone does not show that
    /// there was a majority. The leader's time since it took the lead is a lower bound on its
    /// total: when that is more than half of the total time, the leader did have a majority.
    fn vote(leader: (u64, i64, i64), tid: u64, runtime: i64) -> (u64, i64, i64) {
        let (leader, lead_ns, run_ns) = leader;
        if leader == tid {
            (leader, lead_ns.saturating_add(runtime), run_ns.saturating_add(runtime))
        } else if runtime > lead_ns {
            (tid, runtime - lead_ns, runtime)
        } else {
            (leader, lead_ns - runtime, run_ns)
        }
    }

    /// Returns the stored state of the vote. See `vote`.
    fn vote_state(&self) -> (u64, i64, i64) {
        (self.culprit_tid.load(), self.culprit_vote_ns.load(), self.culprit_run_ns.load())
    }

    /// Moves the relief window forward on fixed boundaries until it contains `now`.
    fn advance_relief_window(&self, now: i64, window: i64) {
        let start = self.relief_window_start.load();
        let elapsed = now - start;
        if elapsed >= window {
            self.relief_window_start.store(start + elapsed / window * window);
            self.relief_window_fair_ns.store(0);
        }
    }

    /// Accounts the `runtime` that thread `tid` ran up to `now`: a fair thread's time counts
    /// against the relief window's quota, and a deadline thread's time is a vote for the culprit
    /// of the current episode.
    fn account(&self, now: i64, tid: u64, is_deadline: bool, runtime: i64, window: i64) {
        if !is_deadline {
            if self.relief_until.load() != 0 {
                self.advance_relief_window(now, window);
                // Only the part of the run that falls in the current window counts against its
                // quota. The rest was counted against, or ran over, the previous window.
                let in_window = core::cmp::max(
                    core::cmp::min(runtime, now - self.relief_window_start.load()),
                    0,
                );
                self.relief_window_fair_ns
                    .store(self.relief_window_fair_ns.load().saturating_add(in_window));
            }
            return;
        }
        let since = self.starved_since.load();
        if since == 0 {
            return;
        }
        // Only the part of the run that falls in the episode counts.
        let runtime = core::cmp::max(core::cmp::min(runtime, now - since), 0);
        let (leader, lead_ns, run_ns) = Self::vote(self.vote_state(), tid, runtime);
        self.culprit_tid.store(leader);
        self.culprit_vote_ns.store(lead_ns);
        self.culprit_run_ns.store(run_ns);
    }

    /// Ends the relief cool-down if it is over at `now`. Returns true if it ended.
    ///
    /// Detection starts over when the cool-down ends: fair threads that were already waiting
    /// then are counted as starved from the end of the cool-down, so that the next report needs
    /// a full threshold without relief.
    fn expire_relief(&self, now: i64) -> bool {
        let until = self.relief_until.load();
        if until != 0 && now >= until {
            self.relief_until.store(0);
            if self.starved_since.load() != 0 {
                self.start_clock(until);
            }
            true
        } else {
            false
        }
    }

    /// Returns how much more time fair threads are owed in the relief window that contains
    /// `now`: `percent` of `window`, less what they have had, and no more than what is left of
    /// the cool-down, so that relief does not hold deadline threads back after it ends. 0 when
    /// relief is not armed or the cool-down is over.
    fn relief_owed(&self, now: i64, window: i64, percent: i64) -> i64 {
        let until = self.relief_until.load();
        if until == 0 || now >= until {
            return 0;
        }
        self.advance_relief_window(now, window);
        let owed = core::cmp::max(window / 100 * percent - self.relief_window_fair_ns.load(), 0);
        core::cmp::min(owed, until - now)
    }

    /// Returns when the relief window that contains `now` ends, or the end of the cool-down if
    /// that comes first. `i64::MAX` when relief is not armed.
    fn relief_window_end(&self, now: i64, window: i64) -> i64 {
        let until = self.relief_until.load();
        if until == 0 {
            return i64::MAX;
        }
        self.advance_relief_window(now, window);
        core::cmp::min(self.relief_window_start.load().saturating_add(window), until)
    }

    /// Checks the starvation clock at `now`. Returns the episode if fair threads have gone
    /// without running for `threshold` and the episode has not been reported yet; a continuing
    /// episode is due again every `FAIR_STARVATION_REPEAT_THRESHOLDS` thresholds. A report arms
    /// a relief cool-down of `relief_ns`, if that is nonzero.
    ///
    /// Nothing is reported during a relief cool-down. Fair threads can still wait for longer
    /// than `threshold` within a relief window that is longer than that, and a report then
    /// would start the cool-down again, without end. The caller ends a cool-down that is over
    /// with `expire_relief` before it calls this.
    ///
    /// `fair_queued` is whether fair threads are queued now. `running` is the id of the running
    /// thread and how long it has run since it was last accounted, if it is a deadline thread.
    fn poll(
        &self,
        now: i64,
        threshold: i64,
        relief_ns: i64,
        fair_queued: bool,
        running: Option<(u64, i64)>,
    ) -> Option<FairStarvationEpisode> {
        let since = self.starved_since.load();
        if since == 0 {
            return None;
        }
        if !fair_queued {
            // The clock is only updated when this CPU reschedules, and another CPU can take
            // every queued fair thread without that happening. Nothing is being starved.
            self.starved_since.store(0);
            return None;
        }
        if self.relief_until.load() != 0 {
            return None;
        }
        let due = if self.reported_since.load() == since {
            now - self.last_report.load()
                >= threshold.saturating_mul(FAIR_STARVATION_REPEAT_THRESHOLDS)
        } else {
            now - since >= threshold
        };
        if !due {
            return None;
        }
        self.reported_since.store(since);
        self.last_report.store(now);

        let relief_armed = relief_ns != 0;
        if relief_armed {
            self.relief_until.store(now.saturating_add(relief_ns));
            self.relief_window_start.store(now);
            self.relief_window_fair_ns.store(0);
        }

        // The running thread's time since it was last accounted is not in the vote yet. Count it
        // here, without storing it, so that a thread that has kept the CPU without a reschedule
        // is not passed over for one that ran briefly before it.
        let mut vote = self.vote_state();
        if let Some((tid, ran_ns)) = running {
            let ran_ns = core::cmp::max(core::cmp::min(ran_ns, now - since), 0);
            vote = Self::vote(vote, tid, ran_ns);
        }
        // Only name a thread that is known to have run for more than half of the episode. When
        // several deadline threads share the CPU, none of them is the cause on its own.
        let (leader, _, run_ns) = vote;
        let culprit_tid = if run_ns > (now - since) / 2 { leader } else { 0 };
        Some(FairStarvationEpisode { starved_ns: now - since, culprit_tid, relief_armed })
    }
}

static FAIR_STARVATION_STATE: [FairStarvationCpuState; crate::kernel::mp::SMP_MAX_CPUS] =
    [const { FairStarvationCpuState::new() }; crate::kernel::mp::SMP_MAX_CPUS];

// Counts the fair starvation episodes reported. See `Scheduler::poll_fair_starvation`.
define_kcounter!(COUNTER_FAIR_STARVATION_REPORTS, "scheduler.fair_starvation.reports", Sum);
// Counts the times a fair thread was selected ahead of deadline work during a relief cool-down.
define_kcounter!(
    COUNTER_FAIR_STARVATION_RELIEF_PICKS,
    "scheduler.fair_starvation.relief_picks",
    Sum
);

/// The values the reschedule path reads to decide whether the fair starvation check has anything
/// to do. They are read on every reschedule and written only at boot and when a relief cool-down
/// starts or ends, so they are kept together on a cache line of their own.
#[repr(align(64))]
struct FairStarvationGates {
    /// `kernel.lockup-detector.fair-starvation-threshold-ms` in nanoseconds; 0 when the check is
    /// disabled. Set once by `fair_starvation_init`.
    threshold_ns: RelaxedAtomicI64,
    /// The CPUs that have a relief cool-down armed. Each CPU reads only its own bit on the
    /// reschedule path. Bit n is set and cleared only by CPU n while it holds its own
    /// `queue_lock_`, so a relaxed read of it by CPU n always sees CPU n's last write; the
    /// atomic operations only keep the other CPUs' bits intact.
    relief_cpus: core::sync::atomic::AtomicU64,
}

static FAIR_STARVATION_GATES: FairStarvationGates = FairStarvationGates {
    threshold_ns: RelaxedAtomicI64::new(0),
    relief_cpus: core::sync::atomic::AtomicU64::new(0),
};

zr::static_assert!(crate::kernel::mp::SMP_MAX_CPUS <= u64::BITS as usize);

/// Returns the fair starvation threshold to use, in milliseconds, for the configured threshold
/// and heartbeat period: 0 (disabled) when either is 0, and at least the heartbeat period
/// otherwise. Reports are made from the heartbeat, so a shorter threshold has no effect.
fn effective_fair_starvation_threshold_ms(threshold_ms: u64, heartbeat_period_ms: u64) -> u64 {
    if threshold_ms == 0 || heartbeat_period_ms == 0 {
        return 0;
    }
    core::cmp::max(threshold_ms, heartbeat_period_ms)
}

/// Enables the fair starvation check if the boot options ask for it. Called once by the lockup
/// detector, whose heartbeat makes the reports, before secondary CPUs start.
///
/// Returns the threshold in use, in milliseconds, if it had to be raised to the heartbeat
/// period, so that the caller can warn about the configuration.
pub fn fair_starvation_init() -> Option<u64> {
    let options = boot_options::BootOptions::get();
    let configured_ms = options.lockup_detector_fair_starvation_threshold_ms;
    let threshold_ms = effective_fair_starvation_threshold_ms(
        configured_ms,
        options.lockup_detector_heartbeat_period_ms,
    );
    FAIR_STARVATION_GATES.threshold_ns.store(fair_starvation_ms_to_ns(threshold_ms));
    (threshold_ms != 0 && threshold_ms != configured_ms).then_some(threshold_ms)
}

/// Returns the fair starvation threshold in nanoseconds; 0 when the check is disabled.
#[inline(always)]
fn fair_starvation_threshold_ns() -> i64 {
    FAIR_STARVATION_GATES.threshold_ns.load()
}

/// A fair starvation episode reported by `Scheduler::poll_fair_starvation`.
#[derive(Clone, Copy)]
pub struct FairStarvationReport {
    /// How long fair threads have gone without running.
    pub starved_ns: i64,
    /// The deadline thread that is known to have run for more than half of the episode, or 0
    /// if there is none.
    pub culprit_tid: u64,
    /// The thread running now.
    pub running_tid: u64,
    /// Whether the running thread is a user thread.
    pub running_is_user: bool,
    /// The number of fair threads queued.
    pub fair_queued: usize,
    /// The length of the relief cool-down that was armed; 0 if relief is disabled.
    pub relief_ns: i64,
}

impl Scheduler {
    /// Returns this CPU's fair starvation state.
    ///
    /// # Safety
    /// The caller must hold `queue_lock_`.
    #[inline]
    unsafe fn fair_starvation_state(&self) -> &'static FairStarvationCpuState {
        &FAIR_STARVATION_STATE[self.this_cpu() as usize]
    }

    /// Returns true if this CPU has a relief cool-down armed. See `FairStarvationGates`.
    ///
    /// # Safety
    /// The caller must hold `queue_lock_`.
    #[inline(always)]
    unsafe fn fair_relief_armed(&self) -> bool {
        let bit = 1u64 << self.this_cpu();
        FAIR_STARVATION_GATES.relief_cpus.load(core::sync::atomic::Ordering::Relaxed) & bit != 0
    }

    /// Returns how much more time fair threads are owed in the current relief window, or 0 when
    /// no relief cool-down is in effect.
    ///
    /// After a starvation report (see `poll_fair_starvation`), this CPU guarantees fair threads
    /// `kernel.lockup-detector.fair-starvation-relief-percent` of each
    /// `kernel.lockup-detector.fair-starvation-relief-window-ms` until the cool-down ends: while
    /// time is owed and a fair thread is runnable, fair threads are selected ahead of deadline
    /// threads, and a deadline thread is preempted at the end of each window (see
    /// `clamp_deadline_to_relief`). Deadline threads can miss deadlines meanwhile; the share is
    /// not part of deadline admission because it only exists after a report.
    ///
    /// # Safety
    /// The caller must hold `queue_lock_`.
    #[inline(always)]
    unsafe fn fair_relief_owed(&self, now: SchedTime) -> SchedDuration {
        // SAFETY: `queue_lock_` is held by the caller.
        if !unsafe { self.fair_relief_armed() } {
            return SchedDuration::from_raw(0);
        }
        // SAFETY: `queue_lock_` is held by the caller.
        unsafe { self.fair_relief_owed_slow(now) }
    }

    /// The part of `fair_relief_owed` that runs while this CPU has a relief cool-down armed.
    ///
    /// # Safety
    /// The caller must hold `queue_lock_`.
    #[cold]
    #[inline(never)]
    unsafe fn fair_relief_owed_slow(&self, now: SchedTime) -> SchedDuration {
        // SAFETY: `queue_lock_` is held by the caller.
        let state = unsafe { self.fair_starvation_state() };
        let now = now.raw_value();
        if state.expire_relief(now) {
            // SAFETY: `queue_lock_` is held by the caller.
            unsafe { self.clear_fair_relief_armed() };
            return SchedDuration::from_raw(0);
        }
        SchedDuration::from_raw(state.relief_owed(
            now,
            fair_relief_window_ns(),
            fair_relief_percent(),
        ))
    }

    /// Clears this CPU's bit in `FairStarvationGates::relief_cpus`.
    ///
    /// # Safety
    /// The caller must hold `queue_lock_`.
    unsafe fn clear_fair_relief_armed(&self) {
        let bit = 1u64 << self.this_cpu();
        FAIR_STARVATION_GATES.relief_cpus.fetch_and(!bit, core::sync::atomic::Ordering::Relaxed);
    }

    /// Returns true if relief requires a queued fair thread to be selected ahead of deadline work.
    ///
    /// # Safety
    /// The caller must hold `queue_lock_`.
    #[inline]
    unsafe fn fair_relief_selects_fair(&self, now: SchedTime) -> bool {
        // SAFETY: `queue_lock_` is held by the caller.
        unsafe {
            self.fair_relief_owed(now).raw_value() > 0 && !(*self.fair_run_queue()).is_empty()
        }
    }

    /// Returns the preemption time for a fair thread whose time slice ends at `completion_time`:
    /// the start of the next eligible deadline thread, if that comes first. During a relief
    /// cool-down, deadline threads do not preempt until the time owed to fair threads has run.
    ///
    /// # Safety
    /// The caller must hold `queue_lock_`.
    #[inline]
    unsafe fn clamp_fair_to_deadline(
        &self,
        completion_time: SchedTime,
        now: SchedTime,
    ) -> SchedTime {
        // SAFETY: `queue_lock_` is held by the caller.
        let owed = unsafe { self.fair_relief_owed(now) };
        if owed.raw_value() != 0 {
            core::hint::cold_path();
            // SAFETY: `queue_lock_` is held by the caller.
            let eligible_time =
                core::cmp::max(unsafe { self.get_next_eligible_time() }, now + owed);
            return core::cmp::min(completion_time, eligible_time);
        }
        // SAFETY: `queue_lock_` is held by the caller.
        unsafe { self.clamp_to_deadline(completion_time) }
    }

    /// Returns the preemption time for a deadline thread whose preemption time is otherwise
    /// `completion_time`. During a relief cool-down it is no later than the end of the current
    /// relief window, where fair threads are owed their share again. Without this, a deadline
    /// thread with a long time slice would run through several windows and fair threads would
    /// get less than their share. The clamp does not depend on a fair thread being queued now,
    /// so that one that wakes during the window waits at most until the window ends.
    ///
    /// # Safety
    /// The caller must hold `queue_lock_`.
    #[inline(always)]
    unsafe fn clamp_deadline_to_relief(
        &self,
        completion_time: SchedTime,
        now: SchedTime,
    ) -> SchedTime {
        // SAFETY: `queue_lock_` is held by the caller.
        if !unsafe { self.fair_relief_armed() } {
            return completion_time;
        }
        // SAFETY: `queue_lock_` is held by the caller.
        unsafe { self.clamp_deadline_to_relief_slow(completion_time, now) }
    }

    /// The part of `clamp_deadline_to_relief` that runs while this CPU has relief armed.
    ///
    /// # Safety
    /// The caller must hold `queue_lock_`.
    #[cold]
    #[inline(never)]
    unsafe fn clamp_deadline_to_relief_slow(
        &self,
        completion_time: SchedTime,
        now: SchedTime,
    ) -> SchedTime {
        // SAFETY: `queue_lock_` is held by the caller.
        let state = unsafe { self.fair_starvation_state() };
        let window_end = state.relief_window_end(now.raw_value(), fair_relief_window_ns());
        core::cmp::min(completion_time, SchedTime::from_raw(window_end))
    }

    /// Accounts the time `thread` ran up to `now` for the fair starvation check. This is called
    /// wherever a run segment of the thread ends: when this scheduler's CPU switches away from
    /// it, and when a profile change restarts its time slice while it runs, which another CPU
    /// can do.
    ///
    /// # Safety
    /// The caller must hold `queue_lock_` and `thread` must be the thread running on this
    /// scheduler's CPU.
    #[inline(always)]
    unsafe fn account_fair_starvation(
        &self,
        now: SchedTime,
        thread: *const Thread,
        is_idle: bool,
        is_deadline: bool,
        runtime: SchedDuration,
    ) {
        if fair_starvation_threshold_ns() == 0 || is_idle {
            return;
        }
        // SAFETY: Forwarded from the caller.
        unsafe { self.account_fair_starvation_slow(now, thread, is_deadline, runtime) }
    }

    /// The part of `account_fair_starvation` that runs when the check is enabled.
    ///
    /// # Safety
    /// The caller must hold `queue_lock_` and `thread` must be the thread running on this
    /// scheduler's CPU.
    #[cold]
    #[inline(never)]
    unsafe fn account_fair_starvation_slow(
        &self,
        now: SchedTime,
        thread: *const Thread,
        is_deadline: bool,
        runtime: SchedDuration,
    ) {
        // SAFETY: `queue_lock_` is held by the caller, and `thread` is a valid `Thread`.
        let (state, tid) = unsafe { (self.fair_starvation_state(), Thread::tid_ptr(thread)) };
        state.account(
            now.raw_value(),
            tid,
            is_deadline,
            runtime.raw_value(),
            fair_relief_window_ns(),
        );
    }

    /// Updates the fair starvation clock after `next_thread` was selected to run: the clock runs
    /// while deadline threads are selected with fair threads queued, and stops when a fair thread
    /// is selected or none is waiting.
    ///
    /// # Safety
    /// The caller must hold `queue_lock_`, and `next_thread` must be the thread selected to run
    /// on this CPU.
    #[inline(always)]
    unsafe fn update_fair_starvation_clock(
        &self,
        now: SchedTime,
        next_thread: *mut Thread,
        next_is_idle: bool,
    ) {
        if fair_starvation_threshold_ns() == 0 {
            return;
        }
        // SAFETY: Forwarded from the caller.
        unsafe { self.update_fair_starvation_clock_slow(now, next_thread, next_is_idle) }
    }

    /// The part of `update_fair_starvation_clock` that runs when the check is enabled.
    ///
    /// # Safety
    /// The caller must hold `queue_lock_`, and `next_thread` must be the thread selected to run
    /// on this CPU.
    #[cold]
    #[inline(never)]
    unsafe fn update_fair_starvation_clock_slow(
        &self,
        now: SchedTime,
        next_thread: *mut Thread,
        next_is_idle: bool,
    ) {
        // SAFETY: `queue_lock_` is held by the caller, which synchronizes the fair run queue.
        // `next_thread` is associated with this scheduler, so its effective profile is stable
        // while `queue_lock_` is held; the discipline is read through a raw pointer, without
        // creating a reference to the profile, as in `dump_thread`.
        let (state, starving) = unsafe {
            let next_state = Thread::scheduler_state_raw(next_thread);
            (
                self.fair_starvation_state(),
                !next_is_idle
                    && !(*self.fair_run_queue()).is_empty()
                    && EffectiveProfile::discipline_raw(&raw const (*next_state).effective_profile)
                        == SchedDiscipline::Deadline,
            )
        };
        state.update_clock(now.raw_value(), starving);
    }

    /// Checks the current CPU's fair starvation clock. Returns a report if fair threads have gone
    /// without running for `kernel.lockup-detector.fair-starvation-threshold-ms` behind deadline
    /// threads and the episode has not been reported yet; a continuing episode is reported again
    /// every `FAIR_STARVATION_REPEAT_THRESHOLDS` thresholds.
    ///
    /// Making a report arms the relief cool-down, if
    /// `kernel.lockup-detector.fair-starvation-relief-ms` is nonzero. Relief only ever follows a
    /// report, so that it does not hide the starvation it relieves.
    ///
    /// # Safety
    /// Interrupts must be disabled, the current CPU's `queue_lock_` must not be held, and the
    /// current CPU's `PerCpu` and its `Scheduler`, including `this_cpu`, must be initialized.
    pub unsafe fn poll_fair_starvation() -> Option<FairStarvationReport> {
        let threshold = fair_starvation_threshold_ns();
        if threshold == 0 {
            return None;
        }
        let cpu = crate::arch_rs::curr_cpu_num();
        // SAFETY: Interrupts are disabled, so `cpu` is stable, and its `PerCpu` and scheduler
        // are initialized, per the caller.
        let sched = unsafe { scheduler_get(cpu) };
        // SAFETY: `sched` is valid, interrupts are disabled, and `queue_lock_` is not held.
        let _guard = unsafe { QueueLockGuard::acquire(sched) };
        // SAFETY: `_guard` holds `queue_lock_`, which synchronizes the starvation state,
        // `active_thread`, the fair run queue (making `(*sched).fair_run_queue()` and
        // `(*(*sched).fair_run_queue()).len()` sound with no `&mut RunQueue` aliasing), and the
        // scheduler state of the active thread, whose fields are read through raw pointers as in
        // `dump_thread`.
        unsafe {
            let state = (*sched).fair_starvation_state();
            let now = crate::platform_rs::timer::current_mono_time().0;
            // A CPU that stops rescheduling during a cool-down, for example because it went
            // idle, does not notice the cool-down ending in `fair_relief_owed`. End it here.
            if state.expire_relief(now) {
                (*sched).clear_fair_relief_armed();
            }
            let active_thread = (*(*sched).state.get()).active_thread;
            if active_thread.is_null() {
                return None;
            }
            let running_tid = Thread::tid_ptr(active_thread);
            let active_state = Thread::scheduler_state_raw(active_thread);
            let running_is_deadline =
                EffectiveProfile::discipline_raw(&raw const (*active_state).effective_profile)
                    == SchedDiscipline::Deadline;
            let running = running_is_deadline
                .then(|| (running_tid, now - (*active_state).last_started_running.raw_value()));
            let fair_queued = (*(*sched).fair_run_queue()).len();
            let relief_ns = fair_starvation_ms_to_ns(
                boot_options::BootOptions::get().lockup_detector_fair_starvation_relief_ms,
            );
            let episode = state.poll(now, threshold, relief_ns, fair_queued != 0, running)?;
            COUNTER_FAIR_STARVATION_REPORTS.add(1);
            if episode.relief_armed {
                FAIR_STARVATION_GATES
                    .relief_cpus
                    .fetch_or(1u64 << cpu, core::sync::atomic::Ordering::Relaxed);
            }
            Some(FairStarvationReport {
                starved_ns: episode.starved_ns,
                culprit_tid: episode.culprit_tid,
                running_tid,
                running_is_user: Thread::pid_ptr(active_thread) != 0,
                fair_queued,
                relief_ns: if episode.relief_armed { relief_ns } else { 0 },
            })
        }
    }

    /// Prints the current CPU's running thread and up to `FAIR_STARVATION_MAX_DUMPED_THREADS`
    /// threads from the front of its fair run queue, with their ids and affinity masks, to
    /// stdout.
    ///
    /// The threads are copied with `queue_lock_` held and printed after it is released, so that
    /// a slow console does not keep other CPUs waiting for the lock. They are copied into a
    /// buffer from `FAIR_STARVATION_DUMP_POOL` and not onto the stack, which belongs to whatever
    /// thread the interrupt arrived on. If every buffer is in use, the threads are not printed.
    ///
    /// The number of queued threads is read here and in `poll_fair_starvation` under separate
    /// acquisitions of the lock, so the two can differ when another CPU takes or adds threads in
    /// between.
    ///
    /// # Safety
    /// Interrupts must be disabled, the current CPU's `queue_lock_` must not be held, and the
    /// current CPU's `PerCpu` and its `Scheduler`, including `this_cpu`, must be initialized.
    /// `stdout()` must be initialized, and nothing may change the `FILE` it points to during
    /// the call.
    #[cold]
    #[inline(never)]
    pub unsafe fn dump_fair_starvation() {
        use core::fmt::Write;
        // `stdout()` is initialized and not changed during the call, per the caller.
        let mut writer = RawFileWriter(libc::stdio::stdout());
        let Some(mut dump) = FAIR_STARVATION_DUMP_POOL.claim() else {
            COUNTER_FAIR_STARVATION_DUMPS_DROPPED.add(1);
            let _ = writeln!(writer, "  thread details dropped: no free buffer");
            return;
        };
        {
            let cpu = crate::arch_rs::curr_cpu_num();
            // SAFETY: Interrupts are disabled, so `cpu` is stable, and its `PerCpu` and scheduler
            // are initialized, per the caller.
            let sched = unsafe { scheduler_get(cpu) };
            // Nothing is printed while the lock is held, so this does not need the chain lock
            // transaction that `dump_to` establishes.
            // SAFETY: `sched` is valid, interrupts are disabled, and `queue_lock_` is not held.
            let _guard = unsafe { QueueLockGuard::acquire(sched) };
            // SAFETY: `_guard` holds `queue_lock_`, which synchronizes `active_thread`, the fair
            // run queue (allowing `&(*state).fair_run_queue` with no `&mut RunQueue` aliasing
            // during `front_cursor()` and `len()`), and the threads associated with this scheduler.
            // Each entry is filled in place.
            unsafe {
                let state = (*sched).state.get();
                let active_thread = (*state).active_thread;
                if !active_thread.is_null() {
                    (*sched).fill_fair_starvation_thread_info(&mut dump.running, active_thread);
                    dump.has_running = true;
                }
                let fair_queue = &(*state).fair_run_queue;
                let mut cursor = fair_queue.front_cursor();
                while dump.queued_len < FAIR_STARVATION_MAX_DUMPED_THREADS && cursor.is_valid() {
                    let index = dump.queued_len;
                    (*sched).fill_fair_starvation_thread_info(
                        &mut dump.queued[index],
                        cursor.as_raw_ptr(),
                    );
                    dump.queued_len += 1;
                    cursor.move_next();
                }
                dump.queued_total = fair_queue.len();
            }
        }
        let _ = dump.write_to(&mut writer);
    }

    /// Copies what `dump_fair_starvation` prints about `thread` to `info`.
    ///
    /// # Safety
    /// The caller must hold `queue_lock_`, and `thread` must be this scheduler's active thread
    /// or in one of its run queues.
    unsafe fn fill_fair_starvation_thread_info(
        &self,
        info: &mut FairStarvationThreadInfo,
        thread: *const Thread,
    ) {
        // SAFETY: `thread` is associated with this scheduler and `queue_lock_` is held, so its
        // scheduler state is stable. Fields are projected through raw pointers, as in
        // `dump_thread`.
        unsafe {
            self.assert_in_scheduler(thread);
            let state = Thread::scheduler_state_raw(thread);
            let ep = &raw const (*state).effective_profile;
            info.tid = Thread::tid_ptr(thread);
            info.pid = Thread::pid_ptr(thread);
            info.name = thread_name(thread);
            info.hard_affinity = (*state).hard_affinity;
            info.soft_affinity = (*state).soft_affinity;
            info.last_cpu = (*state).last_cpu;
            info.deadline = (EffectiveProfile::discipline_raw(ep) == SchedDiscipline::Deadline)
                .then(|| EffectiveProfile::deadline_raw(ep));
        }
    }
}

/// The number of queued fair threads that `Scheduler::dump_fair_starvation` prints at most.
const FAIR_STARVATION_MAX_DUMPED_THREADS: usize = 8;

/// The number of buffers in `FAIR_STARVATION_DUMP_POOL`: how many CPUs can print the threads of
/// a fair starvation report at the same time.
const FAIR_STARVATION_DUMP_SLOTS: usize = 4;

// Counts the fair starvation reports whose thread details were not printed because every buffer
// was in use.
define_kcounter!(
    COUNTER_FAIR_STARVATION_DUMPS_DROPPED,
    "scheduler.fair_starvation.dumps_dropped",
    Sum
);

/// What `Scheduler::dump_fair_starvation` prints about one thread.
struct FairStarvationThreadInfo {
    tid: u64,
    pid: u64,
    name: ThreadName,
    hard_affinity: CpuMask,
    soft_affinity: CpuMask,
    last_cpu: CpuNum,
    /// The thread's deadline parameters, if it is a deadline thread.
    deadline: Option<SchedDeadlineParams>,
}

impl FairStarvationThreadInfo {
    /// Returns an entry that is all zeros, so that a static pool of them takes no space in the
    /// kernel image. Entries are filled before they are printed.
    const fn empty() -> Self {
        Self {
            tid: 0,
            pid: 0,
            name: ThreadName::empty(),
            hard_affinity: 0,
            soft_affinity: 0,
            last_cpu: 0,
            deadline: None,
        }
    }

    /// Writes one line describing the thread, which is `role` in the report.
    fn write_to(&self, writer: &mut impl core::fmt::Write, role: &str) -> core::fmt::Result {
        write!(
            writer,
            "  {} tid={} pid={} name={} hard_affinity={:#x} soft_affinity={:#x} last_cpu={}",
            role,
            self.tid,
            self.pid,
            self.name,
            self.hard_affinity,
            self.soft_affinity,
            self.last_cpu,
        )?;
        match self.deadline {
            Some(params) => writeln!(
                writer,
                " deadline=({} ns, {} ns)",
                params.capacity_ns.raw_value(),
                params.deadline_ns.raw_value(),
            ),
            None => writeln!(writer, " fair"),
        }
    }
}

/// The threads of one fair starvation report: the contents of a buffer in
/// `FAIR_STARVATION_DUMP_POOL`.
struct FairStarvationDump {
    /// The running thread; valid when `has_running` is set.
    running: FairStarvationThreadInfo,
    has_running: bool,
    /// The first `queued_len` entries are threads from the front of the fair run queue.
    queued: [FairStarvationThreadInfo; FAIR_STARVATION_MAX_DUMPED_THREADS],
    queued_len: usize,
    /// The number of threads in the fair run queue.
    queued_total: usize,
}

impl FairStarvationDump {
    const fn new() -> Self {
        Self {
            running: FairStarvationThreadInfo::empty(),
            has_running: false,
            queued: [const { FairStarvationThreadInfo::empty() };
                FAIR_STARVATION_MAX_DUMPED_THREADS],
            queued_len: 0,
            queued_total: 0,
        }
    }

    /// Empties the dump. The entries themselves are left as they are; the lengths say which are
    /// valid.
    fn clear(&mut self) {
        self.has_running = false;
        self.queued_len = 0;
        self.queued_total = 0;
    }

    /// Writes one line for each thread, and one for the queued threads that are left out.
    fn write_to(&self, writer: &mut impl core::fmt::Write) -> core::fmt::Result {
        if self.has_running {
            self.running.write_to(writer, "running")?;
        }
        for info in &self.queued[..self.queued_len] {
            info.write_to(writer, "queued ")?;
        }
        if self.queued_total > self.queued_len {
            writeln!(
                writer,
                "  ... and {} more fair threads",
                self.queued_total - self.queued_len
            )?;
        }
        Ok(())
    }
}

/// One buffer of a `FairStarvationDumpPool`. Slots are aligned so that CPUs that use different
/// slots do not share cache lines.
#[repr(align(64))]
struct FairStarvationDumpSlot {
    /// Whether the slot is claimed. Safety invariant: `dump` is only accessed through the
    /// `ClaimedFairStarvationDump` that set this, until that is dropped. A free slot is false,
    /// so that a static pool is zero-initialized and takes no space in the kernel image.
    claimed: core::sync::atomic::AtomicBool,
    dump: core::cell::UnsafeCell<FairStarvationDump>,
}

// SAFETY: `dump` is only accessed through a `ClaimedFairStarvationDump`, and at most one exists
// for a slot at a time: it is created by a compare-exchange of `claimed` that only one caller
// can win, and `claimed` is only cleared when that guard is dropped.
unsafe impl Sync for FairStarvationDumpSlot {}

/// A fixed pool of buffers for the threads of fair starvation reports. A CPU claims a buffer
/// from its heartbeat interrupt, so claiming never waits: when every buffer is in use, `claim`
/// returns `None`.
struct FairStarvationDumpPool {
    slots: [FairStarvationDumpSlot; FAIR_STARVATION_DUMP_SLOTS],
}

impl FairStarvationDumpPool {
    const fn new() -> Self {
        Self {
            slots: [const {
                FairStarvationDumpSlot {
                    claimed: core::sync::atomic::AtomicBool::new(false),
                    dump: core::cell::UnsafeCell::new(FairStarvationDump::new()),
                }
            }; FAIR_STARVATION_DUMP_SLOTS],
        }
    }

    /// Claims a free slot and empties its dump. Returns `None` if no slot is free.
    fn claim(&self) -> Option<ClaimedFairStarvationDump<'_>> {
        use core::sync::atomic::Ordering;
        for slot in &self.slots {
            if slot
                .claimed
                .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                let mut claimed = ClaimedFairStarvationDump { slot };
                claimed.clear();
                return Some(claimed);
            }
        }
        None
    }
}

/// Exclusive access to the dump of a claimed slot. The slot is freed when this is dropped.
struct ClaimedFairStarvationDump<'a> {
    slot: &'a FairStarvationDumpSlot,
}

impl core::ops::Deref for ClaimedFairStarvationDump<'_> {
    type Target = FairStarvationDump;
    fn deref(&self) -> &FairStarvationDump {
        // SAFETY: This guard has exclusive access to the slot's dump; see the `Sync` impl.
        unsafe { &*self.slot.dump.get() }
    }
}

impl core::ops::DerefMut for ClaimedFairStarvationDump<'_> {
    fn deref_mut(&mut self) -> &mut FairStarvationDump {
        // SAFETY: This guard has exclusive access to the slot's dump; see the `Sync` impl.
        unsafe { &mut *self.slot.dump.get() }
    }
}

impl Drop for ClaimedFairStarvationDump<'_> {
    fn drop(&mut self) {
        self.slot.claimed.store(false, core::sync::atomic::Ordering::Release);
    }
}

static FAIR_STARVATION_DUMP_POOL: FairStarvationDumpPool = FairStarvationDumpPool::new();

/// Peeks at the active scheduler mask. See `peek_active_mask`.
#[unsafe(no_mangle)]
pub extern "C" fn rust_scheduler_peek_active_mask() -> CpuMask {
    peek_active_mask()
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
        (*sched).reschedule_common(current_thread_ptr, trace.as_erased());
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
/// - Interrupts are disabled, and either local preemption is disabled (`!preempt_is_enabled()`) or
///   `thread`'s lock is the sole `ChainLock` held by the active transaction.
/// - No scheduler's `queue_lock_` is held (`TA_EXCL(queue_lock_)`).
#[inline(always)]
pub unsafe fn unblock(thread: ThreadPtr, clt_token: &ChainLockTransactionToken) {
    assert_transaction_active(clt_token);
    // SAFETY: Forwarded from the caller: `thread` points to a live, non-idle `Thread` that is
    // ready to be placed into a scheduler run queue, its lock is held by the active, finalized
    // transaction with no conflicting reference, guard, or proof live, interrupts are disabled,
    // and no `queue_lock_` is held.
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
    // SAFETY: Forwarded from the caller: `thread` points to a live, non-idle `Thread` that is
    // ready to be placed into a scheduler run queue, its lock is held by the active, finalized
    // transaction with no conflicting reference, guard, or proof live, interrupts are disabled,
    // and no `queue_lock_` is held.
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
/// - The active transaction is finalized.
/// - Interrupts are disabled, and no scheduler's `queue_lock_` is held (`TA_EXCL(queue_lock_)`).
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
    //   lock held in the finalized active transaction, and interrupts are disabled.
    unsafe {
        unblock_list_raw(list.as_list());
    }
}

/// A reference to a node in a PI graph, which is either a [`Thread`] or an [`OwnedWaitQueue`].
#[derive(Clone, Copy)]
pub enum PiNodeRef<'a> {
    /// A [`Thread`] node.
    Thread(&'a Thread),
    /// An [`OwnedWaitQueue`] node.
    OwnedWaitQueue(&'a OwnedWaitQueue),
}

/// Implemented by the types which may be nodes in a PI graph ([`Thread`] and [`OwnedWaitQueue`]).
///
/// # Safety
///
/// [`PiNode::pi_node_ref`] must return a reference to `self` (and [`PiNode::IS_THREAD`] must be
/// `true` exactly when it returns [`PiNodeRef::Thread`]); unsafe code relies on this to operate
/// on the nodes whose locks its callers hold.
pub unsafe trait PiNode {
    /// `true` if `Self` is [`Thread`].
    const IS_THREAD: bool;

    /// Returns `self` as a [`PiNodeRef`].
    fn pi_node_ref(&self) -> PiNodeRef<'_>;
}

// SAFETY: `pi_node_ref` returns `self` as a `PiNodeRef::Thread`.
unsafe impl PiNode for Thread {
    const IS_THREAD: bool = true;

    #[inline]
    fn pi_node_ref(&self) -> PiNodeRef<'_> {
        PiNodeRef::Thread(self)
    }
}

// SAFETY: `pi_node_ref` returns `self` as a `PiNodeRef::OwnedWaitQueue`.
unsafe impl PiNode for OwnedWaitQueue {
    const IS_THREAD: bool = false;

    #[inline]
    fn pi_node_ref(&self) -> PiNodeRef<'_> {
        PiNodeRef::OwnedWaitQueue(self)
    }
}

/// Updates a thread's effective profile and position in its container at the start of a base
/// profile update operation, regardless of whether or not the target thread is currently blocked
/// or currently assigned to a scheduler.
///
/// Later on, if the thread happens to be an upstream member of a PI graph whose target is either
/// an [`OwnedWaitQueue`] or another [`Thread`], [`upstream_thread_base_profile_changed`] will be
/// triggered to handle the downstream target of the graph.
///
/// # Safety
///
/// The caller must ensure that `thread`'s lock, and every lock in the PI chain downstream of
/// `thread`, is held by the active transaction, that no scheduler `queue_lock_` is held, that
/// preemption and interrupts are disabled, and that `thread`'s base profile has just been changed
/// and marked dirty.
///
/// No other `ChainLockProof` or guard for any node of that chain (including the wait queue a
/// thread in it is blocked in) may be used to access the state its lock protects during the call;
/// one may be live, as long as nothing obtained through it is used until the call returns, and no
/// reference obtained through it may be held across the call.
#[inline]
pub unsafe fn thread_base_profile_changed(thread: &Thread, clt_token: &ChainLockTransactionToken) {
    assert_transaction_active(clt_token);
    let thread = thread.as_raw();
    // The base profile of this thread has changed. While there may or may not be
    // something downstream of this thread, we need to start by dealing with
    // updating this thread's static and dynamic scheduling parameters first.
    // SAFETY: The caller guarantees `thread`'s PI chain is locked, no scheduler `queue_lock_` is
    // held, preemption and interrupts are disabled, `thread`'s base profile is marked dirty, and no
    // other proof or guard for a node of the chain is used during the call.
    unsafe {
        (*Thread::scheduler_state_raw(thread))
            .effective_profile
            .assert_dirty_state(EffectiveProfile::DIRTY_FLAG_BASE_DIRTY);
        pi_common_thread(thread, |target_state, target_old_ep, target_new_ep, ctx| {
            update_base_profile_changed_dynamic_params(
                target_state,
                target_old_ep,
                target_new_ep,
                || ctx,
            );
        });
    }
}

/// Called when a thread in a graph whose target is either an [`OwnedWaitQueue`] or a different
/// [`Thread`] changes its base profile in order to update the target's new effective profile,
/// position in container, and dynamic scheduling parameters.
///
/// A thread whose own base profile changes is handled by [`thread_base_profile_changed`] instead.
/// The scheduling penalty rules for a base profile change may differ between a thread's
/// effective profile changing because of its own base profile and because of the base profile of
/// a thread upstream of it in a PI graph, so the two cases are kept separate.
///
/// # Panics
///
/// Panics if `target` is an [`OwnedWaitQueue`] whose `inherited_scheduler_state_storage` is `None`.
///
/// # Safety
///
/// - `upstream` and `target` must be distinct nodes whose locks, along with every lock in the PI
///   chain downstream of `target` (including any wait queue `target` is blocked in), are held by
///   the active `ChainLockTransaction`.
/// - Interrupts and preemption must be disabled, and no scheduler `queue_lock_` may be held on the
///   current CPU.
/// - No conflicting `ChainLockProof` or live borrow of `upstream`'s or `target`'s
///   `SchedulerState`, `inherited_scheduler_state_storage` `KCell`, or pointed-to
///   `WaitQueueInheritedSchedulerState` may exist across the call.
#[inline]
pub unsafe fn upstream_thread_base_profile_changed<T: PiNode>(
    upstream: &Thread,
    target: &T,
    clt_token: &ChainLockTransactionToken,
) {
    assert_transaction_active(clt_token);
    match target.pi_node_ref() {
        PiNodeRef::Thread(t) => {
            // SAFETY: Forwarded from the caller.
            unsafe { pi_upstream_thread_base_profile_changed_thread(upstream, t.as_raw()) }
        }
        PiNodeRef::OwnedWaitQueue(t) => {
            // SAFETY: Forwarded from the caller.
            unsafe { pi_upstream_thread_base_profile_changed_owq(upstream, t) }
        }
    }
}

/// Called when a new edge is added connecting the target of one PI graph (the upstream node) to a
/// different PI graph.
///
/// # Panics
///
/// Panics if `upstream` or `target` is an [`OwnedWaitQueue`] whose
/// `inherited_scheduler_state_storage` is `None`.
///
/// # Safety
///
/// - `upstream` and `target` must be distinct nodes whose locks, along with every lock in the PI
///   chain downstream of `target` (including any wait queue `target` is blocked in), are held by
///   the active `ChainLockTransaction`. (The transaction need not be finalized;
///   `OwnedWaitQueue::assign_owner` propagates before finalizing, as in C++.)
/// - Interrupts and preemption must be disabled, and no scheduler `queue_lock_` may be held on the
///   current CPU.
/// - No conflicting `ChainLockProof` or live borrow of `upstream`'s or `target`'s
///   `SchedulerState`, `inherited_scheduler_state_storage` `KCell`, or pointed-to
///   `WaitQueueInheritedSchedulerState` may exist across the call.
#[inline]
pub unsafe fn join_node_to_pi_graph<U: PiNode, T: PiNode>(
    upstream: &U,
    target: &T,
    clt_token: &ChainLockTransactionToken,
) {
    assert_transaction_active(clt_token);
    match (upstream.pi_node_ref(), target.pi_node_ref()) {
        (PiNodeRef::Thread(u), PiNodeRef::Thread(t)) => {
            // SAFETY: Forwarded from the caller.
            unsafe { pi_join_thread_thread(u, t.as_raw()) }
        }
        (PiNodeRef::Thread(u), PiNodeRef::OwnedWaitQueue(t)) => {
            // SAFETY: Forwarded from the caller.
            unsafe { pi_join_thread_owq(u, t) }
        }
        (PiNodeRef::OwnedWaitQueue(u), PiNodeRef::Thread(t)) => {
            // SAFETY: Forwarded from the caller.
            unsafe { pi_join_owq_thread(u, t.as_raw()) }
        }
        (PiNodeRef::OwnedWaitQueue(u), PiNodeRef::OwnedWaitQueue(t)) => {
            // SAFETY: Forwarded from the caller.
            unsafe { pi_join_owq_owq(u, t) }
        }
    }
}

/// Called when an upstream node has its downstream edge removed, splitting it from the PI graph it
/// was a member of and becoming the target of a new graph in the process.
///
/// # Panics
///
/// Panics if `upstream` or `target` is an [`OwnedWaitQueue`] whose
/// `inherited_scheduler_state_storage` is `None`.
///
/// # Safety
///
/// - `upstream` and `target` must be distinct nodes whose locks, along with every lock in the PI
///   chain downstream of `target` (including any wait queue `target` is blocked in), are held by
///   the active `ChainLockTransaction`. (The transaction need not be finalized;
///   `OwnedWaitQueue::assign_owner` propagates before finalizing, as in C++.)
/// - Interrupts and preemption must be disabled, and no scheduler `queue_lock_` may be held on the
///   current CPU.
/// - No conflicting `ChainLockProof` or live borrow of `upstream`'s or `target`'s
///   `SchedulerState`, `inherited_scheduler_state_storage` `KCell`, or pointed-to
///   `WaitQueueInheritedSchedulerState` may exist across the call.
#[inline]
pub unsafe fn split_node_from_pi_graph<U: PiNode, T: PiNode>(
    upstream: &U,
    target: &T,
    old_target_ep: Option<&EffectiveProfile>,
    clt_token: &ChainLockTransactionToken,
) {
    assert_transaction_active(clt_token);
    match (upstream.pi_node_ref(), target.pi_node_ref()) {
        (PiNodeRef::Thread(u), PiNodeRef::Thread(t)) => {
            debug_assert!(old_target_ep.is_none());
            // SAFETY: Forwarded from the caller.
            unsafe { pi_split_thread_thread(u.as_raw(), t.as_raw()) }
        }
        (PiNodeRef::Thread(u), PiNodeRef::OwnedWaitQueue(t)) => {
            // SAFETY: Forwarded from the caller.
            unsafe { pi_split_thread_owq(u.as_raw(), t, old_target_ep) }
        }
        (PiNodeRef::OwnedWaitQueue(u), PiNodeRef::Thread(t)) => {
            debug_assert!(old_target_ep.is_none());
            // SAFETY: Forwarded from the caller.
            unsafe { pi_split_owq_thread(u, t.as_raw()) }
        }
        (PiNodeRef::OwnedWaitQueue(u), PiNodeRef::OwnedWaitQueue(t)) => {
            // SAFETY: Forwarded from the caller.
            unsafe { pi_split_owq_owq(u, t, old_target_ep) }
        }
    }
}

/// Kernel unit tests for Rust scheduler components.
#[cfg(ktest)]
#[unittest::suite(name = "scheduler_rust")]
mod tests {
    use super::{
        Affine, BandwidthReservationCache, BaseProfile, CPU_MASK_ALL, CandidateLoad,
        CandidatePlacement, EffectiveProfile, INVALID_CPU, K_MINIMUM_FAIR_CAPACITY,
        K_RECIPROCAL_DEFAULT_FAIR_PERIOD, K_THREAD_UTILIZATION_MAX, NO_RESERVATION_CPU,
        PiNodeState, PiTargetContext, PowerLevelControlState, PowerLevelUpdateRequest,
        SchedDeadlineParams, SchedDuration, SchedProcessingRate, SchedTime, SchedUtilization,
        SchedWeight, Scheduler, SchedulerState, Slope, ThreadDemand, join_deadline_pi_nodes,
        join_node_to_pi_graph_impl, pi_target_eligibility_enabled, projected_fair_share, sched_ms,
        sched_ns, sched_us, should_steal_fair, split_node_from_pi_graph_impl,
        update_base_profile_changed_dynamic_params,
    };

    // The kernel-side counterpart of `//zircon/kernel/lib/sched/affine-tests.cc`.
    /// Verifies `Affine` timeline transformation properties.
    #[test]
    fn test_affine_properties() {
        let error_limit: i64 = 1i64 << Affine::K_PRECISION_BITS;
        let mut affine = Affine::default();

        unittest::expect_eq!(affine.slope.raw_value(), Affine::K_MAX_SLOPE.raw_value());
        unittest::expect_eq!(affine.monotonic_reference_time.raw_value(), 0);
        unittest::expect_eq!(affine.variable_reference_time.raw_value(), 0);

        let min_time = SchedTime::min();
        let max_time = SchedTime::max();

        // The timelines should be identical in the initial state.
        unittest::expect_eq!(
            affine.monotonic_to_variable(min_time).raw_value(),
            min_time.raw_value()
        );
        unittest::expect_eq!(
            affine.monotonic_to_variable(max_time).raw_value(),
            max_time.raw_value()
        );
        unittest::expect_eq!(
            affine.variable_to_monotonic(min_time).raw_value(),
            min_time.raw_value()
        );
        unittest::expect_eq!(
            affine.variable_to_monotonic(max_time).raw_value(),
            max_time.raw_value()
        );

        // Deterministic PRNG (xorshift64*) for reproducible property testing in-kernel.
        let mut rng_state: u64 = 0x853c_49e6_748f_ea9b ^ (Affine::K_PRECISION_BITS as u64);
        let mut next_u64 = || -> u64 {
            rng_state ^= rng_state >> 12;
            rng_state ^= rng_state << 25;
            rng_state ^= rng_state >> 27;
            rng_state.wrapping_mul(0x2545_f491_4f6c_dd1d)
        };

        for _ in 0..256 {
            let x = SchedTime::from_raw(next_u64() as i64);
            unittest::expect_eq!(affine.monotonic_to_variable(x).raw_value(), x.raw_value());
            unittest::expect_eq!(affine.variable_to_monotonic(x).raw_value(), x.raw_value());
        }

        let interval_count: i64 = 200;
        let interval_size = max_time.raw_value() / interval_count;
        let min_slope_raw = Affine::K_MIN_SLOPE.raw_value();
        let max_slope_raw = Affine::K_MAX_SLOPE.raw_value();
        let slope_span = (max_slope_raw - min_slope_raw + 1) as u64;

        let mut max_error: i64 = 0;
        for i in 0..interval_count {
            let interval_start = i * interval_size;
            let interval_end = interval_start + interval_size - 1;
            let span = (interval_end - interval_start + 1) as u64;
            let reference_time = SchedTime::from_raw(interval_start + (next_u64() % span) as i64);

            let slope = Slope::from_raw(min_slope_raw + (next_u64() % slope_span) as i64);

            let previous_affine = affine;
            affine.change_slope_at_monotonic_time(reference_time, slope);

            unittest::expect_eq!(
                previous_affine.monotonic_to_variable(reference_time).raw_value(),
                affine.monotonic_to_variable(reference_time).raw_value()
            );

            let rem_span = (interval_end - reference_time.raw_value() + 1) as u64;
            for _ in 0..8 {
                let monotonic = SchedTime::from_raw(
                    reference_time.raw_value() + (next_u64() % rem_span) as i64,
                );
                let variable_from_monotonic = affine.monotonic_to_variable(monotonic);
                let monotonic_from_variable = affine.variable_to_monotonic(variable_from_monotonic);
                let error = (monotonic_from_variable - monotonic).raw_value().abs();
                if error > max_error {
                    max_error = error;
                }
            }
        }

        unittest::expect_le!(max_error, error_limit);
    }

    /// Verifies `EffectiveProfile::get_weight_or_packed_deadline_params` packing logic.
    #[test]
    fn test_effective_profile_packing_logic() {
        let make_deadline_ep = |capacity_ns: SchedDuration, deadline_ns: SchedDuration| {
            let mut ep = EffectiveProfile::new(&BaseProfile::new_fair(0));
            ep.set_deadline(
                SchedDeadlineParams {
                    capacity_ns,
                    deadline_ns,
                    utilization: SchedUtilization::from_raw(0),
                },
                false,
            );
            ep
        };

        // Test case 1: Nominal deadline values (multiple of 10us)
        // Capacity 1ms (100 in 10us units), Deadline 10ms (1000 in 10us units)
        // Expected packed value: -1001000
        {
            let mut ep = make_deadline_ep(sched_ms(1), sched_ms(10));
            unittest::expect_eq!(ep.get_weight_or_packed_deadline_params(), -1_001_000);
        }

        // Test case 2: Unaligned capacity
        // Capacity 1ms + 5us (1,005,000 ns) -> 100 units; Deadline 10ms -> 1000 units.
        {
            let mut ep = make_deadline_ep(sched_ns(1_005_000), sched_ms(10));
            unittest::expect_eq!(ep.get_weight_or_packed_deadline_params(), -1_001_000);
        }

        // Test case 3: Clamping small values (< 10us -> 1 unit)
        {
            let mut ep = make_deadline_ep(sched_ns(1_000), sched_ns(2_000));
            unittest::expect_eq!(ep.get_weight_or_packed_deadline_params(), -10_001);
        }

        // Test case 4: Clamping large values (1s -> 9,999 units)
        {
            let mut ep = make_deadline_ep(sched_ms(1_000), sched_ms(1_000));
            unittest::expect_eq!(ep.get_weight_or_packed_deadline_params(), -99_999_999);
        }

        // Test case 5: Fair weights
        {
            let mut ep = EffectiveProfile::new(&BaseProfile::new_fair(0));
            ep.set_fair(SchedWeight::from_raw(0));
            unittest::expect_eq!(ep.get_weight_or_packed_deadline_params(), 0);

            ep.set_fair(SchedWeight::from_raw(12345));
            unittest::expect_eq!(ep.get_weight_or_packed_deadline_params(), 12345);
        }
    }

    /// Verifies `BandwidthReservationCache::add` insertion, eviction, and update behavior.
    #[test]
    fn test_bandwidth_reservation_cache_add() {
        let mut cache = BandwidthReservationCache::<4>::new();
        let t = SchedTime::from_raw;
        let u = SchedUtilization::from_raw;

        unittest::expect_eq!(cache.total_deferred_utilization().raw_value(), 0);

        unittest::expect_eq!(cache.add(1, t(10), u(1)).raw_value(), 0);
        unittest::expect_eq!(cache.add(2, t(20), u(2)).raw_value(), 0);
        unittest::expect_eq!(cache.add(3, t(30), u(3)).raw_value(), 0);
        unittest::expect_eq!(cache.add(4, t(40), u(4)).raw_value(), 0);
        unittest::expect_eq!(cache.total_deferred_utilization().raw_value(), 10);

        // Evicts entry with latest finish time (tid 4, finish 40, util 4).
        unittest::expect_eq!(cache.add(5, t(15), u(5)).raw_value(), 4);
        unittest::expect_eq!(cache.total_deferred_utilization().raw_value(), 11);

        // Later finish time than all existing entries has no effect.
        unittest::expect_eq!(cache.add(6, t(60), u(6)).raw_value(), 6);
        unittest::expect_eq!(cache.total_deferred_utilization().raw_value(), 11);

        // Updating existing tid returns previous reservation.
        unittest::expect_eq!(cache.add(5, t(25), u(6)).raw_value(), 5);
        unittest::expect_eq!(cache.total_deferred_utilization().raw_value(), 12);
    }

    /// Verifies `BandwidthReservationCache::prune` removal of expired reservations.
    #[test]
    fn test_bandwidth_reservation_cache_prune() {
        let mut cache = BandwidthReservationCache::<4>::new();
        let t = SchedTime::from_raw;
        let u = SchedUtilization::from_raw;

        unittest::expect_eq!(cache.total_deferred_utilization().raw_value(), 0);

        unittest::expect_eq!(cache.add(1, t(10), u(1)).raw_value(), 0);
        unittest::expect_eq!(cache.add(2, t(20), u(2)).raw_value(), 0);
        unittest::expect_eq!(cache.add(3, t(30), u(3)).raw_value(), 0);
        unittest::expect_eq!(cache.add(4, t(40), u(4)).raw_value(), 0);
        unittest::expect_eq!(cache.total_deferred_utilization().raw_value(), 10);

        // Pruning to earlier than any finish time should have no effect.
        unittest::expect_eq!(cache.prune(t(5)).raw_value(), 0);
        unittest::expect_eq!(cache.total_deferred_utilization().raw_value(), 10);

        unittest::expect_eq!(cache.prune(t(10)).raw_value(), 1);
        unittest::expect_eq!(cache.total_deferred_utilization().raw_value(), 9);

        unittest::expect_eq!(cache.prune(t(25)).raw_value(), 2);
        unittest::expect_eq!(cache.total_deferred_utilization().raw_value(), 7);

        // Pruning should remove all entries with earlier finish times.
        unittest::expect_eq!(cache.prune(t(50)).raw_value(), 7);
        unittest::expect_eq!(cache.total_deferred_utilization().raw_value(), 0);
    }

    /// Verifies `BandwidthReservationCache::clear` removal of all reservations.
    #[test]
    fn test_bandwidth_reservation_cache_clear() {
        let mut cache = BandwidthReservationCache::<4>::new();
        let t = SchedTime::from_raw;
        let u = SchedUtilization::from_raw;

        unittest::expect_eq!(cache.total_deferred_utilization().raw_value(), 0);

        unittest::expect_eq!(cache.add(1, t(10), u(1)).raw_value(), 0);
        unittest::expect_eq!(cache.add(2, t(20), u(2)).raw_value(), 0);
        unittest::expect_eq!(cache.add(3, t(30), u(3)).raw_value(), 0);
        unittest::expect_eq!(cache.add(4, t(40), u(4)).raw_value(), 0);
        unittest::expect_eq!(cache.total_deferred_utilization().raw_value(), 10);

        // Clearing the cache should remove all reservations and deferred utilization.
        unittest::expect_eq!(cache.clear().raw_value(), 10);
        unittest::expect_eq!(cache.total_deferred_utilization().raw_value(), 0);
    }

    /// Verifies `BandwidthReservationCache::clamp_to_next_finish_time` clamping behavior.
    #[test]
    fn test_bandwidth_reservation_cache_clamp_to_next_finish_time() {
        let mut cache = BandwidthReservationCache::<4>::new();
        let t = SchedTime::from_raw;
        let u = SchedUtilization::from_raw;

        unittest::expect_eq!(cache.total_deferred_utilization().raw_value(), 0);

        unittest::expect_eq!(cache.add(1, t(10), u(1)).raw_value(), 0);
        unittest::expect_eq!(cache.add(2, t(20), u(2)).raw_value(), 0);
        unittest::expect_eq!(cache.add(3, t(30), u(3)).raw_value(), 0);
        unittest::expect_eq!(cache.add(4, t(40), u(4)).raw_value(), 0);
        unittest::expect_eq!(cache.total_deferred_utilization().raw_value(), 10);

        unittest::expect_eq!(cache.clamp_to_next_finish_time(t(5)).raw_value(), 5);
        unittest::expect_eq!(cache.clamp_to_next_finish_time(t(10)).raw_value(), 10);
        unittest::expect_eq!(cache.clamp_to_next_finish_time(t(20)).raw_value(), 10);
        unittest::expect_eq!(cache.clamp_to_next_finish_time(t(30)).raw_value(), 10);
        unittest::expect_eq!(cache.clamp_to_next_finish_time(t(40)).raw_value(), 10);
        unittest::expect_eq!(cache.clamp_to_next_finish_time(t(50)).raw_value(), 10);

        unittest::expect_eq!(cache.remove(1).raw_value(), 1);
        unittest::expect_eq!(cache.total_deferred_utilization().raw_value(), 9);

        unittest::expect_eq!(cache.clamp_to_next_finish_time(t(5)).raw_value(), 5);
        unittest::expect_eq!(cache.clamp_to_next_finish_time(t(10)).raw_value(), 10);
        unittest::expect_eq!(cache.clamp_to_next_finish_time(t(20)).raw_value(), 20);
        unittest::expect_eq!(cache.clamp_to_next_finish_time(t(30)).raw_value(), 20);
        unittest::expect_eq!(cache.clamp_to_next_finish_time(t(40)).raw_value(), 20);
        unittest::expect_eq!(cache.clamp_to_next_finish_time(t(50)).raw_value(), 20);

        unittest::expect_eq!(cache.clear().raw_value(), 9);

        unittest::expect_eq!(cache.clamp_to_next_finish_time(t(5)).raw_value(), 5);
        unittest::expect_eq!(cache.clamp_to_next_finish_time(t(10)).raw_value(), 10);
        unittest::expect_eq!(cache.clamp_to_next_finish_time(t(20)).raw_value(), 20);
        unittest::expect_eq!(cache.clamp_to_next_finish_time(t(30)).raw_value(), 30);
        unittest::expect_eq!(cache.clamp_to_next_finish_time(t(40)).raw_value(), 40);
        unittest::expect_eq!(cache.clamp_to_next_finish_time(t(50)).raw_value(), 50);
    }

    /// Verifies `add_evicting_expired` reclaims expired slots and evicts the earliest-expiring entry when full.
    #[test]
    fn test_bandwidth_reservation_cache_add_evicting_expired() {
        let mut cache = BandwidthReservationCache::<4>::new();
        let t = SchedTime::from_raw;
        let u = SchedUtilization::from_raw;

        // Four reservations with the same horizon fill the cache.
        for tid in 1..=4 {
            unittest::expect_true!(cache.add_evicting_expired(tid, t(0), t(10), u(1)));
        }
        unittest::expect_eq!(cache.total_deferred_utilization().raw_value(), 4);

        // A fifth at the same time: nothing has expired, so the earliest-expiring (all equal,
        // the first) is evicted rather than the new one dropped.
        unittest::expect_true!(cache.add_evicting_expired(5, t(1), t(11), u(2)));
        unittest::expect_eq!(cache.total_deferred_utilization().raw_value(), 5);
        unittest::expect_eq!(cache.remove(1).raw_value(), 0);

        // Once the first entries have expired they are reclaimed before anything is evicted.
        unittest::expect_true!(cache.add_evicting_expired(6, t(10), t(20), u(3)));
        unittest::expect_eq!(cache.total_deferred_utilization().raw_value(), 5);
        unittest::expect_eq!(cache.remove(5).raw_value(), 2);
        unittest::expect_eq!(cache.remove(6).raw_value(), 3);
        unittest::expect_eq!(cache.total_deferred_utilization().raw_value(), 0);

        // Re-adding an existing tid replaces its entry.
        unittest::expect_true!(cache.add_evicting_expired(7, t(20), t(30), u(1)));
        unittest::expect_true!(cache.add_evicting_expired(7, t(21), t(31), u(4)));
        unittest::expect_eq!(cache.total_deferred_utilization().raw_value(), 4);
        unittest::expect_eq!(cache.remove(7).raw_value(), 4);
    }

    /// Verifies `BandwidthReservationCache` mixed add, evict, prune, and remove operations.
    #[test]
    fn test_bandwidth_reservation_cache_mix() {
        let mut cache = BandwidthReservationCache::<4>::new();
        let t = SchedTime::from_raw;
        let u = SchedUtilization::from_raw;

        unittest::expect_eq!(cache.total_deferred_utilization().raw_value(), 0);

        unittest::expect_eq!(cache.add(1, t(10), u(1)).raw_value(), 0);
        unittest::expect_eq!(cache.add(2, t(20), u(2)).raw_value(), 0);
        unittest::expect_eq!(cache.add(3, t(30), u(3)).raw_value(), 0);
        unittest::expect_eq!(cache.add(4, t(40), u(4)).raw_value(), 0);
        unittest::expect_eq!(cache.total_deferred_utilization().raw_value(), 10);

        // Adding another reservation with an earlier finish time than at least one
        // existing entry should evict the entry with the latest finish time and
        // return the reservation that was removed.
        unittest::expect_eq!(cache.add(5, t(15), u(5)).raw_value(), 4);
        unittest::expect_eq!(cache.total_deferred_utilization().raw_value(), 11);

        // Attempting to add another reservation with a later finish time than any
        // existing entry in the cache should have no effect.
        unittest::expect_eq!(cache.add(6, t(60), u(6)).raw_value(), 6);
        unittest::expect_eq!(cache.total_deferred_utilization().raw_value(), 11);

        // Prune the reservations with finish times less than or equal to 20,
        // returning the total bandwidth reservation removed.
        unittest::expect_eq!(cache.prune(t(20)).raw_value(), 8);
        unittest::expect_eq!(cache.total_deferred_utilization().raw_value(), 3);

        // Removing an entry that is not in the cache should have no effect.
        unittest::expect_eq!(cache.remove(6).raw_value(), 0);
        unittest::expect_eq!(cache.total_deferred_utilization().raw_value(), 3);

        // Removing an existing entry should return the reservation that was removed.
        unittest::expect_eq!(cache.remove(3).raw_value(), 3);
        unittest::expect_eq!(cache.total_deferred_utilization().raw_value(), 0);
    }

    /// Verifies `get_target_cpu_mask` active preference and single-CPU offline fallback.
    #[test]
    fn test_get_target_cpu_mask_offline_fallback() {
        let mut state = SchedulerState::new(BaseProfile::new_fair(0));

        // Unpinned thread uses only active CPUs.
        unittest::expect_eq!(state.get_target_cpu_mask(0b0011, 4), 0b0011);

        // Soft affinity pointing to an offline CPU is ignored in favor of active CPUs.
        state.soft_affinity = 0b1000;
        unittest::expect_eq!(state.get_target_cpu_mask(0b0011, 4), 0b0011);

        // Single-CPU hard affinity pinned to an offline initialized CPU falls back
        // to that CPU so the thread can be queued until the CPU returns online.
        state.hard_affinity = 0b1000;
        state.soft_affinity = CPU_MASK_ALL;
        unittest::expect_eq!(state.get_target_cpu_mask(0b0001, 4), 0b1000);

        // Multi-CPU hard affinity uses active CPUs when at least one allowed CPU is
        // active, and does not fall back to offline CPUs when all allowed CPUs are
        // offline.
        state.hard_affinity = 0b0110;
        unittest::expect_eq!(state.get_target_cpu_mask(0b0011, 4), 0b0010);
        state.hard_affinity = !0b0001;
        unittest::expect_eq!(state.get_target_cpu_mask(0b0001, 4), 0);

        // Single-CPU hard affinity restricted to an uninitialized CPU returns 0,
        // while `processor_count == CpuMask::BITS` handles bit 31 without overflow.
        state.hard_affinity = 1 << 7;
        unittest::expect_eq!(state.get_target_cpu_mask(0b0001, 4), 0);
        state.hard_affinity = 1 << 31;
        unittest::expect_eq!(state.get_target_cpu_mask(0b0001, 32), 1 << 31);
    }

    /// Verifies `apply_pending_fair_timeline_update` skips deadline profiles.
    #[test]
    fn test_apply_pending_fair_timeline_update_skips_deadline() {
        let mut state = SchedulerState::new(BaseProfile::new_fair(0));
        state.start_time = SchedTime::from_raw(100);
        state.finish_time = SchedTime::from_raw(200);

        // Fair effective profile receives the pending variable-to-monotonic update.
        // SAFETY: `state` is an unshared local `SchedulerState` with no live references.
        unsafe {
            SchedulerState::apply_pending_fair_timeline_update(
                &raw mut state,
                SchedTime::from_raw(1_000),
                SchedTime::from_raw(2_000),
            );
        }
        unittest::expect_eq!(state.start_time.raw_value(), 1_000);
        unittest::expect_eq!(state.finish_time.raw_value(), 2_000);

        // If promoted to deadline before `update_thread_timeline` runs, its monotonic
        // deadline parameters must not be overwritten with stale fair times.
        state.effective_profile.set_deadline(
            SchedDeadlineParams {
                capacity_ns: sched_ms(1),
                deadline_ns: sched_ms(10),
                utilization: SchedUtilization::from_raw(0),
            },
            false,
        );
        state.start_time = SchedTime::from_raw(5_000);
        state.finish_time = SchedTime::from_raw(15_000);
        // SAFETY: `state` is an unshared local `SchedulerState` with no live references.
        unsafe {
            SchedulerState::apply_pending_fair_timeline_update(
                &raw mut state,
                SchedTime::from_raw(1_000),
                SchedTime::from_raw(2_000),
            );
        }
        unittest::expect_eq!(state.start_time.raw_value(), 5_000);
        unittest::expect_eq!(state.finish_time.raw_value(), 15_000);
    }

    /// Builds a deadline `SchedulerState` with the given activation.
    fn deadline_state(
        capacity: SchedDuration,
        period: SchedDuration,
        start: SchedTime,
        used: SchedDuration,
    ) -> super::SchedulerState {
        let mut state = super::SchedulerState::new(BaseProfile::new_deadline(
            SchedDeadlineParams::new(capacity, period),
            false,
        ));
        state.start_time = start;
        state.finish_time = start + period;
        state.time_slice_ns = capacity;
        state.time_slice_used_ns = used;
        state
    }

    /// Builds a fair `SchedulerState` that inherits a deadline from a single waiter, returning
    /// the state together with its deadline (old) and fair (new) effective profiles as seen by
    /// a deadline-to-fair split.
    fn fair_target_inheriting(
        waiter: &super::SchedulerState,
    ) -> (super::SchedulerState, EffectiveProfile, EffectiveProfile) {
        let mut target = super::SchedulerState::new(BaseProfile::new_fair(16));
        let params = waiter.effective_profile.deadline();
        target.inherited_profile_values.uncapped_utilization = params.utilization;
        target.inherited_profile_values.min_deadline = params.deadline_ns;
        target.effective_profile.mark_inherited_profile_changed();
        target.recompute_effective_profile();
        let old_ep = target.effective_profile;
        assert!(old_ep.is_deadline());
        target.inherited_profile_values.uncapped_utilization = SchedUtilization::from_raw(0);
        target.inherited_profile_values.min_deadline = SchedDuration::from_raw(i64::MAX);
        target.effective_profile.mark_inherited_profile_changed();
        target.recompute_effective_profile();
        let new_ep = target.effective_profile;
        assert!(new_ep.is_fair());
        (target, old_ep, new_ep)
    }

    /// Deadline waiter splitting from a fair target holding a fair activation keeps its own.
    #[test]
    fn test_deadline_to_fair_split_keeps_waiter_activation() {
        // The target was between READY and RUNNING when the join landed, so it kept its fair
        // activation rather than adopting the waiter's; the waiter must not adopt it back and
        // is not charged (b/577229298).
        let capacity = sched_us(2600);
        let period = sched_ms(3);
        let mut waiter = deadline_state(
            capacity,
            period,
            SchedTime::from_raw(sched_ms(10).raw_value()),
            sched_us(250),
        );
        let (mut target, old_ep, new_ep) = fair_target_inheriting(&waiter);
        // A 10 ms fair window with the inherited capacity, 1 ms consumed.
        target.start_time = SchedTime::from_raw(sched_ms(10).raw_value());
        target.finish_time = SchedTime::from_raw(sched_ms(20).raw_value());
        target.time_slice_ns = capacity;
        target.time_slice_used_ns = sched_ms(1);

        super::split_node_from_pi_graph_impl(&mut waiter, &mut target, &old_ep, &new_ep, || {
            super::PiTargetContext::detached(SchedTime::from_raw(sched_ms(11).raw_value()))
        });

        unittest::expect_eq!(waiter.start_time.raw_value(), sched_ms(10).raw_value());
        unittest::expect_eq!(waiter.finish_time.raw_value(), sched_ms(13).raw_value());
        unittest::expect_eq!(waiter.time_slice_ns.raw_value(), capacity.raw_value());
        unittest::expect_eq!(waiter.time_slice_used_ns.raw_value(), sched_us(250).raw_value());
    }

    /// Deadline waiter splitting from a target still holding its lent activation is charged.
    #[test]
    fn test_deadline_to_fair_split_charges_waiter_for_consumption() {
        let capacity = sched_us(2600);
        let period = sched_ms(3);
        let mut waiter = deadline_state(
            capacity,
            period,
            SchedTime::from_raw(sched_ms(10).raw_value()),
            sched_us(250),
        );
        let (mut target, old_ep, new_ep) = fair_target_inheriting(&waiter);
        // The target holds the waiter's activation and has run 1 ms more under it.
        target.start_time = waiter.start_time;
        target.finish_time = waiter.finish_time;
        target.time_slice_ns = capacity;
        target.time_slice_used_ns = sched_us(1250);

        super::split_node_from_pi_graph_impl(&mut waiter, &mut target, &old_ep, &new_ep, || {
            super::PiTargetContext::detached(SchedTime::from_raw(sched_ms(11).raw_value()))
        });

        unittest::expect_eq!(waiter.finish_time.raw_value(), sched_ms(13).raw_value());
        unittest::expect_eq!(waiter.time_slice_ns.raw_value(), capacity.raw_value());
        unittest::expect_eq!(waiter.time_slice_used_ns.raw_value(), sched_us(1250).raw_value());
    }

    /// Deadline waiter splitting from a target with a window compressed by another waiter pays only consumption.
    #[test]
    fn test_deadline_to_fair_split_charges_consumption_not_compression() {
        // The target's window was compressed to the shorter waiter's finish time, so its time
        // slice used includes the compression shift `U * (8 ms - 4 ms) = 1 ms` on top of the
        // 0.5 ms actually consumed; only the consumption is charged to the longer-period waiter.
        let capacity = sched_ms(2);
        let period = sched_ms(8);
        let mut waiter = deadline_state(capacity, period, SchedTime::from_raw(0), sched_ms(0));
        let (mut target, old_ep, new_ep) = fair_target_inheriting(&waiter);
        // Composed with a 1 ms / 4 ms waiter: finish 4 ms, slice 2 ms, used 1.5 ms after the
        // shorter waiter split off (0.5 ms consumed + 1 ms compression shift).
        target.start_time = SchedTime::from_raw(0);
        target.finish_time = SchedTime::from_raw(sched_ms(4).raw_value());
        target.time_slice_ns = capacity;
        target.time_slice_used_ns = sched_us(1500);

        super::split_node_from_pi_graph_impl(&mut waiter, &mut target, &old_ep, &new_ep, || {
            super::PiTargetContext::detached(SchedTime::from_raw(sched_ms(1).raw_value()))
        });

        unittest::expect_eq!(waiter.finish_time.raw_value(), sched_ms(8).raw_value());
        unittest::expect_eq!(waiter.time_slice_used_ns.raw_value(), sched_us(500).raw_value());
    }

    // Utilization and processing rate share the same fixed point scale: 1.0 == 1 << 31.
    const ONE: i64 = 1 << 31;

    /// The time at which placement tests project candidates.
    const TEST_NOW: SchedTime = SchedTime::from_raw(100_000_000);

    /// Placement tests below were written against the `idle` affinity ordering; pin it so the
    /// default policy can change without rewriting them. `queue-time` has its own test.
    const LEGACY_TEST_POLICY: boot_options::FairPlacementAffinity =
        boot_options::FairPlacementAffinity::Idle;

    /// Weight of a default-priority fair thread, for the placement tests.
    fn unit_weight() -> SchedWeight {
        SchedWeight::from_raw(1 << 10)
    }

    /// Builds a `ThreadDemand` for a normal wakeup of a unit-weight fair thread with the given
    /// variable demand, last CPU 1 in cluster 0, as `ThreadDemand::get` would produce it.
    fn fair_demand(variable_utilization_raw: i64, variable_demand_enabled: bool) -> ThreadDemand {
        ThreadDemand {
            woken_thread_utilization: SchedUtilization::from_raw(0),
            current_thread_utilization: SchedUtilization::from_raw(0),
            inherited_utilization: SchedUtilization::from_raw(0),
            woken_thread_variable_utilization: SchedUtilization::from_raw(variable_utilization_raw),
            current_thread_variable_utilization: SchedUtilization::from_raw(0),
            woken_thread_weight: unit_weight(),
            current_thread_weight: SchedWeight::from_raw(0),
            woken_thread_finish_time: SchedTime::from_raw(0),
            woken_thread_last_cpu: 1,
            woken_thread_tid: 1,
            woken_thread_reservation_cpu: NO_RESERVATION_CPU,
            woken_thread_reservation_slot: 0,
            woken_thread_reserved_utilization: SchedUtilization::from_raw(0),
            woken_thread_last_cluster: 0,
            current_thread_cpu: INVALID_CPU,
            is_fair: true,
            variable_demand_enabled,
            deadline_wake_affinity: false,
            fair_placement_affinity: LEGACY_TEST_POLICY,
            preferred_cpu: INVALID_CPU,
            woken_thread_variable_reserved_until: SchedTime::min(),
            woken_thread_variable_reservation: SchedUtilization::from_raw(0),
        }
    }

    /// Builds a `CandidatePlacement` as `evaluate` would for `demand` on a CPU with the given
    /// cluster, idle state, maximum rate, exported deadline utilization, fair utilization, and
    /// runnable fair weight, without power level control, through the production projection.
    #[allow(clippy::too_many_arguments)]
    fn candidate(
        demand: &ThreadDemand,
        cpu: u32,
        cluster: usize,
        is_idle: bool,
        max_rate_raw: i64,
        deadline_util_raw: i64,
        fair_util_raw: i64,
        fair_weight_total: SchedWeight,
    ) -> CandidatePlacement {
        let load = CandidateLoad {
            processing_rate: SchedProcessingRate::from_raw(max_rate_raw),
            max_processing_rate: SchedProcessingRate::from_raw(max_rate_raw),
            deadline_utilization: SchedUtilization::from_raw(deadline_util_raw),
            fair_utilization: SchedUtilization::from_raw(fair_util_raw),
            fair_weight_total,
            woken_reservation_present: false,
        };
        CandidatePlacement::project(cpu, cluster, is_idle, load, demand, false, TEST_NOW).0
    }

    /// Verifies `projected_fair_share` under the cases that drive placement.
    #[test]
    fn test_projected_fair_share() {
        let w = unit_weight();

        // A weight that overflows the i64 product takes the scaled path and keeps the ratio:
        // 2^32 of 2^33 total is half the surplus, and 2^32 alone is all of it.
        let big = SchedWeight::from_raw(1i64 << 32);
        unittest::expect_eq!(
            projected_fair_share(
                SchedUtilization::from_raw(ONE),
                big,
                SchedProcessingRate::from_raw(ONE),
                SchedUtilization::from_raw(0),
                None,
                big
            )
            .raw_value(),
            ONE / 2
        );
        unittest::expect_eq!(
            projected_fair_share(
                SchedUtilization::from_raw(ONE),
                big,
                SchedProcessingRate::from_raw(ONE),
                SchedUtilization::from_raw(0),
                None,
                SchedWeight::from_raw(0)
            )
            .raw_value(),
            ONE
        );
        let share = |demand: i64, max: i64, dl: i64, fair: Option<i64>, others: SchedWeight| {
            projected_fair_share(
                SchedUtilization::from_raw(demand),
                w,
                SchedProcessingRate::from_raw(max),
                SchedUtilization::from_raw(dl),
                fair.map(SchedUtilization::from_raw),
                others,
            )
            .raw_value()
        };
        let none = SchedWeight::from_raw(0);

        // Idle CPU: the thread gets its whole demand, up to the CPU's capacity.
        unittest::expect_eq!(share(ONE / 4, ONE, 0, Some(0), none), ONE / 4);
        unittest::expect_eq!(share(ONE, ONE * 4 / 10, 0, None, none), ONE * 4 / 10);

        // Deadline load reduces what is available, regardless of fair sharing.
        unittest::expect_eq!(share(ONE, ONE, ONE / 2, Some(0), none), ONE / 2);

        // One equal-weight fair thread already saturating the CPU: entitlement is half.
        unittest::expect_eq!(share(ONE, ONE, 0, Some(ONE), w), ONE / 2);

        // One equal-weight fair thread using only 10%: the rest is available when consumption is
        // known, whereas `None` falls back to the weight-only entitlement (half).
        unittest::expect_eq!(share(ONE, ONE, 0, Some(ONE / 10), w), ONE - ONE / 10);
        unittest::expect_eq!(share(ONE, ONE, 0, None, w), ONE / 2);

        // Three equal-weight saturating threads: entitlement is a quarter.
        unittest::expect_eq!(
            share(ONE, ONE, 0, Some(ONE), SchedWeight::from_raw(3 * w.raw_value())),
            ONE / 4
        );
        unittest::expect_eq!(
            share(ONE, ONE, 0, None, SchedWeight::from_raw(3 * w.raw_value())),
            ONE / 4
        );

        // A light thread fits anywhere its demand is below its entitlement or the unused room.
        unittest::expect_eq!(share(ONE / 20, ONE, 0, Some(ONE), w), ONE / 20);
    }

    /// Verifies weighted decay scales the decay step by sample length and leaves peaks alone.
    #[test]
    fn test_peak_decay_delta_weighted() {
        let value = sched_ms(8);

        // Peaks are instant with or without weighting.
        unittest::expect_eq!(
            Scheduler::peak_decay_delta(value, sched_ms(10), false).raw_value(),
            sched_ms(2).raw_value()
        );
        unittest::expect_eq!(
            Scheduler::peak_decay_delta(value, sched_ms(10), true).raw_value(),
            sched_ms(2).raw_value()
        );

        // Unweighted: a 500 us sample decays an 8 ms estimate by alpha * (0.5 - 8) = -1.875 ms.
        let unweighted = Scheduler::peak_decay_delta(value, sched_us(500), false).raw_value();
        unittest::expect_eq!(unweighted, -sched_us(1875).raw_value());

        // `K_RECIPROCAL_DEFAULT_FAIR_PERIOD` is truncated, so compare within 1%.
        let approx = |actual: i64, expected: i64| {
            let tolerance = expected.abs() / 100 + 1;
            actual > expected - tolerance && actual < expected + tolerance
        };

        // Weighted: the same sample is 1/20 of the period, floored to 1/16, so the decay is
        // 1/16 of the unweighted step.
        let weighted = Scheduler::peak_decay_delta(value, sched_us(500), true).raw_value();
        unittest::expect_true!(weighted < 0);
        unittest::expect_true!(approx(weighted, unweighted / 16));

        // A 5 ms sample is half the period, so it decays at half the unweighted rate.
        let unweighted_5ms = Scheduler::peak_decay_delta(value, sched_ms(5), false).raw_value();
        let weighted_5ms = Scheduler::peak_decay_delta(value, sched_ms(5), true).raw_value();
        unittest::expect_true!(approx(weighted_5ms, unweighted_5ms / 2));

        // A zero-length sample is floored to 1/16 of the period.
        let z = sched_ms(0);
        let unweighted_z = Scheduler::peak_decay_delta(sched_ms(10), z, false).raw_value();
        let weighted_z = Scheduler::peak_decay_delta(sched_ms(10), z, true).raw_value();
        unittest::expect_true!(approx(weighted_z, unweighted_z / 16));

        // A sample equal to the estimate changes nothing.
        unittest::expect_eq!(
            Scheduler::peak_decay_delta(sched_ms(10), sched_ms(10), true).raw_value(),
            0
        );

        // A sample longer than the period is capped at a weight of 1 (within the truncation of
        // `K_RECIPROCAL_DEFAULT_FAIR_PERIOD`): a 15 ms sample decays a 20 ms estimate as the
        // unweighted step does.
        let unweighted_15ms = Scheduler::peak_decay_delta(sched_ms(20), sched_ms(15), false);
        let weighted_15ms = Scheduler::peak_decay_delta(sched_ms(20), sched_ms(15), true);
        unittest::expect_true!(approx(weighted_15ms.raw_value(), unweighted_15ms.raw_value()));
    }

    /// Verifies `ThreadDemand::variable_utilization` scaling, clamping, and disabled behavior.
    #[test]
    fn test_thread_demand_variable_utilization() {
        // 5 ms of expected runtime per 10 ms default period is 50% utilization.
        let half = ThreadDemand::variable_utilization(sched_ms(5), true);
        unittest::expect_eq!(
            half.raw_value(),
            SchedUtilization::from(K_RECIPROCAL_DEFAULT_FAIR_PERIOD * sched_ms(5)).raw_value()
        );
        // `K_RECIPROCAL_DEFAULT_FAIR_PERIOD` is truncated, so allow 1% error.
        unittest::expect_true!(
            half.raw_value() > ONE / 2 - ONE / 200 && half.raw_value() < ONE / 2 + ONE / 200
        );

        // A thread that runs continuously is clamped to one CPU, never more.
        let saturated = ThreadDemand::variable_utilization(sched_ms(30), true);
        unittest::expect_eq!(saturated.raw_value(), K_THREAD_UTILIZATION_MAX.raw_value());

        // Disabled: no variable demand regardless of runtime.
        unittest::expect_eq!(
            ThreadDemand::variable_utilization(sched_ms(30), false).raw_value(),
            0
        );
    }

    /// Verifies `get_effective_utilization` adds only the woken thread's variable demand.
    #[test]
    fn test_thread_demand_effective_utilization_includes_variable() {
        let now = SchedTime::from_raw(sched_ms(100).raw_value());
        let mut demand = fair_demand(ONE / 4, true);
        demand.current_thread_cpu = 2;
        demand.current_thread_variable_utilization = SchedUtilization::from_raw(ONE / 8);

        // Only the woken thread's demand is new, on the current thread's CPU and elsewhere:
        // the current thread is about to block, and its own CPU's load is adjusted for that
        // by `candidate_load` rather than here.
        unittest::expect_eq!(demand.get_effective_utilization(2, false, now).raw_value(), ONE / 4);
        unittest::expect_eq!(demand.get_effective_utilization(3, false, now).raw_value(), ONE / 4);
        // Power level control does not cause fair demand to be treated as cached on the last CPU.
        unittest::expect_eq!(demand.get_effective_utilization(0, true, now).raw_value(), ONE / 4);
    }

    /// Verifies a fair thread is placed where its projected deficit is smallest, across clusters.
    #[test]
    fn test_candidate_placement_fair_prefers_smallest_deficit() {
        let demand = fair_demand(ONE / 2, true);
        let w = unit_weight();
        let none = SchedWeight::from_raw(0);

        // An idle little core (max 0.4) in the thread's own cluster cannot supply 0.5; an idle
        // big core (max 1.0) in another cluster can. The big core wins despite the cluster
        // change.
        let little = candidate(&demand, 0, 0, true, ONE * 4 / 10, 0, 0, none);
        let big = candidate(&demand, 7, 2, true, ONE, 0, 0, none);
        unittest::expect_true!(little.deficit(&demand) > SchedUtilization::from_raw(0));
        unittest::expect_eq!(big.deficit(&demand).raw_value(), 0);
        unittest::expect_true!(big.is_better_than_with_policy(
            &little,
            &demand,
            LEGACY_TEST_POLICY
        ));
        unittest::expect_false!(little.is_better_than_with_policy(
            &big,
            &demand,
            LEGACY_TEST_POLICY
        ));

        // The little core is not sufficient to stop the search; the big core is not either,
        // since it is outside the thread's cluster and a closer fit might follow.
        unittest::expect_false!(little.is_sufficient_with_policy(&demand, LEGACY_TEST_POLICY));
        unittest::expect_false!(big.is_sufficient_with_policy(&demand, LEGACY_TEST_POLICY));
        // An idle, fitting CPU in the thread's own cluster is.
        let home = candidate(&demand, 1, 0, true, ONE, 0, 0, none);
        unittest::expect_true!(home.is_sufficient_with_policy(&demand, LEGACY_TEST_POLICY));

        // A deadline thread at 0.6 on an otherwise idle big core leaves only 0.4: deficit 0.1,
        // which queue length would not see. A mid core (max 0.8) shared with one saturating
        // equal-weight thread gives exactly the 0.4 entitlement, also deficit 0.1; both lose
        // to an idle mid.
        let big_with_deadline = candidate(&demand, 7, 2, true, ONE, ONE * 6 / 10, 0, none);
        let mid_shared = candidate(&demand, 4, 1, false, ONE * 8 / 10, 0, ONE * 8 / 10, w);
        let mid_idle = candidate(&demand, 5, 1, true, ONE * 8 / 10, 0, 0, none);
        let near = |a: i64, b: i64| (a - b).abs() <= 2; // integer division rounding
        unittest::expect_true!(near(big_with_deadline.deficit(&demand).raw_value(), ONE / 10));
        unittest::expect_true!(near(mid_shared.deficit(&demand).raw_value(), ONE / 10));
        unittest::expect_true!(mid_idle.is_better_than_with_policy(
            &big_with_deadline,
            &demand,
            LEGACY_TEST_POLICY
        ));
        unittest::expect_true!(mid_idle.is_better_than_with_policy(
            &mid_shared,
            &demand,
            LEGACY_TEST_POLICY
        ));

        // Between two candidates that fit equally, the affinity policy decides: under
        // `headroom` the thread's own (busy but available) cluster wins; under `idle` the idle
        // mid core wins. An idle home CPU beats a busy one under every policy.
        let home_busy = candidate(&demand, 1, 0, false, ONE, 0, ONE / 10, w);
        unittest::expect_true!(home_busy.is_better_than_with_policy(
            &mid_idle,
            &demand,
            boot_options::FairPlacementAffinity::Headroom
        ));
        unittest::expect_true!(mid_idle.is_better_than_with_policy(
            &home_busy,
            &demand,
            boot_options::FairPlacementAffinity::Idle
        ));
        unittest::expect_true!(home.is_better_than_with_policy(
            &home_busy,
            &demand,
            LEGACY_TEST_POLICY
        ));

        // For a light thread whose deficit is zero everywhere, power delta precedes headroom so an
        // active energy model still chooses an idle little core over an idle big core, while equal
        // power ties break on headroom and then weight entitlement.
        let mut light = fair_demand(ONE / 20, true);
        light.woken_thread_last_cluster = usize::MAX;
        let mut idle_little = candidate(&light, 0, 0, true, ONE * 2 / 10, 0, 0, none);
        idle_little.estimated_power_delta_nw = 100;
        let mut idle_big = candidate(&light, 7, 3, true, ONE, 0, 0, none);
        idle_big.estimated_power_delta_nw = 500;
        unittest::expect_true!(idle_little.is_better_than_with_policy(
            &idle_big,
            &light,
            LEGACY_TEST_POLICY
        ));

        let w2 = SchedWeight::from_raw(2 * w.raw_value());
        let busy_one_co = candidate(&light, 2, 1, false, ONE * 8 / 10, 0, ONE / 10, w);
        let busy_two_co = candidate(&light, 3, 1, false, ONE * 8 / 10, 0, ONE / 10, w2);
        unittest::expect_eq!(
            busy_one_co.fair_headroom.raw_value(),
            busy_two_co.fair_headroom.raw_value()
        );
        unittest::expect_true!(busy_one_co.is_better_than_with_policy(
            &busy_two_co,
            &light,
            LEGACY_TEST_POLICY
        ));
    }

    /// Verifies a deadline thread is never placed on a CPU short of its demand when one fits.
    #[test]
    fn test_candidate_placement_deadline_strict_fit() {
        let none = SchedWeight::from_raw(0);
        let mut demand = fair_demand(0, true);
        demand.is_fair = false;
        demand.woken_thread_utilization = SchedUtilization::from_raw(ONE / 2);

        // A CPU that admits the thread exactly, and a lower-power CPU short of it by less than
        // `PLACEMENT_DEFICIT_MARGIN`. The margin is noise for a projected fair share; a declared
        // deadline demand has none, so the fitting CPU wins regardless of power.
        let short_by = PLACEMENT_DEFICIT_MARGIN.raw_value() / 2;
        let mut fits = candidate(&demand, 7, 2, true, ONE / 2, 0, 0, none);
        fits.estimated_power_delta_nw = 500;
        let mut short = candidate(&demand, 0, 0, true, ONE / 2 - short_by, 0, 0, none);
        short.estimated_power_delta_nw = 100;
        unittest::expect_eq!(fits.deficit(&demand).raw_value(), 0);
        unittest::expect_eq!(short.deficit(&demand).raw_value(), short_by);
        unittest::expect_true!(fits.is_better_than_with_policy(
            &short,
            &demand,
            LEGACY_TEST_POLICY
        ));
        unittest::expect_false!(short.is_better_than_with_policy(
            &fits,
            &demand,
            LEGACY_TEST_POLICY
        ));

        // Between two CPUs that both admit it, the lower power cost still wins.
        let mut fits_cheap = candidate(&demand, 4, 1, true, ONE / 2, 0, 0, none);
        fits_cheap.estimated_power_delta_nw = 300;
        unittest::expect_true!(fits_cheap.is_better_than_with_policy(
            &fits,
            &demand,
            LEGACY_TEST_POLICY
        ));

        // The same shortfall on a fair thread is within the noise margin, so power decides.
        let mut fair = fair_demand(ONE / 2, true);
        fair.woken_thread_last_cluster = usize::MAX;
        let mut fair_fits = candidate(&fair, 7, 2, true, ONE / 2, 0, 0, none);
        fair_fits.estimated_power_delta_nw = 500;
        let mut fair_short = candidate(&fair, 0, 0, true, ONE / 2 - short_by, 0, 0, none);
        fair_short.estimated_power_delta_nw = 100;
        unittest::expect_true!(fair_short.deficit(&fair) <= PLACEMENT_DEFICIT_MARGIN);
        unittest::expect_true!(fair_short.is_better_than_with_policy(
            &fair_fits,
            &fair,
            LEGACY_TEST_POLICY
        ));
    }

    /// Verifies a thread pending demand-driven migration is infeasible on its saturated CPU's class.
    #[test]
    fn test_candidate_placement_demand_migration_prefers_larger_cpu() {
        // A thread saturating a little core (max rate 0.4) reads as 0.4 demand; after being
        // marked for demand-driven migration it is placed as demanding just over 0.4.
        let little_max = SchedProcessingRate::from_raw(ONE * 4 / 10);
        let placed = ThreadDemand::migration_placement_utilization(
            SchedUtilization::from_raw(ONE * 4 / 10),
            little_max,
        );
        unittest::expect_true!(placed.raw_value() > little_max.raw_value());
        unittest::expect_true!(placed.raw_value() < ONE / 2);
        // A larger estimate is not reduced.
        unittest::expect_eq!(
            ThreadDemand::migration_placement_utilization(
                SchedUtilization::from_raw(ONE),
                little_max
            )
            .raw_value(),
            ONE
        );

        let demand = fair_demand(placed.raw_value(), true);
        let none = SchedWeight::from_raw(0);

        // Every little core, idle or not, leaves a deficit; an idle big core does not.
        let little_idle = candidate(&demand, 0, 0, true, ONE * 4 / 10, 0, 0, none);
        let big_idle = candidate(&demand, 7, 2, true, ONE, 0, 0, none);
        unittest::expect_true!(little_idle.deficit(&demand) > SchedUtilization::from_raw(0));
        unittest::expect_eq!(big_idle.deficit(&demand).raw_value(), 0);
        unittest::expect_true!(big_idle.is_better_than_with_policy(
            &little_idle,
            &demand,
            LEGACY_TEST_POLICY
        ));
        unittest::expect_false!(little_idle.is_better_than_with_policy(
            &big_idle,
            &demand,
            LEGACY_TEST_POLICY
        ));

        // A big core shared with one saturating thread gives half of it, 0.5: still enough.
        let big_shared = candidate(&demand, 7, 2, false, ONE, 0, ONE, unit_weight());
        unittest::expect_eq!(big_shared.deficit(&demand).raw_value(), 0);
        unittest::expect_true!(big_shared.is_better_than_with_policy(
            &little_idle,
            &demand,
            LEGACY_TEST_POLICY
        ));
    }

    /// Verifies a reserved variable demand is not counted again on the thread's last CPU.
    #[test]
    fn test_thread_demand_effective_utilization_skips_reserved() {
        let now = SchedTime::from_raw(sched_ms(100).raw_value());
        let mut demand = fair_demand(ONE / 4, true);
        demand.woken_thread_last_cpu = 1;
        // Reservation far in the future: still reserved on CPU 1, not elsewhere.
        demand.woken_thread_variable_reserved_until = SchedTime::max();
        unittest::expect_eq!(demand.get_effective_utilization(1, true, now).raw_value(), 0);
        unittest::expect_eq!(demand.get_effective_utilization(2, true, now).raw_value(), ONE / 4);
        // Without power level control there are no reservations.
        unittest::expect_eq!(demand.get_effective_utilization(1, false, now).raw_value(), ONE / 4);
        // An expired reservation does not suppress the demand.
        demand.woken_thread_variable_reserved_until = SchedTime::min();
        unittest::expect_eq!(demand.get_effective_utilization(1, true, now).raw_value(), ONE / 4);
    }

    /// Verifies a pending demand-driven migration starts the CPU search at its chosen target.
    #[test]
    fn test_thread_demand_initial_cpu_prefers_migration_target() {
        let mut demand = fair_demand(ONE / 4, true);
        demand.woken_thread_last_cpu = 1;
        unittest::expect_eq!(demand.initial_cpu(), 1);

        demand.preferred_cpu = 5;
        unittest::expect_eq!(demand.initial_cpu(), 5);

        // A synchronous wakeup still starts at the current thread's CPU.
        demand.current_thread_cpu = 3;
        unittest::expect_eq!(demand.initial_cpu(), 3);
    }

    /// Verifies the demand floor a migrated thread carries keeps it out of its old CPU class.
    #[test]
    fn test_migration_floor_exceeds_source_class_max_rate() {
        // A thread that saturated a little core (max rate 0.4) and was placed with the
        // migration floor has an estimate just above 0.4 of a period, so an idle little core
        // asking "does this fit at my maximum rate?" (the steal predicate) gets no.
        let little_max = SchedProcessingRate::from_raw(ONE * 4 / 10);
        let floor = ThreadDemand::migration_placement_utilization(
            SchedUtilization::from_raw(0),
            little_max,
        );
        let floor_runtime = SchedDuration::from(floor * super::K_DEFAULT_FAIR_PERIOD);
        let as_utilization = ThreadDemand::variable_utilization(floor_runtime, true);
        unittest::expect_true!(as_utilization > SchedUtilization::from_raw(little_max.raw_value()));
        // ...while a big core (max rate 1.0) can take it.
        unittest::expect_true!(as_utilization <= SchedUtilization::from_raw(ONE));
    }

    /// Verifies how each fair placement affinity policy weighs the last cluster against availability.
    #[test]
    fn test_candidate_placement_fair_affinity_policy() {
        use boot_options::FairPlacementAffinity::{Cluster, Headroom, Idle, QueueTime};
        let w = unit_weight();
        let w2 = SchedWeight::from_raw(w.raw_value() * 2);

        // A thread with no demand estimate yet (a fresh launch thread): a busy little core in
        // its last cluster, saturated by an equal-weight thread (headroom 0.4 * 1/2 = 0.2 of the
        // little's 0.4 rate, i.e. above the 0.1 floor), versus an idle big core elsewhere.
        let unknown = fair_demand(0, true);
        let busy_little = candidate(&unknown, 0, 0, false, ONE * 4 / 10, 0, ONE * 4 / 10, w);
        let idle_big = candidate(&unknown, 7, 2, true, ONE, 0, 0, SchedWeight::from_raw(0));
        unittest::expect_eq!(busy_little.deficit(&unknown).raw_value(), 0);
        unittest::expect_true!(busy_little.is_available);
        // cluster: the busy home cluster wins. idle: the idle big wins. headroom: the little's
        // projected share (0.2) covers the unknown-demand floor (0.1), so it is available and
        // the home cluster wins again.
        unittest::expect_true!(
            busy_little.is_better_than_with_policy(&idle_big, &unknown, Cluster)
        );
        unittest::expect_false!(busy_little.is_better_than_with_policy(&idle_big, &unknown, Idle));
        unittest::expect_true!(idle_big.is_better_than_with_policy(&busy_little, &unknown, Idle));
        unittest::expect_true!(
            busy_little.is_better_than_with_policy(&idle_big, &unknown, Headroom)
        );

        // The same little core shared with two equal-weight saturating threads: headroom
        // 0.4 / 3 = 0.133 still clears the floor, so it is available; with a 0.47 deadline load
        // on top the post-deadline surplus is 0, so it is not available and headroom sends the
        // thread to the idle big while cluster keeps it home.
        let crowded = candidate(&unknown, 0, 0, false, ONE * 4 / 10, 0, ONE * 4 / 10, w2);
        unittest::expect_true!(crowded.is_available);
        let starved =
            candidate(&unknown, 1, 0, false, ONE * 4 / 10, ONE * 47 / 100, ONE * 4 / 10, w2);
        unittest::expect_false!(starved.is_available);
        unittest::expect_true!(starved.is_better_than_with_policy(&idle_big, &unknown, Cluster));
        unittest::expect_true!(idle_big.is_better_than_with_policy(&starved, &unknown, Headroom));
        unittest::expect_false!(starved.is_better_than_with_policy(&idle_big, &unknown, Headroom));

        // A thread with a known light demand of 0.02: a little core with a 0.2 deadline load and
        // two saturating equal-weight peers has only 0.2 / 3 = 0.067 of headroom for it, below the
        // unknown-demand floor but above its actual demand, so it fits, is available, and the
        // home cluster keeps it under the `headroom` policy.
        let light = fair_demand(ONE * 2 / 100, true);
        let tight_little =
            candidate(&light, 1, 0, false, ONE * 4 / 10, ONE * 2 / 10, ONE * 4 / 10, w2);
        let idle_big_l = candidate(&light, 7, 2, true, ONE, 0, 0, SchedWeight::from_raw(0));
        unittest::expect_eq!(tight_little.deficit(&light).raw_value(), 0);
        unittest::expect_true!(tight_little.fair_headroom < PLACEMENT_UNKNOWN_DEMAND_FLOOR);
        unittest::expect_true!(tight_little.is_available);
        unittest::expect_true!(tight_little.is_better_than_with_policy(
            &idle_big_l,
            &light,
            Headroom
        ));
        unittest::expect_false!(idle_big_l.is_better_than_with_policy(
            &tight_little,
            &light,
            Headroom
        ));

        // A thread with a known demand of 0.3: the crowded little (share 0.133) cannot supply
        // it, so it has a deficit there and every policy prefers the idle big; availability is
        // moot once feasibility differs.
        let heavy = fair_demand(ONE * 3 / 10, true);
        let crowded_h = candidate(&heavy, 0, 0, false, ONE * 4 / 10, 0, ONE * 4 / 10, w2);
        let idle_big_h = candidate(&heavy, 7, 2, true, ONE, 0, 0, SchedWeight::from_raw(0));
        unittest::expect_true!(crowded_h.deficit(&heavy) > SchedUtilization::from_raw(0));
        unittest::expect_false!(crowded_h.is_available);
        for policy in [Cluster, Idle, Headroom, QueueTime] {
            unittest::expect_true!(
                idle_big_h.is_better_than_with_policy(&crowded_h, &heavy, policy)
            );
        }

        // Deadline threads ignore the policy entirely: availability is never set and the
        // ordering is power, deadline load, idle.
        let mut dl = fair_demand(0, true);
        dl.is_fair = false;
        dl.woken_thread_utilization = SchedUtilization::from_raw(ONE / 10);
        let dl_busy = candidate(&dl, 0, 0, false, ONE * 4 / 10, 0, 0, w);
        let dl_idle = candidate(&dl, 7, 2, true, ONE, 0, 0, SchedWeight::from_raw(0));
        unittest::expect_false!(dl_busy.is_available);
        for policy in [Cluster, Idle, Headroom, QueueTime] {
            unittest::expect_true!(dl_idle.is_better_than_with_policy(&dl_busy, &dl, policy));
        }
    }

    /// Verifies the `queue-time` policy: least queue time in-cluster, 250us to cross, 25us to stop.
    #[test]
    fn test_candidate_placement_queue_time_policy() {
        use boot_options::FairPlacementAffinity::QueueTime;
        let w = unit_weight();
        let none = SchedWeight::from_raw(0);
        // Demand unknown (variable demand placement off): deficit is zero everywhere.
        let demand = fair_demand(0, false);

        // Queue time is the candidate's fair utilization over the 10 ms period at its rate:
        // 0.01 of a full-rate CPU is 100 us; 0.001 is 10 us.
        let q = |util_raw: i64, rate_raw: i64| {
            queue_time_from_load(
                SchedUtilization::from_raw(util_raw),
                SchedProcessingRate::from_raw(rate_raw),
            )
        };
        // Fixed-point truncation: within a few ns of the nominal value.
        let near = |a: i64, b: i64| (a - b).abs() <= 4;
        unittest::expect_true!(near(q(ONE / 100, ONE).raw_value(), 100_000));
        unittest::expect_true!(near(q(ONE / 100, ONE / 2).raw_value(), 200_000));
        unittest::expect_eq!(q(0, ONE).raw_value(), 0);

        // Home cluster 0 (CPUs 0,1): CPU 0 has 100 us queued, CPU 1 has 40 us queued, CPU 2 in
        // cluster 1 is idle. Within the cluster the lighter CPU wins; the idle CPU in the other
        // cluster does not pull the thread across because the home candidate is under 250 us.
        let home_100 = candidate(&demand, 0, 0, false, ONE, 0, ONE / 100, w);
        let home_40 = candidate(&demand, 1, 0, false, ONE, 0, ONE * 4 / 1000, w);
        let idle_other = candidate(&demand, 2, 1, true, ONE, 0, 0, none);
        unittest::expect_true!(near(home_100.queue_time_ns.raw_value(), 100_000));
        unittest::expect_true!(near(home_40.queue_time_ns.raw_value(), 40_000));
        unittest::expect_eq!(idle_other.queue_time_ns.raw_value(), 0);
        unittest::expect_true!(home_40.is_better_than_with_policy(&home_100, &demand, QueueTime));
        unittest::expect_false!(home_100.is_better_than_with_policy(&home_40, &demand, QueueTime));
        unittest::expect_false!(
            idle_other.is_better_than_with_policy(&home_40, &demand, QueueTime)
        );
        unittest::expect_false!(
            idle_other.is_better_than_with_policy(&home_100, &demand, QueueTime)
        );
        // ...and from the other side too: a search that started outside the last cluster
        // still comes home while home is under the threshold.
        unittest::expect_true!(home_100.is_better_than_with_policy(
            &idle_other,
            &demand,
            QueueTime
        ));

        // With 300 us queued at home, the idle CPU in the other cluster wins; a busier CPU in
        // the other cluster (400 us) still does not.
        let home_300 = candidate(&demand, 0, 0, false, ONE, 0, ONE * 3 / 100, w);
        let other_400 = candidate(&demand, 3, 1, false, ONE, 0, ONE * 4 / 100, w);
        unittest::expect_true!(
            idle_other.is_better_than_with_policy(&home_300, &demand, QueueTime)
        );
        unittest::expect_false!(
            other_400.is_better_than_with_policy(&home_300, &demand, QueueTime)
        );
        unittest::expect_false!(home_300.is_better_than_with_policy(
            &idle_other,
            &demand,
            QueueTime
        ));

        // Between two foreign CPUs there is no affinity to defend: a third cluster's CPU
        // competes on queue time (and deadline load) alone, in both directions. From the
        // overloaded home CPU either foreign CPU is reachable, and an overloaded home CPU still
        // beats a foreign CPU with more queued.
        let third_20 = candidate(&demand, 6, 2, false, ONE, 0, ONE * 2 / 1000, w);
        let third_idle = candidate(&demand, 7, 2, true, ONE, 0, 0, none);
        unittest::expect_true!(
            idle_other.is_better_than_with_policy(&third_20, &demand, QueueTime)
        );
        unittest::expect_false!(third_20.is_better_than_with_policy(
            &idle_other,
            &demand,
            QueueTime
        ));
        unittest::expect_false!(third_idle.is_better_than_with_policy(
            &idle_other,
            &demand,
            QueueTime
        ));
        unittest::expect_true!(third_20.is_better_than_with_policy(&home_300, &demand, QueueTime));
        unittest::expect_true!(
            third_idle.is_better_than_with_policy(&home_300, &demand, QueueTime)
        );
        unittest::expect_true!(home_300.is_better_than_with_policy(&other_400, &demand, QueueTime));
        unittest::expect_false!(
            other_400.is_better_than_with_policy(&home_300, &demand, QueueTime)
        );

        // Equal queue time within a cluster: the less deadline-loaded CPU wins.
        let home_40_dl = candidate(&demand, 1, 0, false, ONE, ONE / 10, ONE * 4 / 1000, w);
        unittest::expect_true!(home_40.is_better_than_with_policy(&home_40_dl, &demand, QueueTime));

        // Early stop: at or under 25 us the search stops; above it continues even if idle-free.
        let home_25 = candidate(&demand, 0, 0, false, ONE, 0, ONE * 25 / 10_000, w);
        unittest::expect_true!(near(home_25.queue_time_ns.raw_value(), 25_000));
        unittest::expect_true!(home_25.is_sufficient_with_policy(&demand, QueueTime));
        unittest::expect_false!(home_40.is_sufficient_with_policy(&demand, QueueTime));
        unittest::expect_true!(idle_other.is_sufficient_with_policy(&demand, QueueTime));

        // A slower CPU's queue drains slower: 0.01 at half rate is 200 us.
        let slow_home = candidate(&demand, 0, 0, false, ONE / 2, 0, ONE / 100, w);
        unittest::expect_true!(near(slow_home.queue_time_ns.raw_value(), 200_000));

        // Feasibility still comes first when demand is known: a 0.5 thread prefers an idle big
        // core over a little core that cannot supply it, regardless of queue time.
        let heavy = fair_demand(ONE / 2, true);
        let little_idle = candidate(&heavy, 0, 0, true, ONE * 4 / 10, 0, 0, none);
        let big_idle = candidate(&heavy, 7, 2, true, ONE, 0, 0, none);
        unittest::expect_true!(big_idle.is_better_than_with_policy(
            &little_idle,
            &heavy,
            QueueTime
        ));
    }

    /// Verifies that without variable demand a fair thread is placed by cluster, idle, and headroom.
    #[test]
    fn test_candidate_placement_fair_without_variable_demand() {
        let demand = fair_demand(0, false);
        let w = unit_weight();
        let none = SchedWeight::from_raw(0);

        // With no demand estimate the thread has no deficit anywhere, so an idle little core in
        // its own cluster beats an idle big core elsewhere, and is sufficient.
        let little = candidate(&demand, 0, 0, true, ONE * 4 / 10, 0, 0, none);
        let big = candidate(&demand, 7, 2, true, ONE, 0, 0, none);
        unittest::expect_false!(big.is_better_than_with_policy(
            &little,
            &demand,
            LEGACY_TEST_POLICY
        ));
        unittest::expect_true!(little.is_better_than_with_policy(
            &big,
            &demand,
            LEGACY_TEST_POLICY
        ));
        unittest::expect_true!(little.is_sufficient_with_policy(&demand, LEGACY_TEST_POLICY));

        // With no demand to project, headroom and deadline load still order otherwise equal
        // candidates: between two idle CPUs in the thread's cluster, the one without deadline
        // load wins.
        let loaded = candidate(&demand, 1, 0, true, ONE * 4 / 10, ONE / 4, 0, none);
        unittest::expect_eq!(loaded.deficit(&demand).raw_value(), 0);
        unittest::expect_true!(little.is_better_than_with_policy(
            &loaded,
            &demand,
            LEGACY_TEST_POLICY
        ));
        unittest::expect_false!(loaded.is_better_than_with_policy(
            &little,
            &demand,
            LEGACY_TEST_POLICY
        ));

        // Outside the thread's home cluster when all candidates are busy, fair headroom orders
        // CPUs by post-deadline weight share: busy big (0.500) > busy mid (0.402) > busy mid
        // sharing with a 0.47 deadline thread (0.167) > busy little (0.101), rather than letting
        // a busy little core with zero deadline load beat larger busy CPUs.
        let mut outside = fair_demand(0, false);
        outside.woken_thread_last_cluster = usize::MAX;
        let busy_little = candidate(&outside, 0, 0, false, ONE * 202 / 1000, 0, 0, w);
        let busy_mid_dl =
            candidate(&outside, 2, 1, false, ONE * 805 / 1000, ONE * 471 / 1000, 0, w);
        let busy_mid = candidate(&outside, 3, 1, false, ONE * 805 / 1000, 0, 0, w);
        let busy_big = candidate(&outside, 7, 3, false, ONE, 0, 0, w);
        unittest::expect_true!(busy_big.is_better_than_with_policy(
            &busy_mid,
            &outside,
            LEGACY_TEST_POLICY
        ));
        unittest::expect_true!(busy_mid.is_better_than_with_policy(
            &busy_mid_dl,
            &outside,
            LEGACY_TEST_POLICY
        ));
        unittest::expect_true!(busy_mid_dl.is_better_than_with_policy(
            &busy_little,
            &outside,
            LEGACY_TEST_POLICY
        ));
        unittest::expect_false!(busy_little.is_better_than_with_policy(
            &busy_mid_dl,
            &outside,
            LEGACY_TEST_POLICY
        ));
    }

    /// Builds a `ThreadDemand` for a synchronous wakeup of a unit-weight fair thread by the
    /// current thread on CPU 0, which has the given constant and variable demand and weight.
    fn sync_demand(
        woken_variable_raw: i64,
        current_utilization_raw: i64,
        current_variable_raw: i64,
        current_weight: SchedWeight,
        current_is_fair: bool,
    ) -> ThreadDemand {
        let mut demand = fair_demand(woken_variable_raw, true);
        demand.woken_thread_last_cpu = 0;
        demand.current_thread_cpu = 0;
        demand.current_thread_utilization = SchedUtilization::from_raw(current_utilization_raw);
        demand.current_thread_variable_utilization =
            SchedUtilization::from_raw(current_variable_raw);
        demand.current_thread_weight = current_weight;
        demand.is_fair = current_is_fair;
        // As `ThreadDemand::get` does for a deadline caller: the callee inherits the caller's
        // utilization and is placed as a deadline thread without variable demand.
        if !current_is_fair {
            demand.inherited_utilization = demand.current_thread_utilization;
            demand.woken_thread_variable_utilization = SchedUtilization::from_raw(0);
        }
        demand
    }

    /// Verifies `candidate_load` removes the current thread's load only from its own CPU on a synchronous wakeup.
    #[test]
    fn test_thread_demand_candidate_load_sync_waker() {
        let w = unit_weight();
        let w2 = SchedWeight::from_raw(2 * w.raw_value());
        let load = |demand: &ThreadDemand, cpu: u32| {
            let (dl, fair, weight) = demand.candidate_load(
                cpu,
                SchedUtilization::from_raw(ONE / 2),
                SchedUtilization::from_raw(ONE / 4),
                w2,
            );
            [dl.raw_value(), fair.raw_value(), weight.raw_value()]
        };
        let unchanged = [ONE / 2, ONE / 4, w2.raw_value()];
        macro_rules! expect_load {
            ($actual:expr, $expected:expr) => {
                let (actual, expected): ([i64; 3], [i64; 3]) = ($actual, $expected);
                for i in 0..3 {
                    unittest::expect_eq!(actual[i], expected[i]);
                }
            };
        }

        // Normal wakeup: no current thread, nothing is adjusted.
        let normal = fair_demand(ONE / 8, true);
        expect_load!(load(&normal, 0), unchanged);

        // Synchronous wakeup by a fair thread: its demand and weight leave its own CPU only.
        let sync = sync_demand(ONE / 8, 0, ONE / 8, w, true);
        expect_load!(load(&sync, 0), [ONE / 2, ONE / 8, w.raw_value()]);
        expect_load!(load(&sync, 1), unchanged);

        // Synchronous wakeup by a deadline thread: its constant demand and its runtime
        // estimate (which its CPU's variable utilization includes) leave its own CPU.
        let sync_dl = sync_demand(ONE / 8, ONE / 4, ONE / 8, SchedWeight::from_raw(0), false);
        expect_load!(load(&sync_dl, 0), [ONE / 4, ONE / 8, w2.raw_value()]);

        // Latched values may be inconsistent with the exported totals: clamp at zero.
        let stale = sync_demand(ONE / 8, ONE, ONE, SchedWeight::from_raw(4 * w.raw_value()), true);
        expect_load!(load(&stale, 0), [0, 0, 0]);

        // The adjustment does not depend on variable demand placement: a deadline caller's
        // constant demand leaves its CPU either way.
        let mut off = sync_demand(0, ONE / 4, 0, SchedWeight::from_raw(0), false);
        off.variable_demand_enabled = false;
        expect_load!(load(&off, 0), [ONE / 4, ONE / 4, w2.raw_value()]);
    }

    /// Verifies a fair callee of a deadline caller is placed as the deadline thread it is about to become.
    #[test]
    fn test_candidate_placement_sync_deadline_waker_stays_local() {
        let none = SchedWeight::from_raw(0);
        // A deadline caller using the whole of CPU 0 wakes a fair callee with a small estimate.
        // CPU 0's variable utilization carries the caller's runtime estimate (15/16 of a CPU)
        // as well, which the demand latches as the current thread's variable utilization.
        let demand = sync_demand(ONE / 16, ONE, ONE * 15 / 16, none, false);
        unittest::expect_false!(demand.is_fair);
        unittest::expect_eq!(demand.inherited_utilization.raw_value(), ONE);
        unittest::expect_eq!(demand.woken_thread_variable_utilization.raw_value(), 0);

        // The caller's CPU is evaluated as it will be once the caller blocks and the callee
        // inherits its deadline: the caller's whole CPU moves from the caller to the callee,
        // which fits exactly, and fitting on the current CPU is sufficient to stop the search.
        let home = candidate(&demand, 0, 0, false, ONE, ONE, ONE * 15 / 16, none);
        unittest::expect_eq!(home.deadline_utilization.raw_value(), 0);
        unittest::expect_eq!(home.required_processing_rate.raw_value(), ONE);
        unittest::expect_eq!(home.deficit(&demand).raw_value(), 0);
        unittest::expect_true!(home.is_admissible());
        unittest::expect_true!(home.is_sufficient_with_policy(&demand, LEGACY_TEST_POLICY));

        // Other CPUs are charged with what the callee will inherit, not with the departing
        // caller: an idle CPU of half the capacity cannot take it.
        let idle = candidate(&demand, 1, 0, true, ONE, 0, 0, none);
        unittest::expect_eq!(idle.required_processing_rate.raw_value(), ONE);
        unittest::expect_eq!(idle.deficit(&demand).raw_value(), 0);
        let little = candidate(&demand, 2, 1, true, ONE / 2, 0, 0, none);
        unittest::expect_eq!(little.deficit(&demand).raw_value(), ONE / 2);
        unittest::expect_true!(home.is_better_than_with_policy(
            &little,
            &demand,
            LEGACY_TEST_POLICY
        ));

        // Control: the same thread woken normally (no current thread) is a fair thread that
        // does not fit on CPU 0, whose deadline load leaves no surplus.
        let mut normal = fair_demand(ONE / 16, true);
        normal.woken_thread_last_cpu = 0;
        let busy = candidate(&normal, 0, 0, false, ONE, ONE, ONE * 15 / 16, none);
        unittest::expect_eq!(busy.deficit(&normal).raw_value(), ONE / 16);
        unittest::expect_false!(busy.is_sufficient_with_policy(&normal, LEGACY_TEST_POLICY));

        // A 1/2 caller sharing CPU 0 with another 1/2 deadline thread: once the caller leaves
        // and its half moves to the callee, CPU 0 is exactly full and the callee stays. With a
        // 5/8 deadline thread beside the caller instead, CPU 0 is short by 1/8 once the callee
        // carries the caller's half, and an idle CPU, charged with that half only, wins.
        let shared = sync_demand(ONE * 5 / 8, ONE / 2, ONE / 2, none, false);
        let full = candidate(&shared, 0, 0, false, ONE, ONE, ONE / 2, none);
        unittest::expect_eq!(full.required_processing_rate.raw_value(), ONE);
        unittest::expect_true!(full.is_sufficient_with_policy(&shared, LEGACY_TEST_POLICY));
        let crowded = candidate(&shared, 0, 0, false, ONE, ONE * 9 / 8, ONE / 2, none);
        unittest::expect_eq!(crowded.deficit(&shared).raw_value(), ONE / 8);
        unittest::expect_false!(crowded.is_sufficient_with_policy(&shared, LEGACY_TEST_POLICY));
        let idle = candidate(&shared, 1, 0, true, ONE, 0, 0, none);
        unittest::expect_eq!(idle.required_processing_rate.raw_value(), ONE / 2);
        unittest::expect_eq!(idle.deficit(&shared).raw_value(), 0);
        unittest::expect_true!(idle.is_better_than_with_policy(
            &crowded,
            &shared,
            LEGACY_TEST_POLICY
        ));
    }

    /// Verifies a deadline callee carries its deadline caller's utilization, capped at one CPU.
    #[test]
    fn test_candidate_placement_sync_deadline_callee_stays_local() {
        let none = SchedWeight::from_raw(0);
        for variable_demand_enabled in [true, false] {
            for deadline_wake_affinity in [false, true] {
                // A 5/8 deadline caller wakes a 5/8 deadline callee; CPU 0 has no other load. The
                // callee will run with both utilizations, capped at one CPU, which fits CPU 0
                // exactly once the caller leaves, so the search stops there instead of moving the
                // callee to an idle CPU. (Summing without the cap, 5/4, fit nowhere.)
                let mut demand = sync_demand(0, ONE * 5 / 8, 0, none, false);
                demand.variable_demand_enabled = variable_demand_enabled;
                demand.deadline_wake_affinity = deadline_wake_affinity;
                demand.woken_thread_utilization = SchedUtilization::from_raw(ONE * 5 / 8);
                demand.woken_thread_weight = none;
                let home = candidate(&demand, 0, 0, false, ONE, ONE * 5 / 8, 0, none);
                unittest::expect_eq!(home.required_processing_rate.raw_value(), ONE);
                unittest::expect_eq!(home.deficit(&demand).raw_value(), 0);
                unittest::expect_true!(home.is_sufficient_with_policy(&demand, LEGACY_TEST_POLICY));

                // With 1/8 of residual deadline load on CPU 0 after the 5/8 caller leaves, a 1/4
                // callee carrying the caller's 5/8 fills CPU 0 exactly and stops there: the
                // synchronous caller early exit in `is_sufficient` precedes `runs_at_once`.
                let mut shared_dl = sync_demand(0, ONE * 5 / 8, 0, none, false);
                shared_dl.variable_demand_enabled = variable_demand_enabled;
                shared_dl.deadline_wake_affinity = deadline_wake_affinity;
                shared_dl.woken_thread_utilization = SchedUtilization::from_raw(ONE / 4);
                shared_dl.woken_thread_weight = none;
                let home_shared = candidate(&shared_dl, 0, 0, false, ONE, ONE * 3 / 4, 0, none);
                unittest::expect_eq!(home_shared.deadline_utilization.raw_value(), ONE / 8);
                unittest::expect_eq!(home_shared.required_processing_rate.raw_value(), ONE);
                unittest::expect_eq!(home_shared.deficit(&shared_dl).raw_value(), 0);
                unittest::expect_true!(
                    home_shared.is_sufficient_with_policy(&shared_dl, LEGACY_TEST_POLICY)
                );

                // With another 3/8 deadline thread on CPU 0, a 3/8 caller and a 3/4 callee: the
                // callee will run at 9/8, capped to 1.0, so CPU 0 is short by 3/8 once the caller
                // leaves, while a CPU with 1/4 of deadline load is short by 1/4 and wins on the
                // smaller shortfall. Neither admits the thread outright.
                let mut tight = sync_demand(0, ONE * 3 / 8, 0, none, false);
                tight.variable_demand_enabled = variable_demand_enabled;
                tight.deadline_wake_affinity = deadline_wake_affinity;
                tight.woken_thread_utilization = SchedUtilization::from_raw(ONE * 3 / 4);
                tight.woken_thread_weight = none;
                let over = candidate(&tight, 0, 0, false, ONE, ONE * 3 / 4, 0, none);
                unittest::expect_eq!(over.deficit(&tight).raw_value(), ONE * 3 / 8);
                unittest::expect_false!(over.is_sufficient_with_policy(&tight, LEGACY_TEST_POLICY));
                let remote = candidate(&tight, 1, 0, false, ONE, ONE / 4, 0, none);
                unittest::expect_eq!(remote.required_processing_rate.raw_value(), ONE * 5 / 4);
                unittest::expect_eq!(remote.deficit(&tight).raw_value(), ONE / 4);
                unittest::expect_true!(remote.is_better_than_with_policy(
                    &over,
                    &tight,
                    LEGACY_TEST_POLICY
                ));
            }
        }
    }

    /// Verifies a busy fair caller's CPU is projected without the caller for its synchronous callee.
    #[test]
    fn test_candidate_placement_sync_fair_waker_shares_cpu() {
        let w = unit_weight();
        // A fair caller consuming 3/4 of CPU 0 wakes a callee that also needs 3/4 of a CPU.
        let demand = sync_demand(ONE * 3 / 4, 0, ONE * 3 / 4, w, true);
        let home = candidate(&demand, 0, 0, false, ONE, 0, ONE * 3 / 4, w);
        unittest::expect_eq!(home.deficit(&demand).raw_value(), 0);
        unittest::expect_eq!(home.fair_headroom.raw_value(), ONE);
        unittest::expect_true!(home.is_available);
        unittest::expect_true!(home.is_sufficient_with_policy(&demand, LEGACY_TEST_POLICY));

        // Had the caller's consumption and weight stayed in the projection, the callee would
        // have been entitled to only half of CPU 0 (deficit 1/4, not available), and an idle
        // CPU, evaluated with the same demand, would have won.
        let unadjusted_demand = sync_demand(ONE * 3 / 4, 0, 0, SchedWeight::from_raw(0), true);
        let unadjusted = candidate(&unadjusted_demand, 0, 0, false, ONE, 0, ONE * 3 / 4, w);
        unittest::expect_eq!(unadjusted.deficit(&unadjusted_demand).raw_value(), ONE / 4);
        unittest::expect_false!(unadjusted.is_available);
        unittest::expect_false!(
            unadjusted.is_sufficient_with_policy(&unadjusted_demand, LEGACY_TEST_POLICY)
        );
        let idle = candidate(&demand, 1, 0, true, ONE, 0, 0, SchedWeight::from_raw(0));
        unittest::expect_eq!(idle.deficit(&demand).raw_value(), 0);
        unittest::expect_true!(idle.is_better_than_with_policy(
            &unadjusted,
            &demand,
            LEGACY_TEST_POLICY
        ));

        // Negative: a second fair thread on CPU 0 consuming 1/2 leaves the callee only its
        // half-share, short of the 3/4 it needs, so the search moves on and the idle CPU wins.
        let shared_demand = sync_demand(ONE * 3 / 4, 0, ONE / 4, w, true);
        let w2 = SchedWeight::from_raw(2 * w.raw_value());
        let shared = candidate(&shared_demand, 0, 0, false, ONE, 0, ONE * 3 / 4, w2);
        unittest::expect_eq!(shared.deficit(&shared_demand).raw_value(), ONE / 4);
        unittest::expect_false!(
            shared.is_sufficient_with_policy(&shared_demand, LEGACY_TEST_POLICY)
        );
        let idle = candidate(&shared_demand, 1, 0, true, ONE, 0, 0, SchedWeight::from_raw(0));
        unittest::expect_true!(idle.is_better_than_with_policy(
            &shared,
            &shared_demand,
            LEGACY_TEST_POLICY
        ));
    }

    /// Verifies busy CPUs whose projected headroom differs by noise tie, so the earlier one keeps a fair thread.
    #[test]
    fn test_candidate_placement_headroom_margin() {
        let w = unit_weight();
        // A thread that runs in brief bursts: tiny estimated demand, last CPU 1.
        let demand = fair_demand(ONE / 64, true);

        // Three busy CPUs, each running one equal-weight thread whose estimate is small; none
        // is idle, all fit the thread (deficit 0) and all are available.
        let last = candidate(&demand, 1, 0, false, ONE, 0, ONE / 32, w);
        let slightly_roomier = candidate(&demand, 2, 0, false, ONE, 0, ONE / 64, w);
        let much_busier = candidate(&demand, 3, 0, false, ONE, 0, ONE / 4, w);
        for c in [&last, &slightly_roomier, &much_busier] {
            unittest::expect_eq!(c.deficit(&demand).raw_value(), 0);
            unittest::expect_true!(c.is_available);
            unittest::expect_false!(c.is_sufficient_with_policy(&demand, LEGACY_TEST_POLICY));
        }

        // Headroom differs by 1/64 of a CPU: a tie, so neither displaces the other and the
        // thread's last CPU, evaluated first, keeps it.
        unittest::expect_true!(
            slightly_roomier.fair_headroom.raw_value() > last.fair_headroom.raw_value()
        );
        unittest::expect_false!(slightly_roomier.is_better_than_with_policy(
            &last,
            &demand,
            LEGACY_TEST_POLICY
        ));
        unittest::expect_false!(last.is_better_than_with_policy(
            &slightly_roomier,
            &demand,
            LEGACY_TEST_POLICY
        ));

        // Headroom differing by more than the margin still orders candidates.
        unittest::expect_true!(last.is_better_than_with_policy(
            &much_busier,
            &demand,
            LEGACY_TEST_POLICY
        ));
        unittest::expect_false!(much_busier.is_better_than_with_policy(
            &last,
            &demand,
            LEGACY_TEST_POLICY
        ));

        // Within the margin, weight entitlement and deadline load still break the tie.
        let w2 = SchedWeight::from_raw(2 * w.raw_value());
        let crowded = candidate(&demand, 4, 0, false, ONE, 0, ONE / 64, w2);
        unittest::expect_true!(last.is_better_than_with_policy(
            &crowded,
            &demand,
            LEGACY_TEST_POLICY
        ));
        unittest::expect_false!(crowded.is_better_than_with_policy(
            &last,
            &demand,
            LEGACY_TEST_POLICY
        ));

        // With variable demand placement disabled headroom is the weight entitlement and
        // compares exactly: a CPU with a lighter runnable weight wins outright.
        let off = fair_demand(0, false);
        let off_last = candidate(&off, 1, 0, false, ONE, 0, 0, w2);
        let off_lighter = candidate(&off, 2, 0, false, ONE, 0, 0, w);
        unittest::expect_true!(off_lighter.is_better_than_with_policy(
            &off_last,
            &off,
            LEGACY_TEST_POLICY
        ));
        unittest::expect_false!(off_last.is_better_than_with_policy(
            &off_lighter,
            &off,
            LEGACY_TEST_POLICY
        ));
    }

    /// Verifies `deadline-wake-affinity` keeps a waking deadline thread on a fair-busy CPU with no deadline load.
    #[test]
    fn test_candidate_placement_deadline_wake_affinity() {
        let w = unit_weight();
        let none = SchedWeight::from_raw(0);

        let mut demand = fair_demand(0, true);
        demand.is_fair = false;
        demand.woken_thread_utilization = SchedUtilization::from_raw(ONE / 4);
        demand.woken_thread_weight = none;
        demand.woken_thread_last_cpu = 1;
        demand.deadline_wake_affinity = true;

        // Candidate A is CPU 1 busy with fair work only; candidate B is CPU 2 idle; candidate C
        // is CPU 3 busy with deadline work.
        let cand_a = candidate(&demand, 1, 0, false, ONE, 0, ONE / 2, w);
        let cand_b = candidate(&demand, 2, 0, true, ONE, 0, 0, none);
        let cand_c = candidate(&demand, 3, 0, false, ONE, ONE / 2, 0, none);

        // With `deadline-wake-affinity` enabled, A runs at once: A is sufficient and ties with
        // idle B so B does not displace it, while C is neither sufficient nor competitive with A
        // or B.
        unittest::expect_true!(cand_a.is_sufficient_with_policy(&demand, LEGACY_TEST_POLICY));
        unittest::expect_false!(cand_b.is_better_than_with_policy(
            &cand_a,
            &demand,
            LEGACY_TEST_POLICY
        ));
        unittest::expect_false!(cand_a.is_better_than_with_policy(
            &cand_b,
            &demand,
            LEGACY_TEST_POLICY
        ));
        unittest::expect_false!(cand_c.is_sufficient_with_policy(&demand, LEGACY_TEST_POLICY));
        unittest::expect_true!(cand_a.is_better_than_with_policy(
            &cand_c,
            &demand,
            LEGACY_TEST_POLICY
        ));
        unittest::expect_false!(cand_c.is_better_than_with_policy(
            &cand_a,
            &demand,
            LEGACY_TEST_POLICY
        ));
        unittest::expect_true!(cand_b.is_better_than_with_policy(
            &cand_c,
            &demand,
            LEGACY_TEST_POLICY
        ));
        unittest::expect_false!(cand_c.is_better_than_with_policy(
            &cand_b,
            &demand,
            LEGACY_TEST_POLICY
        ));

        // Candidate D is CPU 4, busy with fair work only but not the last CPU: it does not run
        // at once, so it is not sufficient and idle B displaces it.
        let cand_d = candidate(&demand, 4, 0, false, ONE, 0, ONE / 2, w);
        unittest::expect_false!(cand_d.is_sufficient_with_policy(&demand, LEGACY_TEST_POLICY));
        unittest::expect_true!(cand_b.is_better_than_with_policy(
            &cand_d,
            &demand,
            LEGACY_TEST_POLICY
        ));
        unittest::expect_false!(cand_d.is_better_than_with_policy(
            &cand_b,
            &demand,
            LEGACY_TEST_POLICY
        ));

        // Under power level control, the thread's own reservation still present on its last
        // CPU (the cache slot confirms it) is not competing deadline work: A still runs at
        // once. That holds past the reservation's finish time too: a periodic thread waking at
        // its period boundary finds its reservation unpruned until its last CPU next
        // reschedules, and `insert` withdraws it regardless. Once the slot no longer holds the
        // thread (the cache was cleared when the CPU idled), the demand is attributed to others.
        let load_a = CandidateLoad {
            processing_rate: SchedProcessingRate::from_raw(ONE),
            max_processing_rate: SchedProcessingRate::from_raw(ONE),
            deadline_utilization: SchedUtilization::from_raw(ONE / 4),
            fair_utilization: SchedUtilization::from_raw(ONE / 2),
            fair_weight_total: w,
            woken_reservation_present: true,
        };
        demand.woken_thread_reservation_cpu = 1;
        demand.woken_thread_reserved_utilization = demand.woken_thread_utilization;
        demand.woken_thread_finish_time = TEST_NOW + sched_ms(1);
        let cand_a_cached =
            CandidatePlacement::project(1, 0, false, load_a, &demand, true, TEST_NOW).0;
        unittest::expect_eq!(cand_a_cached.deadline_utilization.raw_value(), 0);
        unittest::expect_true!(
            cand_a_cached.is_sufficient_with_policy(&demand, LEGACY_TEST_POLICY)
        );
        demand.woken_thread_finish_time = TEST_NOW - sched_ms(1);
        let cand_a_expired =
            CandidatePlacement::project(1, 0, false, load_a, &demand, true, TEST_NOW).0;
        unittest::expect_eq!(cand_a_expired.deadline_utilization.raw_value(), 0);
        unittest::expect_true!(
            cand_a_expired.is_sufficient_with_policy(&demand, LEGACY_TEST_POLICY)
        );
        demand.woken_thread_finish_time = TEST_NOW + sched_ms(1);
        let load_a_cleared = CandidateLoad { woken_reservation_present: false, ..load_a };
        let cand_a_cleared =
            CandidatePlacement::project(1, 0, false, load_a_cleared, &demand, true, TEST_NOW).0;
        unittest::expect_eq!(cand_a_cleared.deadline_utilization.raw_value(), ONE / 4);
        unittest::expect_false!(
            cand_a_cleared.is_sufficient_with_policy(&demand, LEGACY_TEST_POLICY)
        );
        demand.woken_thread_finish_time = SchedTime::from_raw(0);
        demand.woken_thread_reservation_cpu = NO_RESERVATION_CPU;
        demand.woken_thread_reserved_utilization = SchedUtilization::from_raw(0);

        // With `deadline-wake-affinity` disabled, A is not sufficient and idle B displaces it.
        demand.deadline_wake_affinity = false;
        let cand_a_off = candidate(&demand, 1, 0, false, ONE, 0, ONE / 2, w);
        let cand_b_off = candidate(&demand, 2, 0, true, ONE, 0, 0, none);
        unittest::expect_false!(cand_a_off.is_sufficient_with_policy(&demand, LEGACY_TEST_POLICY));
        unittest::expect_true!(cand_b_off.is_sufficient_with_policy(&demand, LEGACY_TEST_POLICY));
        unittest::expect_true!(cand_b_off.is_better_than_with_policy(
            &cand_a_off,
            &demand,
            LEGACY_TEST_POLICY
        ));
        unittest::expect_false!(cand_a_off.is_better_than_with_policy(
            &cand_b_off,
            &demand,
            LEGACY_TEST_POLICY
        ));
    }

    /// Verifies deadline admission ignores compressible fair load while power and tie-breaks retain it.
    #[test]
    fn test_candidate_placement_deadline_admission_ignores_fair_load() {
        let w = unit_weight();
        let none = SchedWeight::from_raw(0);

        let mut demand = fair_demand(0, true);
        demand.is_fair = false;
        demand.woken_thread_utilization = SchedUtilization::from_raw(ONE * 3 / 8);
        demand.woken_thread_weight = none;
        demand.woken_thread_last_cpu = 0;
        demand.deadline_wake_affinity = false;

        // CPU 0 has 1/4 deadline + 3/4 fair load: constant demand admits the 3/8 deadline thread
        // (`5/8 <= 1`), while `required_processing_rate` retains the fair load (`11/8`) for power.
        let cpu0 = candidate(&demand, 0, 0, false, ONE, ONE / 4, ONE * 3 / 4, w);
        unittest::expect_eq!(cpu0.deficit(&demand).raw_value(), 0);
        unittest::expect_true!(cpu0.is_admissible());
        unittest::expect_eq!(cpu0.deadline_required_processing_rate.raw_value(), ONE * 5 / 8);
        unittest::expect_eq!(cpu0.required_processing_rate.raw_value(), ONE * 11 / 8);
        unittest::expect_eq!(cpu0.fair_utilization.raw_value(), ONE * 3 / 4);

        // CPU 1 with equal deadline load (1/4) and lighter fair load (1/4) beats CPU 0 on
        // `fair_utilization`; an idle CPU 2 beats both on `!runs_at_once`/`!is_idle` (whether
        // empty or carrying equal cached deadline and fair utilization).
        let cpu1 = candidate(&demand, 1, 0, false, ONE, ONE / 4, ONE / 4, w);
        let cpu2 = candidate(&demand, 2, 0, true, ONE, 0, 0, none);
        let cpu2_cached_idle = candidate(&demand, 2, 0, true, ONE, ONE / 4, ONE / 4, w);
        unittest::expect_true!(cpu1.is_better_than_with_policy(&cpu0, &demand, LEGACY_TEST_POLICY));
        unittest::expect_false!(cpu0.is_better_than_with_policy(
            &cpu1,
            &demand,
            LEGACY_TEST_POLICY
        ));
        unittest::expect_true!(cpu2.is_better_than_with_policy(&cpu1, &demand, LEGACY_TEST_POLICY));
        unittest::expect_true!(cpu2.is_better_than_with_policy(&cpu0, &demand, LEGACY_TEST_POLICY));
        unittest::expect_true!(cpu2_cached_idle.is_better_than_with_policy(
            &cpu1,
            &demand,
            LEGACY_TEST_POLICY
        ));
        unittest::expect_true!(cpu2_cached_idle.is_better_than_with_policy(
            &cpu0,
            &demand,
            LEGACY_TEST_POLICY
        ));

        // Negative control: constant demand exceeding `max_processing_rate` still reports a
        // capacity shortfall (`3/4 + 3/8 - 1 = 1/8`).
        let over_dl = candidate(&demand, 3, 0, false, ONE, ONE * 3 / 4, 0, none);
        unittest::expect_false!(over_dl.is_admissible());
        unittest::expect_eq!(over_dl.deficit(&demand).raw_value(), ONE / 8);

        // With `deadline_wake_affinity` also enabled, `fair_utilization` still orders busy CPUs
        // that have competing deadline load (`!runs_at_once`), while a fair-busy last CPU with no
        // deadline load (`runs_at_once`) continues to tie with an idle CPU.
        demand.deadline_wake_affinity = true;
        unittest::expect_true!(cpu1.is_better_than_with_policy(&cpu0, &demand, LEGACY_TEST_POLICY));
        let last_fair_only = candidate(&demand, 0, 0, false, ONE, 0, ONE / 2, w);
        unittest::expect_false!(cpu2.is_better_than_with_policy(
            &last_fair_only,
            &demand,
            LEGACY_TEST_POLICY
        ));
        unittest::expect_false!(last_fair_only.is_better_than_with_policy(
            &cpu2,
            &demand,
            LEGACY_TEST_POLICY
        ));

        // With `variable_demand_enabled == false`, `fair_utilization` is zero and
        // `required_processing_rate` equals `deadline_required_processing_rate`, identical to
        // option-off placement.
        demand.deadline_wake_affinity = false;
        demand.variable_demand_enabled = false;
        let cpu0_off = candidate(&demand, 0, 0, false, ONE, ONE / 4, ONE * 3 / 4, w);
        let cpu1_off = candidate(&demand, 1, 0, false, ONE, ONE / 4, ONE / 4, w);
        unittest::expect_eq!(cpu0_off.deficit(&demand).raw_value(), 0);
        unittest::expect_true!(cpu0_off.is_admissible());
        unittest::expect_eq!(cpu0_off.deadline_required_processing_rate.raw_value(), ONE * 5 / 8);
        unittest::expect_eq!(cpu0_off.required_processing_rate.raw_value(), ONE * 5 / 8);
        unittest::expect_eq!(cpu0_off.fair_utilization.raw_value(), 0);
        unittest::expect_false!(cpu1_off.is_better_than_with_policy(
            &cpu0_off,
            &demand,
            LEGACY_TEST_POLICY
        ));
        unittest::expect_false!(cpu0_off.is_better_than_with_policy(
            &cpu1_off,
            &demand,
            LEGACY_TEST_POLICY
        ));

        // Synchronous deadline-caller -> fair-callee: CPU 0 carries a background fair thread
        // (`fair = 3/4`, weight `w`), the caller's own `U = 1/4`, and a co-resident `1/4`
        // deadline thread (`load.deadline_utilization = 1/2`, so post-`candidate_load`
        // `cpu_deadline_utilization` is `1/4`). The callee is placed as the `1/4` deadline
        // thread it inherits, without variable demand. Before this change the shortfall was
        // `ONE/4 + ONE*3/4 + ONE/4 - ONE = ONE/4`; now the callee fits on constant demand
        // (`1/4 + 1/4 <= 1`, `deficit == 0`) and stops on CPU 0 (`is_sufficient`), while
        // `required_processing_rate` retains the fair load (`5/4`) for power.
        let sync = sync_demand(ONE / 4, ONE / 4, 0, none, false);
        let sync_home = candidate(&sync, 0, 0, false, ONE, ONE / 2, ONE * 3 / 4, w);
        unittest::expect_eq!(sync_home.deadline_required_processing_rate.raw_value(), ONE / 2);
        unittest::expect_eq!(sync_home.required_processing_rate.raw_value(), ONE * 5 / 4);
        unittest::expect_eq!(sync_home.deficit(&sync).raw_value(), 0);
        unittest::expect_true!(sync_home.is_admissible());
        unittest::expect_true!(sync_home.is_sufficient_with_policy(&sync, LEGACY_TEST_POLICY));

        // Likewise when the `1/4` caller is the only deadline thread on CPU 0
        // (`cpu_deadline_utilization == 0` once it leaves) and wakes a fair callee alongside
        // the `3/4` background fair thread: the callee carries the caller's `1/4` and nothing
        // else (pre-change shortfall `0 + ONE*3/4 + ONE/2 - ONE = ONE/4` with its `1/2`
        // estimate counted).
        let sync_alone = sync_demand(ONE / 2, ONE / 4, 0, none, false);
        let sync_alone_home = candidate(&sync_alone, 0, 0, false, ONE, ONE / 4, ONE * 3 / 4, w);
        unittest::expect_eq!(
            sync_alone_home.deadline_required_processing_rate.raw_value(),
            ONE / 4
        );
        unittest::expect_eq!(sync_alone_home.required_processing_rate.raw_value(), ONE);
        unittest::expect_eq!(sync_alone_home.deficit(&sync_alone).raw_value(), 0);
        unittest::expect_true!(sync_alone_home.is_admissible());
        unittest::expect_true!(
            sync_alone_home.is_sufficient_with_policy(&sync_alone, LEGACY_TEST_POLICY)
        );
    }

    /// A present reservation on the last CPU costs the same required-rate delta as an idle sibling.
    #[test]
    fn test_candidate_placement_reservation_symmetric_delta() {
        let none = SchedWeight::from_raw(0);
        let mut demand = fair_demand(0, true);
        demand.is_fair = false;
        demand.woken_thread_utilization = SchedUtilization::from_raw(ONE / 4);
        demand.woken_thread_weight = none;
        demand.woken_thread_last_cpu = 1;
        demand.woken_thread_reservation_cpu = 1;
        demand.woken_thread_reservation_slot = 3;
        demand.woken_thread_reserved_utilization = SchedUtilization::from_raw(ONE / 4);
        demand.woken_thread_finish_time = TEST_NOW + sched_ms(1);

        // CPU 1 (last CPU) exports the thread's own 1/4 as its only deadline load and holds its
        // reservation; CPU 2 is an idle sibling.
        let last = CandidateLoad {
            processing_rate: SchedProcessingRate::from_raw(ONE),
            max_processing_rate: SchedProcessingRate::from_raw(ONE),
            deadline_utilization: SchedUtilization::from_raw(ONE / 4),
            fair_utilization: SchedUtilization::from_raw(0),
            fair_weight_total: none,
            woken_reservation_present: true,
        };
        let sibling = CandidateLoad {
            deadline_utilization: SchedUtilization::from_raw(0),
            woken_reservation_present: false,
            ..last
        };
        let (c_last, before_last) =
            CandidatePlacement::project(1, 0, false, last, &demand, true, TEST_NOW);
        let (c_sib, before_sib) =
            CandidatePlacement::project(2, 0, true, sibling, &demand, true, TEST_NOW);
        // Same baseline (the reservation is the thread's own), same requirement after placing
        // it, so the same delta: the last CPU is not favored on energy for already holding
        // the demand.
        unittest::expect_eq!(before_last.raw_value(), 0);
        unittest::expect_eq!(before_sib.raw_value(), 0);
        unittest::expect_eq!(c_last.required_processing_rate.raw_value(), ONE / 4);
        unittest::expect_eq!(c_sib.required_processing_rate.raw_value(), ONE / 4);
        unittest::expect_eq!(c_last.deadline_utilization.raw_value(), 0);
        unittest::expect_eq!(c_sib.deadline_utilization.raw_value(), 0);

        // Without the reservation present (cleared when CPU 1 idled), CPU 1's exported load
        // belongs to someone else: the thread adds its demand on top.
        let last_cleared = CandidateLoad { woken_reservation_present: false, ..last };
        let (c_cleared, before_cleared) =
            CandidatePlacement::project(1, 0, false, last_cleared, &demand, true, TEST_NOW);
        unittest::expect_eq!(before_cleared.raw_value(), ONE / 4);
        unittest::expect_eq!(c_cleared.required_processing_rate.raw_value(), ONE / 2);
        unittest::expect_eq!(c_cleared.deadline_utilization.raw_value(), ONE / 4);

        // A reservation recorded on another CPU is never attributed to CPU 1.
        demand.woken_thread_reservation_cpu = 5;
        let (c_other, _) = CandidatePlacement::project(1, 0, false, last, &demand, true, TEST_NOW);
        unittest::expect_eq!(c_other.deadline_utilization.raw_value(), ONE / 4);
        demand.woken_thread_reservation_cpu = 1;

        // The amount taken out of the last CPU is what was reserved, not the thread's current
        // utilization. The thread blocked at 1/4 beside 1/2 of other deadline work and
        // inherited a waiter while blocked, waking at 3/4: CPU 1 still carries the 1/4
        // reservation, so its competing load is 1/2 and the thread needs 1/2 + 3/4 there, which
        // does not fit, instead of the 0 + 3/4 that subtracting its current utilization would
        // claim. Losing a boost while blocked (reserved 3/4, waking at 1/4) likewise leaves the
        // other work at 1/2 rather than counting the thread's own stale 1/2 against it.
        demand.woken_thread_utilization = SchedUtilization::from_raw(ONE * 3 / 4);
        let shared = CandidateLoad {
            deadline_utilization: SchedUtilization::from_raw(ONE * 3 / 4),
            woken_reservation_present: true,
            ..last
        };
        let (c_grown, before_grown) =
            CandidatePlacement::project(1, 0, false, shared, &demand, true, TEST_NOW);
        unittest::expect_eq!(before_grown.raw_value(), ONE / 2);
        unittest::expect_eq!(c_grown.deadline_utilization.raw_value(), ONE / 2);
        unittest::expect_eq!(c_grown.required_processing_rate.raw_value(), ONE * 5 / 4);
        unittest::expect_false!(c_grown.is_admissible());
        demand.woken_thread_utilization = SchedUtilization::from_raw(ONE / 4);
        demand.woken_thread_reserved_utilization = SchedUtilization::from_raw(ONE * 3 / 4);
        let shrunk = CandidateLoad {
            deadline_utilization: SchedUtilization::from_raw(ONE * 5 / 4),
            woken_reservation_present: true,
            ..last
        };
        let (c_shrunk, before_shrunk) =
            CandidatePlacement::project(1, 0, false, shrunk, &demand, true, TEST_NOW);
        unittest::expect_eq!(before_shrunk.raw_value(), ONE / 2);
        unittest::expect_eq!(c_shrunk.deadline_utilization.raw_value(), ONE / 2);
        unittest::expect_eq!(c_shrunk.required_processing_rate.raw_value(), ONE * 3 / 4);
        unittest::expect_true!(c_shrunk.is_admissible());
    }

    /// `add_with_slot` reports the slot taken, and `None` when a full cache drops the entry.
    #[test]
    fn test_bandwidth_reservation_cache_add_with_slot() {
        let mut cache = BandwidthReservationCache::<2>::new();
        let (u, s0) =
            cache.add_with_slot(1, SchedTime::from_raw(100), SchedUtilization::from_raw(10));
        unittest::expect_eq!(u.raw_value(), 0);
        unittest::expect_eq!(s0.unwrap_or(9), 0);
        let (_, s1) =
            cache.add_with_slot(2, SchedTime::from_raw(200), SchedUtilization::from_raw(20));
        unittest::expect_eq!(s1.unwrap_or(9), 1);
        // Updating an existing tid keeps its slot.
        let (_, s0b) =
            cache.add_with_slot(1, SchedTime::from_raw(150), SchedUtilization::from_raw(10));
        unittest::expect_eq!(s0b.unwrap_or(9), 0);
        // Full: a later finish time than every entry is dropped (its own utilization returned).
        let (u3, s3) =
            cache.add_with_slot(3, SchedTime::from_raw(300), SchedUtilization::from_raw(5));
        unittest::expect_eq!(u3.raw_value(), 5);
        unittest::expect_true!(s3.is_none());
        // Full: an earlier finish time evicts the latest-expiring entry (tid 2 in slot 1).
        let (u4, s4) =
            cache.add_with_slot(4, SchedTime::from_raw(50), SchedUtilization::from_raw(7));
        unittest::expect_eq!(u4.raw_value(), 20);
        unittest::expect_eq!(s4.unwrap_or(9), 1);
        unittest::expect_eq!(cache.entries[1].tid, 4);
    }

    /// Verifies `should_steal_fair` same-cluster, cross-cluster, crowding, and migration-floor rules.
    #[test]
    fn test_should_steal_fair() {
        let w = unit_weight();
        let w2 = SchedWeight::from_raw(2 * w.raw_value());
        let little = ONE * 202 / 1000;
        let mid_a = ONE * 824 / 1023;
        let mid_b = ONE * 825 / 1023;
        let big = ONE;
        // `source_fair` is the consumption of the source's *other* fair threads.
        let steal = |demand: i64,
                     same_cluster: bool,
                     stealer_max: i64,
                     stealer_dl: i64,
                     source_max: i64,
                     source_dl: i64,
                     source_fair: i64,
                     source_w: SchedWeight| {
            should_steal_fair(
                SchedUtilization::from_raw(demand),
                w,
                same_cluster,
                SchedProcessingRate::from_raw(stealer_max),
                SchedUtilization::from_raw(stealer_dl),
                SchedProcessingRate::from_raw(source_max),
                SchedUtilization::from_raw(source_dl),
                SchedUtilization::from_raw(source_fair),
                source_w,
            )
        };

        // Same-cluster steal succeeds whenever the thread fits on the stealer.
        unittest::expect_true!(steal(ONE / 2, true, mid_a, 0, mid_a, 0, mid_a, w2));

        // Idle little core does NOT steal a lone fair thread momentarily preempted by a deadline
        // thread on a mid core, whether variable demand is disabled or enabled for a light thread.
        unittest::expect_false!(steal(0, false, little, 0, mid_a, ONE / 4, 0, w));
        unittest::expect_false!(steal(ONE / 10, false, little, 0, mid_a, ONE / 4, ONE / 10, w));

        // An idle little core does NOT steal a CPU-bound thread off a mid core that a much
        // heavier fair thread is momentarily running on: the heavier thread consumes little of
        // the period (0.02), so the thread is still entitled to nearly the whole mid core there
        // even though its weight share is only a sixth. The reverse, an idle mid core taking it
        // off a little core, is allowed.
        let w6 = SchedWeight::from_raw(6 * w.raw_value());
        unittest::expect_false!(steal(0, false, little, 0, mid_a, 0, ONE / 50, w6));
        unittest::expect_true!(steal(0, false, mid_a, 0, little, 0, ONE / 50, w6));

        // Idle mid core DOES steal a fair thread off a big core when the other thread there
        // consumes the core (crowded), whether or not the thread's own demand is known; it does
        // not when the other thread consumes nothing (the thread has the big core to itself).
        unittest::expect_true!(steal(0, false, mid_a, 0, big, 0, big, w2));
        unittest::expect_true!(steal(ONE / 2, false, mid_a, 0, big, 0, big, w2));
        unittest::expect_false!(steal(0, false, mid_a, 0, big, 0, 0, w2));

        // Five equal CPU-bound threads time-sharing a big core each get a fifth of it; with the
        // demand flags off (demand 0, others' consumption 0.8), an idle mid core steals one, an
        // idle little core (0.202, within the margin of 0.2) does not.
        let w5 = SchedWeight::from_raw(5 * w.raw_value());
        unittest::expect_true!(steal(0, false, mid_a, 0, big, 0, ONE * 8 / 10, w5));
        unittest::expect_false!(steal(0, false, little, 0, big, 0, ONE * 8 / 10, w5));

        // Idle mid core rescues a fair thread queued behind a deadline thread on a little core.
        unittest::expect_true!(steal(0, false, mid_a, 0, little, ONE / 8, 0, w));

        // Near-equal mid clusters (824/1023 vs 825/1023, differing by < PLACEMENT_DEFICIT_MARGIN)
        // can steal a stacked saturating thread from each other.
        unittest::expect_true!(steal(mid_b, false, mid_a, 0, mid_b, 0, mid_b, w2));

        // A thread carrying the demand-migration floor out of a little or mid cluster is rejected
        // by that smaller cluster.
        let little_migrated = ThreadDemand::migration_placement_utilization(
            SchedUtilization::from_raw(little),
            SchedProcessingRate::from_raw(little),
        );
        unittest::expect_false!(steal(
            little_migrated.raw_value(),
            false,
            little,
            0,
            big,
            0,
            big,
            w2
        ));
        let mid_migrated = ThreadDemand::migration_placement_utilization(
            SchedUtilization::from_raw(mid_b),
            SchedProcessingRate::from_raw(mid_b),
        );
        unittest::expect_false!(steal(mid_migrated.raw_value(), false, mid_a, 0, big, 0, big, w2));
    }

    /// Minimal `PiNodeState` for exercising the PI join arithmetic without threads.
    struct TestPiNode {
        ep: EffectiveProfile,
        start_time: SchedTime,
        finish_time: SchedTime,
        time_slice_ns: SchedDuration,
        time_slice_used_ns: SchedDuration,
    }

    impl PiNodeState for TestPiNode {
        const IS_THREAD: bool = false;
        fn effective_profile(&self) -> EffectiveProfile {
            self.ep
        }
        fn start_time(&self) -> SchedTime {
            self.start_time
        }
        fn set_start_time(&mut self, val: SchedTime) {
            self.start_time = val;
        }
        fn finish_time(&self) -> SchedTime {
            self.finish_time
        }
        fn set_finish_time(&mut self, val: SchedTime) {
            self.finish_time = val;
        }
        fn time_slice_ns(&self) -> SchedDuration {
            self.time_slice_ns
        }
        fn set_time_slice_ns(&mut self, val: SchedDuration) {
            self.time_slice_ns = val;
        }
        fn time_slice_used_ns(&self) -> SchedDuration {
            self.time_slice_used_ns
        }
        fn set_time_slice_used_ns(&mut self, val: SchedDuration) {
            self.time_slice_used_ns = val;
        }
    }

    /// Builds a deadline effective profile with the given capacity and relative deadline.
    fn deadline_ep(capacity_ns: SchedDuration, deadline_ns: SchedDuration) -> EffectiveProfile {
        let mut ep = EffectiveProfile::new(&BaseProfile::new_fair(0));
        ep.set_deadline(
            SchedDeadlineParams {
                capacity_ns,
                deadline_ns,
                utilization: SchedUtilization::from(capacity_ns / deadline_ns),
            },
            false,
        );
        ep
    }

    /// Builds a deadline node with `remaining_ns` of its capacity left and the given finish time.
    fn deadline_node(
        ep: EffectiveProfile,
        remaining_ns: SchedDuration,
        finish_time: SchedTime,
    ) -> TestPiNode {
        let params = ep.deadline();
        TestPiNode {
            ep,
            start_time: finish_time - params.deadline_ns,
            finish_time,
            time_slice_ns: params.capacity_ns,
            time_slice_used_ns: params.capacity_ns - remaining_ns,
        }
    }

    /// Joins `upstream` to `target`, whose combined effective profile is `target_new_ep`, at time
    /// zero and returns the target's remaining time slice. Fixed point utilization products are
    /// within a few ns of exact, so callers compare with `near`.
    fn join_remaining(
        upstream: &TestPiNode,
        target: &mut TestPiNode,
        target_new_ep: &EffectiveProfile,
        preserve_target_slice: bool,
    ) -> i64 {
        let target_old_ep = target.ep;
        join_deadline_pi_nodes(
            upstream,
            target,
            &target_old_ep,
            target_new_ep,
            SchedTime::from_raw(0),
            preserve_target_slice,
        );
        target.remaining_time_slice_ns().raw_value()
    }

    fn near(actual: i64, expected: i64) -> bool {
        (actual - expected).abs() <= 1_000
    }

    fn t_ms(ms: i64) -> SchedTime {
        SchedTime::from_raw(sched_ms(ms).raw_value())
    }

    /// Verifies that the deadline PI join preserves lag when the target is not in debt.
    #[test]
    fn test_pi_join_lag_equation() {
        // Target: 20 ms per 100 ms (0.2) with 10 ms left and 50 ms until its deadline.
        // Upstream: 1 ms per 10 ms (0.1) with 1 ms left and 5 ms until its deadline.
        // Combined: 0.3 over the 10 ms minimum deadline, i.e. 3 ms capacity.
        let upstream = deadline_node(deadline_ep(sched_ms(1), sched_ms(10)), sched_ms(1), t_ms(5));
        let combined_ep = deadline_ep(sched_ms(3), sched_ms(10));

        // Lag equation: 10 + 1 + 0.2 * (5 - 50) + 0.1 * (5 - 5) = 2 ms, positive, so the join
        // conserves lag with or without preservation... except that the target's own 10 ms exceeds
        // it. Without preservation the result is exactly the lag equation.
        let mut target =
            deadline_node(deadline_ep(sched_ms(20), sched_ms(100)), sched_ms(10), t_ms(50));
        let remaining = join_remaining(&upstream, &mut target, &combined_ep, false);
        unittest::expect_true!(near(remaining, sched_ms(2).raw_value()));
        unittest::expect_eq!(target.finish_time.raw_value(), sched_ms(5).raw_value());
        unittest::expect_eq!(target.start_time.raw_value(), -sched_ms(5).raw_value());
        unittest::expect_eq!(target.time_slice_ns.raw_value(), sched_ms(3).raw_value());

        // With preservation the target keeps its 10 ms, bounded by the 3 ms combined capacity:
        // 1 ms of positive lag is injected relative to the lag equation.
        let mut target =
            deadline_node(deadline_ep(sched_ms(20), sched_ms(100)), sched_ms(10), t_ms(50));
        let remaining = join_remaining(&upstream, &mut target, &combined_ep, true);
        unittest::expect_eq!(remaining, sched_ms(3).raw_value());

        // When the target's own remaining slice does not exceed the lag equation result, the
        // preservation floor has no effect: same finish times, 1 ms + 1 ms = 2 ms either way.
        for preserve in [false, true] {
            let mut target =
                deadline_node(deadline_ep(sched_ms(20), sched_ms(100)), sched_ms(1), t_ms(5));
            let remaining = join_remaining(&upstream, &mut target, &combined_ep, preserve);
            unittest::expect_eq!(remaining, sched_ms(2).raw_value());
        }
    }

    /// Verifies that a deadline PI target in debt keeps its remaining slice only when preserved.
    #[test]
    fn test_pi_join_target_in_debt() {
        // Target: 0.2 with only 2 ms of 20 ms left and 50 ms until its deadline. Relative to the
        // upstream's 5 ms window the lag equation yields 2 + 1 + 0.2 * (5 - 50) = -6 ms.
        let upstream = deadline_node(deadline_ep(sched_ms(1), sched_ms(10)), sched_ms(1), t_ms(5));
        let combined_ep = deadline_ep(sched_ms(3), sched_ms(10));

        // Without preservation the slice is clamped to zero: the target is exhausted on the spot
        // and its next activation starts at the upstream's deadline.
        let mut target =
            deadline_node(deadline_ep(sched_ms(20), sched_ms(100)), sched_ms(2), t_ms(50));
        let remaining = join_remaining(&upstream, &mut target, &combined_ep, false);
        unittest::expect_eq!(remaining, 0);
        unittest::expect_eq!(target.time_slice_used_ns.raw_value(), sched_ms(3).raw_value());

        // With preservation the target keeps its 2 ms (less than both the 5 ms window and the
        // 3 ms capacity) and remains eligible.
        let mut target =
            deadline_node(deadline_ep(sched_ms(20), sched_ms(100)), sched_ms(2), t_ms(50));
        let remaining = join_remaining(&upstream, &mut target, &combined_ep, true);
        unittest::expect_eq!(remaining, sched_ms(2).raw_value());
        unittest::expect_eq!(target.time_slice_used_ns.raw_value(), sched_ms(1).raw_value());
        unittest::expect_eq!(target.finish_time.raw_value(), sched_ms(5).raw_value());
    }

    const FS_MS: i64 = 1_000_000;

    /// Verifies that fair starvation options in milliseconds saturate instead of wrapping.
    #[test]
    fn test_fair_starvation_ms_to_ns() {
        use super::fair_starvation_ms_to_ns as to_ns;
        unittest::expect_eq!(to_ns(0), 0);
        unittest::expect_eq!(to_ns(2000), 2000 * FS_MS);
        unittest::expect_eq!(to_ns(u64::MAX), i64::MAX);
        unittest::expect_eq!(to_ns(1u64 << 63), i64::MAX);
        unittest::expect_eq!(to_ns(i64::MAX as u64), i64::MAX);
    }

    /// Verifies when the fair starvation clock starts, stops and reports.
    #[test]
    fn test_fair_starvation_clock_and_poll() {
        use super::{FairStarvationCpuState, FairStarvationEpisode};
        let threshold = 100 * FS_MS;
        let state = FairStarvationCpuState::new();

        // Nothing is reported while nothing is starving.
        state.update_clock(10 * FS_MS, false);
        unittest::expect_true!(state.poll(500 * FS_MS, threshold, 0, true, None).is_none());

        // The clock starts when a deadline thread is selected with fair threads queued, and
        // later selections of deadline threads do not restart it.
        state.update_clock(1000 * FS_MS, true);
        state.update_clock(1040 * FS_MS, true);
        unittest::expect_true!(state.poll(1099 * FS_MS, threshold, 0, true, None).is_none());
        unittest::expect_true!(
            state.poll(1100 * FS_MS, threshold, 0, true, None)
                == Some(FairStarvationEpisode {
                    starved_ns: 100 * FS_MS,
                    culprit_tid: 0,
                    relief_armed: false
                })
        );

        // The same episode is not reported again until ten thresholds after the report.
        unittest::expect_true!(state.poll(1200 * FS_MS, threshold, 0, true, None).is_none());
        unittest::expect_true!(state.poll(2099 * FS_MS, threshold, 0, true, None).is_none());
        unittest::expect_true!(
            state.poll(2100 * FS_MS, threshold, 0, true, None).map(|e| e.starved_ns)
                == Some(1100 * FS_MS)
        );

        // Selecting a fair thread, or finding none queued, ends the episode. A new episode is
        // reported after one threshold.
        state.update_clock(2200 * FS_MS, false);
        unittest::expect_true!(state.poll(5000 * FS_MS, threshold, 0, true, None).is_none());
        state.update_clock(6000 * FS_MS, true);
        unittest::expect_true!(
            state.poll(6100 * FS_MS, threshold, 0, true, None).map(|e| e.starved_ns)
                == Some(100 * FS_MS)
        );
    }

    /// Verifies that no episode is reported once the queued fair threads are gone.
    #[test]
    fn test_fair_starvation_poll_after_steal() {
        use super::FairStarvationCpuState;
        let threshold = 100 * FS_MS;
        let state = FairStarvationCpuState::new();

        // The clock is running, and another CPU takes the fair threads without this CPU
        // rescheduling. The poll does not report, does not arm relief, and stops the clock.
        state.update_clock(1000 * FS_MS, true);
        unittest::expect_true!(
            state
                .poll(1500 * FS_MS, threshold, 50 * FS_MS, false, Some((7, 500 * FS_MS)))
                .is_none()
        );
        unittest::expect_eq!(state.relief_owed(1500 * FS_MS, 20 * FS_MS, 5), 0);
        // Fair threads being queued again later does not revive the old episode.
        unittest::expect_true!(state.poll(1600 * FS_MS, threshold, 0, true, None).is_none());
    }

    /// Verifies the choice of the thread reported for a fair starvation episode.
    #[test]
    fn test_fair_starvation_culprit() {
        use super::FairStarvationCpuState;
        let threshold = 100 * FS_MS;
        let window = 20 * FS_MS;
        let culprit = |state: &FairStarvationCpuState, now_ms: i64, running| {
            state.poll(now_ms * FS_MS, threshold, 0, true, running).map(|e| e.culprit_tid)
        };

        // A thread that ran for more than half of the episode is chosen, whatever the order.
        let state = FairStarvationCpuState::new();
        state.update_clock(1000 * FS_MS, true);
        state.account(1010 * FS_MS, 1, true, 10 * FS_MS, window);
        state.account(1070 * FS_MS, 2, true, 60 * FS_MS, window);
        state.account(1100 * FS_MS, 3, true, 30 * FS_MS, window);
        unittest::expect_true!(culprit(&state, 1100, None) == Some(2));

        // When no thread ran for more than half of the episode, none is chosen, although the
        // vote has a leader.
        let state = FairStarvationCpuState::new();
        state.update_clock(1000 * FS_MS, true);
        state.account(1040 * FS_MS, 1, true, 40 * FS_MS, window);
        state.account(1070 * FS_MS, 2, true, 30 * FS_MS, window);
        state.account(1100 * FS_MS, 3, true, 30 * FS_MS, window);
        unittest::expect_eq!(state.culprit_tid.load(), 3);
        unittest::expect_true!(culprit(&state, 1100, None) == Some(0));

        // Three threads that take turns: the leader changes, and none is chosen.
        let state = FairStarvationCpuState::new();
        state.update_clock(1000 * FS_MS, true);
        for i in 0..10 {
            let end = (1010 + i * 10) * FS_MS;
            state.account(end, 1 + (i as u64 % 3), true, 10 * FS_MS, window);
        }
        unittest::expect_true!(culprit(&state, 1100, None) == Some(0));

        // Time that deadline threads ran before the episode is not counted, including the first
        // part of a run that the episode started in.
        let state = FairStarvationCpuState::new();
        state.account(900 * FS_MS, 1, true, 500 * FS_MS, window);
        state.update_clock(1000 * FS_MS, true);
        state.account(1100 * FS_MS, 2, true, 100 * FS_MS, window);
        unittest::expect_true!(culprit(&state, 1100, None) == Some(2));
        let state = FairStarvationCpuState::new();
        state.update_clock(1000 * FS_MS, true);
        state.account(1040 * FS_MS, 1, true, 500 * FS_MS, window);
        unittest::expect_eq!(state.culprit_run_ns.load(), 40 * FS_MS);
        state.account(1100 * FS_MS, 2, true, 60 * FS_MS, window);
        unittest::expect_true!(culprit(&state, 1100, None) == Some(2));

        // A thread that has kept the CPU without a reschedule since it was selected has not been
        // accounted. It is still chosen over one that ran briefly before it.
        let state = FairStarvationCpuState::new();
        state.update_clock(1000 * FS_MS, true);
        state.account(1005 * FS_MS, 1, true, 5 * FS_MS, window);
        unittest::expect_true!(culprit(&state, 1100, Some((2, 95 * FS_MS))) == Some(2));
        // Counting the running thread at the poll does not change the stored vote: once it is
        // accounted, it is counted once.
        unittest::expect_eq!(state.culprit_tid.load(), 1);
        state.account(1100 * FS_MS, 2, true, 95 * FS_MS, window);
        unittest::expect_eq!(state.culprit_tid.load(), 2);
        unittest::expect_eq!(state.culprit_run_ns.load(), 95 * FS_MS);

        // A running thread's unaccounted time is counted only as far as the episode goes back.
        let state = FairStarvationCpuState::new();
        state.update_clock(1000 * FS_MS, true);
        state.account(1060 * FS_MS, 1, true, 60 * FS_MS, window);
        unittest::expect_true!(culprit(&state, 1100, Some((2, 40 * FS_MS))) == Some(1));
        let state = FairStarvationCpuState::new();
        state.update_clock(1000 * FS_MS, true);
        state.account(1045 * FS_MS, 1, true, 45 * FS_MS, window);
        unittest::expect_true!(culprit(&state, 1100, Some((2, 5000 * FS_MS))) == Some(2));

        // The time the leader ran before it took the lead is not known, so a thread that did
        // run for more than half of the episode can go unnamed. It is never the other way round.
        let state = FairStarvationCpuState::new();
        state.update_clock(1000 * FS_MS, true);
        state.account(1030 * FS_MS, 1, true, 30 * FS_MS, window);
        state.account(1070 * FS_MS, 2, true, 40 * FS_MS, window);
        state.account(1100 * FS_MS, 1, true, 30 * FS_MS, window);
        unittest::expect_true!(culprit(&state, 1100, None) == Some(0));
    }

    /// Verifies that nothing is reported during relief and that detection starts over after it.
    #[test]
    fn test_fair_starvation_no_report_during_relief() {
        use super::FairStarvationCpuState;
        let threshold = 100 * FS_MS;
        let relief = 1000 * FS_MS;
        let state = FairStarvationCpuState::new();

        state.update_clock(1000 * FS_MS, true);
        let episode = state.poll(1100 * FS_MS, threshold, relief, true, None);
        unittest::expect_true!(episode.map(|e| e.relief_armed) == Some(true));

        // Fair threads take their share at the start of a 500 ms window, and then wait for more
        // than the threshold within it. That is not reported, and does not extend the relief.
        state.update_clock(1100 * FS_MS, false);
        state.update_clock(1125 * FS_MS, true);
        unittest::expect_false!(state.expire_relief(1300 * FS_MS));
        unittest::expect_true!(state.poll(1300 * FS_MS, threshold, relief, true, None).is_none());
        unittest::expect_eq!(state.relief_window_end(1300 * FS_MS, 500 * FS_MS), 1600 * FS_MS);
        state.update_clock(1600 * FS_MS, false);
        state.update_clock(1625 * FS_MS, true);
        state.account(2000 * FS_MS, 1, true, 375 * FS_MS, 500 * FS_MS);
        unittest::expect_false!(state.expire_relief(2099 * FS_MS));
        unittest::expect_true!(state.poll(2099 * FS_MS, threshold, relief, true, None).is_none());

        // When relief ends, fair threads that are waiting count as starved from then on, and
        // the vote starts over. The next report needs a full threshold after that.
        unittest::expect_true!(state.expire_relief(2150 * FS_MS));
        unittest::expect_eq!(state.starved_since.load(), 2100 * FS_MS);
        unittest::expect_eq!(state.culprit_tid.load(), 0);
        unittest::expect_true!(state.poll(2199 * FS_MS, threshold, relief, true, None).is_none());
        let episode = state.poll(2200 * FS_MS, threshold, relief, true, None);
        unittest::expect_true!(episode.map(|e| e.starved_ns) == Some(100 * FS_MS));

        // Relief that ends while nothing is waiting does not start the clock.
        let state = FairStarvationCpuState::new();
        state.update_clock(1000 * FS_MS, true);
        let _ = state.poll(1100 * FS_MS, threshold, relief, true, None);
        state.update_clock(1100 * FS_MS, false);
        unittest::expect_true!(state.expire_relief(2100 * FS_MS));
        unittest::expect_eq!(state.starved_since.load(), 0);
    }

    /// Verifies the fair starvation relief windows, quota and expiry.
    #[test]
    fn test_fair_starvation_relief_windows() {
        use super::FairStarvationCpuState;
        let threshold = 100 * FS_MS;
        let window = 20 * FS_MS;
        let quota = FS_MS; // 5% of 20 ms.
        let state = FairStarvationCpuState::new();

        // Relief is not armed until a report is made.
        unittest::expect_eq!(state.relief_owed(900 * FS_MS, window, 5), 0);
        unittest::expect_eq!(state.relief_window_end(900 * FS_MS, window), i64::MAX);
        state.update_clock(1000 * FS_MS, true);
        unittest::expect_eq!(state.relief_owed(1050 * FS_MS, window, 5), 0);
        let episode = state.poll(1100 * FS_MS, threshold, 100 * FS_MS, true, None);
        unittest::expect_true!(episode.map(|e| e.relief_armed) == Some(true));

        // The first window starts at the report. Fair threads are owed the quota, and a deadline
        // thread is preempted at the end of the window.
        unittest::expect_eq!(state.relief_owed(1100 * FS_MS, window, 5), quota);
        unittest::expect_eq!(state.relief_window_end(1100 * FS_MS, window), 1120 * FS_MS);

        // Fair runtime uses up the quota for the window; deadline runtime does not.
        state.account(1100 * FS_MS + 400_000, 9, false, 400_000, window);
        unittest::expect_eq!(state.relief_owed(1101 * FS_MS, window, 5), quota - 400_000);
        state.account(1105 * FS_MS, 1, true, 4 * FS_MS, window);
        unittest::expect_eq!(state.relief_owed(1105 * FS_MS, window, 5), quota - 400_000);
        state.account(1106 * FS_MS, 9, false, FS_MS, window);
        unittest::expect_eq!(state.relief_owed(1106 * FS_MS, window, 5), 0);
        unittest::expect_eq!(state.relief_window_end(1106 * FS_MS, window), 1120 * FS_MS);

        // Windows advance on fixed boundaries from the report, even when the CPU does not
        // reschedule for several of them: at 1175 the window is 1160 to 1180, not 1175 to 1195.
        unittest::expect_eq!(state.relief_owed(1175 * FS_MS, window, 5), quota);
        unittest::expect_eq!(state.relief_window_end(1175 * FS_MS, window), 1180 * FS_MS);

        // A fair thread that runs across a window boundary uses the new window's quota for the
        // part that falls in it, so that time is not given a second time in the new window.
        state.account(1180 * FS_MS + 300_000, 9, false, 800_000, window);
        unittest::expect_eq!(state.relief_owed(1180 * FS_MS + 300_000, window, 5), quota - 300_000);

        // The last window is cut short by the end of the cool-down, which ends relief.
        unittest::expect_eq!(state.relief_window_end(1185 * FS_MS, window), 1200 * FS_MS);
        unittest::expect_false!(state.expire_relief(1199 * FS_MS));
        unittest::expect_true!(state.expire_relief(1200 * FS_MS));
        unittest::expect_false!(state.expire_relief(1201 * FS_MS));
        unittest::expect_eq!(state.relief_owed(1201 * FS_MS, window, 5), 0);
        unittest::expect_eq!(state.relief_window_end(1201 * FS_MS, window), i64::MAX);

        // What is owed is limited to what is left of the cool-down, so that a fair thread
        // selected just before the end does not hold deadline threads back after it. Here the
        // cool-down ends at 1200.
        let state = FairStarvationCpuState::new();
        state.update_clock(1000 * FS_MS, true);
        let _ = state.poll(1100 * FS_MS, threshold, 100 * FS_MS, true, None);
        unittest::expect_eq!(state.relief_owed(1199 * FS_MS, window, 5), quota);
        unittest::expect_eq!(state.relief_owed(1199 * FS_MS + 600_000, window, 5), 400_000);
        unittest::expect_eq!(state.relief_owed(1200 * FS_MS, window, 5), 0);
        // The same when the window is longer than the cool-down.
        unittest::expect_eq!(state.relief_owed(1150 * FS_MS, 1000 * FS_MS, 5), 50 * FS_MS);
        unittest::expect_eq!(state.relief_owed(1170 * FS_MS, 1000 * FS_MS, 5), 30 * FS_MS);

        // A shorter window gives the same share in smaller pieces.
        let state = FairStarvationCpuState::new();
        state.update_clock(1000 * FS_MS, true);
        let _ = state.poll(1100 * FS_MS, threshold, 100 * FS_MS, true, None);
        unittest::expect_eq!(state.relief_owed(1100 * FS_MS, 4 * FS_MS, 5), 200_000);
        unittest::expect_eq!(state.relief_window_end(1100 * FS_MS, 4 * FS_MS), 1104 * FS_MS);
    }

    /// Verifies claiming and freeing the buffers of a fair starvation dump pool.
    #[test]
    fn test_fair_starvation_dump_pool() {
        use super::{FAIR_STARVATION_DUMP_SLOTS, FairStarvationDumpPool};
        static POOL: FairStarvationDumpPool = FairStarvationDumpPool::new();

        // Every slot can be claimed once, and then no more.
        let mut first = POOL.claim();
        let mut second = POOL.claim();
        let third = POOL.claim();
        let fourth = POOL.claim();
        unittest::expect_eq!(FAIR_STARVATION_DUMP_SLOTS, 4);
        unittest::expect_true!(
            first.is_some() && second.is_some() && third.is_some() && fourth.is_some()
        );
        unittest::expect_true!(POOL.claim().is_none());

        // Each claim has its own dump.
        if let (Some(first), Some(second)) = (&mut first, &mut second) {
            first.queued_total = 11;
            second.queued_total = 22;
            unittest::expect_eq!(first.queued_total, 11);
            unittest::expect_eq!(second.queued_total, 22);
        }

        // Dropping a claim frees its slot, and a new claim finds the dump empty.
        drop(first);
        let again = POOL.claim();
        unittest::expect_true!(again.as_ref().map(|dump| dump.queued_total) == Some(0));
        unittest::expect_true!(POOL.claim().is_none());
        // The other claims are not affected.
        unittest::expect_true!(second.as_ref().map(|dump| dump.queued_total) == Some(22));

        // Once everything is dropped, every slot is free again.
        drop(again);
        drop(second);
        drop(third);
        drop(fourth);
        let all = [POOL.claim(), POOL.claim(), POOL.claim(), POOL.claim()];
        unittest::expect_true!(all.iter().all(|claim| claim.is_some()));
        unittest::expect_true!(POOL.claim().is_none());
    }

    /// Verifies that the fair starvation threshold is at least the heartbeat period.
    #[test]
    fn test_effective_fair_starvation_threshold() {
        use super::effective_fair_starvation_threshold_ms as effective;
        // Disabled when either the threshold or the heartbeat is disabled.
        unittest::expect_eq!(effective(0, 1000), 0);
        unittest::expect_eq!(effective(2000, 0), 0);
        // A threshold at or above the heartbeat period is used as is.
        unittest::expect_eq!(effective(1000, 1000), 1000);
        unittest::expect_eq!(effective(2000, 1000), 2000);
        // A shorter threshold is raised to the heartbeat period.
        unittest::expect_eq!(effective(100, 1000), 1000);
        unittest::expect_eq!(effective(1, 100), 100);
    }

    /// Builds a fair effective profile with the given priority.
    fn fair_ep(priority: i32) -> EffectiveProfile {
        EffectiveProfile::new(&BaseProfile::new_fair(priority))
    }

    /// Builds a fair node with the given activation window and slice.
    fn fair_node(
        ep: EffectiveProfile,
        start_time: SchedTime,
        finish_time: SchedTime,
        time_slice_ns: SchedDuration,
        time_slice_used_ns: SchedDuration,
    ) -> TestPiNode {
        TestPiNode { ep, start_time, finish_time, time_slice_ns, time_slice_used_ns }
    }

    /// A context at `now_ms` with a 20 ms fair period, distinguishable from the default period.
    fn ctx_ms(now_ms: i64, in_transition: bool) -> PiTargetContext {
        PiTargetContext { mono_now: t_ms(now_ms), fair_period: sched_ms(20), in_transition }
    }

    /// Checks that `$node` holds the fair activation `reset_pi_fair_activation` starts for `$ctx`.
    macro_rules! expect_reset_fair_activation {
        ($node:expr, $ctx:expr) => {{
            let (node, ctx): (&TestPiNode, PiTargetContext) = (&$node, $ctx);
            unittest::expect_eq!(node.start_time.raw_value(), ctx.mono_now.raw_value());
            unittest::expect_eq!(
                node.finish_time.raw_value(),
                (ctx.mono_now + ctx.fair_period).raw_value()
            );
            unittest::expect_eq!(
                node.time_slice_ns.raw_value(),
                K_MINIMUM_FAIR_CAPACITY.raw_value()
            );
            unittest::expect_eq!(node.time_slice_used_ns.raw_value(), 0);
        }};
    }

    /// A deadline target splitting to fair starts a new fair activation with the scheduler's period.
    #[test]
    fn test_pi_split_deadline_to_fair_resets_activation() {
        // The target inherited the waiter's 2 ms / 10 ms job, ran 0.5 ms of it, and the waiter
        // now leaves at 3 ms into the window.
        let ep = deadline_ep(sched_ms(2), sched_ms(10));
        let mut waiter = deadline_node(ep, sched_ms(2), t_ms(10));
        let mut target = deadline_node(ep, sched_us(1500), t_ms(10));
        let ctx = ctx_ms(3, false);
        split_node_from_pi_graph_impl(&mut waiter, &mut target, &ep, &fair_ep(16), || ctx);
        if pi_target_eligibility_enabled() {
            expect_reset_fair_activation!(target, ctx);
        } else {
            // Without the option the deadline activation is merely expired.
            unittest::expect_eq!(target.start_time.raw_value(), 0);
            unittest::expect_eq!(target.finish_time.raw_value(), t_ms(10).raw_value());
            unittest::expect_eq!(target.remaining_time_slice_ns().raw_value(), 0);
        }
        // Either way the waiter is charged the 0.5 ms the target consumed.
        unittest::expect_eq!(waiter.time_slice_used_ns.raw_value(), sched_us(500).raw_value());
    }

    /// A deadline target whose base profile becomes fair starts a new fair activation.
    #[test]
    fn test_pi_base_profile_deadline_to_fair_resets_activation() {
        let ep = deadline_ep(sched_ms(2), sched_ms(10));
        let mut target = deadline_node(ep, sched_us(1500), t_ms(10));
        let ctx = ctx_ms(3, false);
        update_base_profile_changed_dynamic_params(&mut target, &ep, &fair_ep(16), || ctx);
        if pi_target_eligibility_enabled() {
            expect_reset_fair_activation!(target, ctx);
        } else {
            unittest::expect_eq!(target.start_time.raw_value(), 0);
            unittest::expect_eq!(target.finish_time.raw_value(), t_ms(10).raw_value());
            unittest::expect_eq!(target.time_slice_used_ns.raw_value(), sched_us(500).raw_value());
        }
    }

    /// A fair target gaining weight while ineligible starts a new activation unless in transition.
    #[test]
    fn test_pi_join_fair_gaining_weight_resets_future_activation() {
        let old_ep = fair_ep(16);
        let new_ep = fair_ep(20);
        unittest::expect_true!(new_ep.weight > old_ep.weight);
        let upstream = fair_node(fair_ep(20), t_ms(0), t_ms(10), sched_ms(5), sched_ms(1));
        let fresh = || fair_node(old_ep, t_ms(10), t_ms(20), sched_ms(5), sched_ms(5));

        // Start time in the future (exhausted previous activation): reset to now.
        let mut target = fresh();
        let ctx = ctx_ms(3, false);
        join_node_to_pi_graph_impl(&upstream, &mut target, &old_ep, &new_ep, || ctx);
        if pi_target_eligibility_enabled() {
            expect_reset_fair_activation!(target, ctx);
        } else {
            unittest::expect_eq!(target.start_time.raw_value(), t_ms(10).raw_value());
        }

        // The same thread between dequeue and run keeps its (variable time) activation.
        let mut target = fresh();
        join_node_to_pi_graph_impl(&upstream, &mut target, &old_ep, &new_ep, || ctx_ms(3, true));
        unittest::expect_eq!(target.start_time.raw_value(), t_ms(10).raw_value());
        unittest::expect_eq!(target.finish_time.raw_value(), t_ms(20).raw_value());

        // An eligible target (start time not in the future) is left alone.
        let mut target = fresh();
        join_node_to_pi_graph_impl(&upstream, &mut target, &old_ep, &new_ep, || ctx_ms(12, false));
        unittest::expect_eq!(target.start_time.raw_value(), t_ms(10).raw_value());

        // Losing weight never resets.
        let mut target = fair_node(new_ep, t_ms(10), t_ms(20), sched_ms(5), sched_ms(5));
        join_node_to_pi_graph_impl(&upstream, &mut target, &new_ep, &old_ep, || ctx_ms(3, false));
        unittest::expect_eq!(target.start_time.raw_value(), t_ms(10).raw_value());
    }

    /// Verifies that the composed deadline PI slice never exceeds the window or the capacity.
    #[test]
    fn test_pi_join_slice_bounds() {
        // Two fresh nodes whose utilizations sum past the per-thread maximum: 0.8 + 0.6 is capped
        // to 1.0 over 10 ms, and both have 9 ms until the same deadline.
        let upstream = deadline_node(deadline_ep(sched_ms(6), sched_ms(10)), sched_ms(6), t_ms(9));
        let combined_ep = deadline_ep(sched_ms(10), sched_ms(10));
        unittest::expect_eq!(
            combined_ep.deadline().utilization.raw_value(),
            K_THREAD_UTILIZATION_MAX.raw_value()
        );

        // The lag equation yields 8 + 6 = 14 ms; the 9 ms window bounds it in both modes.
        for preserve in [false, true] {
            let mut target =
                deadline_node(deadline_ep(sched_ms(8), sched_ms(10)), sched_ms(8), t_ms(9));
            let remaining = join_remaining(&upstream, &mut target, &combined_ep, preserve);
            unittest::expect_eq!(remaining, sched_ms(9).raw_value());
            unittest::expect_eq!(target.time_slice_ns.raw_value(), sched_ms(10).raw_value());
            unittest::expect_eq!(target.time_slice_used_ns.raw_value(), sched_ms(1).raw_value());
        }

        // A preserved slice is bounded by the combined capacity, not only by the window: a 0.5
        // target with 20 ms of 40 ms left and 70 ms to go, joined by a 0.1 upstream with 9 ms to
        // go, is in debt (20 + 1 + 0.5 * (9 - 70) < 0) and keeps min(20, 9, 6) = 6 ms.
        let upstream = deadline_node(deadline_ep(sched_ms(1), sched_ms(10)), sched_ms(1), t_ms(9));
        let combined_ep = deadline_ep(sched_ms(6), sched_ms(10));
        let mut target =
            deadline_node(deadline_ep(sched_ms(40), sched_ms(80)), sched_ms(20), t_ms(70));
        let remaining = join_remaining(&upstream, &mut target, &combined_ep, true);
        unittest::expect_eq!(remaining, sched_ms(6).raw_value());

        // An expired upstream deadline (finish time before now) leaves no window: the
        // composed finish time is the expired one and the slice is bounded to zero in both
        // modes, so the target renews at its next activation.
        let expired = deadline_node(deadline_ep(sched_ms(2), sched_ms(10)), sched_ms(2), t_ms(-1));
        let combined_ep = deadline_ep(sched_ms(10), sched_ms(10));
        for preserve in [false, true] {
            let mut target =
                deadline_node(deadline_ep(sched_ms(8), sched_ms(10)), sched_ms(8), t_ms(9));
            let remaining = join_remaining(&expired, &mut target, &combined_ep, preserve);
            unittest::expect_eq!(remaining, 0);
            unittest::expect_eq!(target.finish_time.raw_value(), t_ms(-1).raw_value());
        }
    }

    /// Verifies same-rate coefficient updates mark processing rate updates pending.
    #[test]
    fn test_power_level_control_pending_coefficient_update() {
        let one = SchedProcessingRate::from_raw(1 << 31);
        let half = SchedProcessingRate::from_raw(1 << 30);
        let zero = SchedProcessingRate::from_raw(0);
        let mut state = PowerLevelControlState {
            processing_rate: one,
            processing_rate_reciprocal: one,
            updated_processing_rate: one,
            default_processing_rate: one,
            max_processing_rate: one,
            processing_rate_limit_min: zero,
            processing_rate_limit_max: one,
            active_power_coefficient_nw: 0,
            idle_power_nw: 0,
            pending_update_request: PowerLevelUpdateRequest::default(),
            has_pending_update_request: false,
            has_pending_power_coefficient_update: false,
        };

        unittest::expect_false!(state.is_processing_rate_update_pending());

        // Same processing rate with a pending coefficient update still triggers re-latching.
        state.has_pending_power_coefficient_update = true;
        unittest::expect_true!(state.is_processing_rate_update_pending());

        // Clearing the coefficient flag with a distinct updated rate also triggers an update.
        state.has_pending_power_coefficient_update = false;
        state.updated_processing_rate = half;
        unittest::expect_true!(state.is_processing_rate_update_pending());
    }
}
