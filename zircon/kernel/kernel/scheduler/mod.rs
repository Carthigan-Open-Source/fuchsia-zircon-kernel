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
    AtomicCpuMask, CPU_MASK_ALL, INVALID_CPU, SMP_MAX_CPUS, cpu_mask_t as CpuMask,
    cpu_num_t as CpuNum, cpu_num_to_mask, remove_cpu_from_mask,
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
    ControlInterface, IdlePowerModel, IdlePowerState, PowerDomainSet, PowerLevelUpdateRequest,
    PowerState,
};
use crate::{flow_id, ktrace};
use core::fmt::Write;
use core::mem::MaybeUninit;
use core::pin::Pin;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicU16, Ordering};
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

// The rest of this module lives in the files below. They were split out of this file
// without changing the code in them. Each is re-exported whole here, and each starts with
// `use super::*;`, so that the module keeps the single namespace it had as one file and
// paths used elsewhere in the kernel still resolve.
mod pi;
mod placement;
mod profile;
pub use pi::*;
pub use placement::*;
pub use profile::*;

// Some of the moved code names sibling modules of the scheduler through `super::`. In a
// child file `super` is this module, so this import keeps those paths resolving without
// a change to the moved code.
use super::{mp, thread};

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
/// Matches C++ `SchedUtilization{kMinimumFairCapacity} / kDefaultFairPeriod` (truncated).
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
}

impl CpuIdleState {
    const ACTIVE_RAW: u16 = 0;

    #[inline]
    const fn to_raw(self) -> u16 {
        match self {
            Self::Active => Self::ACTIVE_RAW,
            Self::Idle(index) => (index as u16) + 1,
        }
    }

    #[inline]
    const fn from_raw(raw: u16) -> Self {
        match raw {
            Self::ACTIVE_RAW => Self::Active,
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
    }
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

/// Snapshots published per-CPU hardware idle states once for the CPUs in `idle_mask`, treating
/// `calling_cpu` as [`CpuIdleState::Active`]: on architectures where `enter_idle_state()`
/// transiently unmasks interrupts before returning to `IdlePowerThread` (such as x86 `sti; mwait`
/// / `sti; hlt`), a waking ISR on `calling_cpu` runs `find_target_cpu` while `calling_cpu`'s slot
/// still holds `Idle(_)`.
#[inline]
fn snapshot_cpu_idle_states(
    idle_mask: CpuMask,
    calling_cpu: CpuNum,
) -> [CpuIdleState; SMP_MAX_CPUS] {
    let mut states = [CpuIdleState::Active; SMP_MAX_CPUS];
    let mut mask = if (calling_cpu as usize) < SMP_MAX_CPUS {
        idle_mask & !cpu_num_to_mask(calling_cpu)
    } else {
        idle_mask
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
}

impl Drop for ScopedCpuIdleState {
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

/// Returns true if fair threads that saturate a CPU's capacity are periodically re-placed
/// on CPUs with a higher maximum processing rate. Requires variable demand placement.
#[inline]
pub fn variable_demand_migration_enabled() -> bool {
    variable_demand_placement_enabled()
        && boot_options::BootOptions::get().scheduler_variable_demand_migration
}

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
    /// - `cpp_scheduler_init` leaves `rust_state_.fair_affine_transform` and
    ///   `rust_tail_.power_state` as zero-initialized `OpaqueStorage`; the caller must explicitly
    ///   write `Affine::default()` into `state.fair_affine_transform` and `PowerState::new()` into
    ///   `tail.power_state` before forming any `&Scheduler` reference or accessing either field.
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

// Affine layout assertions (matches C++ `OpaqueStorage<24, 8> fair_affine_transform`).
zr::static_assert!(core::mem::size_of::<Affine>() == 24);
zr::static_assert!(core::mem::align_of::<Affine>() == 8);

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
        // - `rust_state_.fair_affine_transform` and `rust_tail_.power_state` are `OpaqueStorage`
        //   in C++, so we explicitly write `Affine::default()` (whose slope is 1.0, not 0) and
        //   `PowerState::new()` (without assuming `Option<u8>::None` is all-zero bytes) before
        //   returning `Ok(())`.
        // - `(&raw mut (*slot).state).cast::<RustSchedulerState>()` and
        //   `(&raw mut (*slot).tail).cast::<RustSchedulerTail>()` preserve write provenance and
        //   are valid because `UnsafeCell` and `ManuallyDrop` are `#[repr(transparent)]`,
        //   avoiding forming any Rust reference to `state` or `tail` before they are initialized.
        unsafe {
            pin_init::pin_init_from_closure(move |slot: *mut Self| {
                cpp_scheduler_init(slot.cast());
                let state_ptr = (&raw mut (*slot).state).cast::<RustSchedulerState>();
                (&raw mut (*state_ptr).fair_affine_transform).write(Affine::default());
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
