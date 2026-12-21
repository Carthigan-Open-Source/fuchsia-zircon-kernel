// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::power::lookup_power_cost;
use super::profile::{
    AffinityType, NO_RESERVATION_CPU, QueueDisposition, SchedDiscipline, SchedulerState,
};
use super::run_queue::{DequeueResult, RunQueue, find_earliest_eligible_thread, pin_run_queue};
use super::{
    COUNTER_FAIR_TIMELINE_SNAP_COUNT, COUNTER_FAIR_TIMELINE_SNAP_TIME,
    COUNTER_FIND_TARGET_CPU_RETRIES, COUNTER_UPDATE_IN_TRANSITION, CpuIdleState,
    K_DEFAULT_FAIR_PERIOD, K_RECIPROCAL_DEFAULT_FAIR_PERIOD, K_THREAD_UTILIZATION_MAX,
    LOCAL_KTRACE_LEVEL, Placement, QueueLockGuard, SCHEDULER_QUEUE_TRACING_ENABLED, SchedDuration,
    SchedProcessingRate, SchedTime, SchedUtilization, SchedWeight, Scheduler, UnblockType,
    deadline_wake_affinity_enabled, fair_placement_affinity, peek_active_mask,
    peek_deep_suspend_mask, peek_idle_mask, sched_ms, sched_us, scheduler_get,
    snapshot_cpu_idle_states, thread_blocking_wait_queue, thread_get_lock, thread_name,
    variable_demand_migration_enabled, variable_demand_placement_enabled,
    variable_demand_reservation_enabled, wait_queue_get_lock,
};
use crate::counters::define_kcounter;
use crate::kconcurrent::{
    Action, AllowFinalized, ChainLockTransaction, IRQ_SAVE_OPTION, RecordBackoff,
    TransactionResult, clt_tag, single_chain_lock_guard,
};
use crate::kernel::percpu::PerCpu;
use crate::kernel::scheduler_state::ThreadStateKind as ThreadState;
use crate::kernel::thread::{MigrateStage, SaveStateList, Thread};
use crate::kernel::types::{
    INVALID_CPU, SMP_MAX_CPUS, cpu_mask_t as CpuMask, cpu_num_t as CpuNum, cpu_num_to_mask,
    remove_cpu_from_mask,
};
use crate::kernel::{mp, thread};
use crate::ktrace;
use crate::power_management::{IdlePowerModel, IdlePowerState, PowerDomainSet};
use ffl::FastFixed;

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

#[inline]
fn counter_wakeup_add(is_sync: bool, is_local: bool) {
    match (is_sync, is_local) {
        (false, true) => COUNTER_WAKEUP_NORMAL_LOCAL.add(1),
        (false, false) => COUNTER_WAKEUP_NORMAL_MIGRATED.add(1),
        (true, true) => COUNTER_WAKEUP_SYNCHRONOUS_LOCAL.add(1),
        (true, false) => COUNTER_WAKEUP_SYNCHRONOUS_MIGRATED.add(1),
    }
}

/// Demand assumed for a fair thread whose demand is not yet known when deciding whether a busy
/// candidate's projected headroom makes it available under the `headroom` placement policy:
/// a tenth of a CPU (0.1 in Q31).
pub(super) const PLACEMENT_UNKNOWN_DEMAND_FLOOR: SchedUtilization =
    SchedUtilization::from_raw(214_748_365);

/// Under the `queue-time` placement policy, a candidate whose estimated queue time (the scaled
/// sum of the expected runtimes of its runnable fair threads) is at or below this value is
/// unloaded enough to stop the search: it approximates the cost of an intra-cluster migration
/// for a thread with warm caches on its last CPU.
pub(super) const INTRA_CLUSTER_THRESHOLD: SchedDuration = sched_us(25);

/// Hardware idle exit latency at or below which an idle CPU counts as waking at once (e.g. WFI),
/// allowing early search termination under `cluster`/`idle`/`headroom` and deadline `runs_at_once`.
/// Set to 25 us so zero- or few-microsecond clock-gated/WFI states qualify while per-core
/// power-gated states (typically ~100-400 us on reference energy models) do not; kept independent
/// of `INTRA_CLUSTER_THRESHOLD` so wake latency and cache-refill cost can be tuned separately.
pub(super) const SHALLOW_IDLE_EXIT_LATENCY_THRESHOLD: SchedDuration = sched_us(25);

/// Under the `queue-time` placement policy, a fair thread crosses clusters (in placement and in
/// work stealing) only when the CPU it would otherwise stay on has more than this much estimated
/// queue time: a few times the cost of refilling a core's private caches on current
/// heterogeneous SoCs. The 2 ms this once was let a thread woken in a small cluster wait most of
/// a frame before an idle larger core would take it.
pub(super) const INTER_CLUSTER_THRESHOLD: SchedDuration = sched_us(250);

/// Estimated queue time of a CPU: its exported fair utilization (the runtime estimates of its
/// runnable fair threads over the default fair period) turned back into wall time at the CPU's
/// current processing rate. Lock-free: both inputs are exported shadows.
pub(super) fn queue_time_from_load(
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

impl Scheduler {
    /// Returns true if the thread owning `state` needs to be migrated from this
    /// CPU to another.
    ///
    /// # Safety
    /// The caller must ensure that:
    /// - `state` is the `SchedulerState` of a valid, initialized `Thread`.
    /// - An active `ChainLockTransaction` holds that thread's lock
    ///   (`TA_REQ(chainlock_transaction_token, thread->get_lock())`).
    #[inline]
    pub(super) unsafe fn needs_migration_local(&self, state: *const SchedulerState) -> bool {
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
        needs_migration_for_cpu(state, active_mask, current_cpu_mask, peek_deep_suspend_mask)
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
    pub(super) unsafe fn should_migrate_for_demand(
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
            if (*state).state != ThreadState::Ready
                || !SchedulerState::profile_ref(state).effective_profile().is_fair()
            {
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
        let mut candidates = unsafe {
            effective_cpu_mask_avoiding_deep_suspend(
                &*state,
                peek_active_mask(),
                peek_deep_suspend_mask(),
            )
        } & !cpu_num_to_mask(this_cpu);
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
}

/// Margin by which a candidate's projected deficit must improve on the current target's for
/// the difference to count, as a fraction of one CPU (2^-7, about 0.8%). Keeps CPU selection
/// from reacting to noise in the demand estimates, and from leaving a cluster for a negligible
/// gain. Must exceed the truncation error of `K_RECIPROCAL_DEFAULT_FAIR_PERIOD` (about 0.35%)
/// and be smaller than `DEMAND_MIGRATION_EPSILON`, so that a thread marked for demand-driven
/// migration shows a real deficit on CPUs of the class it is leaving.
pub(super) const PLACEMENT_DEFICIT_MARGIN: SchedUtilization = SchedUtilization::from_raw(1 << 24);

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
pub(super) fn projected_fair_share(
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
pub(super) fn should_steal_fair(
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
pub(super) struct ThreadDemand {
    /// Constant (declared) bandwidth demand of the woken thread. Zero for fair threads.
    pub(super) woken_thread_utilization: SchedUtilization,
    /// Constant (declared) bandwidth demand of the current thread, for synchronous wakeups:
    /// its contribution to its own CPU's deadline utilization, which `candidate_load` removes
    /// from that CPU because the current thread is about to block. Zero for a fair current
    /// thread and for normal wakeups.
    pub(super) current_thread_utilization: SchedUtilization,
    /// Constant bandwidth demand the woken thread is about to inherit, for a synchronous wakeup
    /// by a deadline current thread: a channel call's caller blocks on its callee as soon as it
    /// has woken it, and the callee then runs with the caller's deadline utilization added to
    /// its own (capped at one CPU in `get_effective_utilization`). This follows the callee to
    /// whichever CPU it is placed on, including the caller's own CPU after `candidate_load`
    /// has removed the caller from it. Zero for a fair current thread and for normal wakeups.
    pub(super) inherited_utilization: SchedUtilization,
    /// Variable (estimated) bandwidth demand of the woken thread. Zero for deadline threads,
    /// for a fair thread placed as the deadline thread it is about to become (see `is_fair`),
    /// and when variable demand placement is disabled.
    pub(super) woken_thread_variable_utilization: SchedUtilization,
    /// The current thread's contribution to its own CPU's variable (fair) utilization, for
    /// synchronous wakeups, removed from that CPU by `candidate_load`. A CPU's variable
    /// utilization totals the runtime estimates of all its threads, so this is set for a
    /// deadline current thread as well. Zero for normal wakeups and when variable demand
    /// placement is disabled.
    pub(super) current_thread_variable_utilization: SchedUtilization,
    /// Weight of the woken thread if fair, used to project its share of a candidate's surplus
    /// capacity against the fair threads already runnable there. Zero for deadline threads.
    pub(super) woken_thread_weight: SchedWeight,
    /// Weight of the current thread if fair, for synchronous wakeups. Zero for a deadline
    /// current thread and for normal wakeups. See `candidate_load`.
    pub(super) current_thread_weight: SchedWeight,
    pub(super) woken_thread_finish_time: SchedTime,
    pub(super) woken_thread_last_cpu: CpuNum,
    /// The woken thread's tid, used with `woken_thread_reservation_slot`'s exported tid to tell
    /// whether its deadline reservation is still present on `woken_thread_reservation_cpu`.
    pub(super) woken_thread_tid: u64,
    /// CPU holding the woken thread's deadline bandwidth reservation
    /// (`SchedulerState::deadline_reservation_cpu`), or `NO_RESERVATION_CPU`; set only for a
    /// thread that is still deadline scheduled.
    pub(super) woken_thread_reservation_cpu: u8,
    /// Cache slot of that reservation (`SchedulerState::deadline_reservation_slot`).
    pub(super) woken_thread_reservation_slot: u8,
    /// Utilization held by that reservation (`SchedulerState::deadline_reservation_utilization`):
    /// what the last CPU's exported deadline utilization still includes for this thread and
    /// what `insert` will withdraw, which can differ from `woken_thread_utilization` if the
    /// thread's profile changed while it was blocked.
    pub(super) woken_thread_reserved_utilization: SchedUtilization,
    /// Logical cluster of `woken_thread_last_cpu`, or `usize::MAX` if it has none.
    pub(super) woken_thread_last_cluster: usize,
    pub(super) current_thread_cpu: CpuNum,
    /// True if the thread is placed as a fair thread. For a synchronous wakeup this also
    /// requires the current thread to be fair: a synchronous wakeup is a channel call, whose
    /// callee inherits the caller's profile as soon as the caller blocks on it, so a fair
    /// callee of a deadline caller is placed as the deadline thread it is about to become.
    pub(super) is_fair: bool,
    /// Whether variable demand participates in this placement. Latched once per placement
    /// from the boot option so that every candidate is evaluated consistently.
    pub(super) variable_demand_enabled: bool,
    /// Whether a waking deadline thread treats a CPU with no other deadline utilization as
    /// running it immediately, on par with an idle CPU. Latched once per placement from the
    /// boot option so that every candidate is evaluated consistently.
    pub(super) deadline_wake_affinity: bool,
    /// The fair placement affinity policy, latched once per placement (see
    /// `fair_placement_affinity`).
    pub(super) fair_placement_affinity: boot_options::FairPlacementAffinity,
    /// The CPU to start the search from instead of the last CPU, if any: the target a pending
    /// demand-driven migration was aiming for.
    pub(super) preferred_cpu: CpuNum,
    /// Time until which the woken thread's variable demand may still be reserved on its last
    /// CPU, or `SchedTime::min()` if it cannot be. See `variable_demand_reservation_enabled`.
    /// Latched whenever reservations are enabled, whether or not variable demand placement is.
    pub(super) woken_thread_variable_reserved_until: SchedTime,
    /// The variable demand `Scheduler::remove` reserved for the woken thread on its last CPU,
    /// or zero. Valid with `woken_thread_variable_reserved_until`; unlike
    /// `woken_thread_variable_utilization` it does not depend on variable demand placement.
    pub(super) woken_thread_variable_reservation: SchedUtilization,
}

impl ThreadDemand {
    /// Returns the variable bandwidth demand a fair thread with the given expected
    /// runtime is estimated to place on a CPU, or zero if variable demand placement is
    /// disabled. The estimate is bounded so that a single thread never claims more than
    /// the full capacity of a CPU.
    pub(super) fn variable_utilization(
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
    pub(super) fn migration_placement_utilization(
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
        let woken_ep = woken_state.effective_profile();
        // A reservation is only consulted for a thread that is still deadline scheduled; a
        // thread that became fair while blocked has its record cleared on insertion anyway.
        let woken_thread_reservation_cpu = if woken_ep.is_deadline() {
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
        let woken_thread_weight =
            if woken_ep.is_fair() { woken_ep.weight } else { SchedWeight::from_raw(0) };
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
                && woken_ep.is_fair()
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
        let (woken_utilization, woken_variable_utilization) = if woken_ep.is_deadline() {
            (woken_ep.deadline().utilization, SchedUtilization::from_raw(0))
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
                is_fair: woken_ep.is_fair(),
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
        let current_thread = thread::current_get();
        // SAFETY: The current CPU's scheduler is initialized.
        let scheduler = unsafe { scheduler_get(crate::arch_rs::curr_cpu_num()) };

        // Briefly acquire the queue lock for the current scheduler, where the
        // current thread is running, to allow read-only access to the relevant
        // scheduler state.
        // SAFETY: `scheduler` is valid, interrupts are disabled, and `queue_lock_`
        // is not already held. Holding `queue_lock_` excludes all writers of `current_thread`'s
        // `profile` (`current_thread` is running on `scheduler`), so `profile_ref` soundly borrows
        // only `profile`, while other `SchedulerState` fields are projected via raw pointer because
        // `current_thread`'s lock is not held here.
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
            let current_ep = SchedulerState::profile_ref(current_state_ptr).effective_profile();
            debug_assert_eq!((*current_state_ptr).curr_cpu, (*scheduler).this_cpu());

            let curr_discipline = current_ep.discipline();
            // The current thread's runtime estimate is part of its CPU's variable utilization
            // whatever its discipline (see `fair_demand`), so it is latched for both so that
            // `candidate_load` can remove it.
            let variable_util = Self::variable_utilization(
                (*current_state_ptr).expected_runtime_ns,
                variable_demand_enabled,
            );
            let util = if curr_discipline == SchedDiscipline::Deadline {
                current_ep.deadline().utilization
            } else {
                SchedUtilization::from_raw(0)
            };
            let weight = current_ep.weight_or(SchedWeight::from_raw(0));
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
            is_fair: woken_ep.is_fair() && current_is_fair,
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
    pub(super) fn get_effective_utilization(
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
    pub(super) fn candidate_load(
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

    pub(super) fn initial_cpu(&self) -> CpuNum {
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
pub(super) struct CandidateLoad {
    pub(super) processing_rate: SchedProcessingRate,
    pub(super) max_processing_rate: SchedProcessingRate,
    pub(super) deadline_utilization: SchedUtilization,
    /// Variable (fair) utilization: the runtime estimates of all of the CPU's threads over
    /// the default fair period, plus reserved demand (see `Scheduler::fair_demand`).
    pub(super) fair_utilization: SchedUtilization,
    pub(super) fair_weight_total: SchedWeight,
    /// True if the woken thread's deadline reservation is present in this CPU's cache (its
    /// recorded slot still exports its tid); see `ThreadDemand::deadline_demand_reserved_on`.
    pub(super) woken_reservation_present: bool,
}

/// Idle exit latency and coordinated-scope deep-idle status for a candidate CPU.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) struct IdlePlacementInfo {
    pub(super) exit_latency_ns: SchedDuration,
    pub(super) scope_in_deep_idle: bool,
}

impl IdlePlacementInfo {
    const ZERO: Self =
        Self { exit_latency_ns: SchedDuration::from_raw(0), scope_in_deep_idle: false };
}

/// Resolves the slice of `cpu`'s [`IdlePowerState`]s up through its currently published idle
/// state index, or `None` if `cpu` is active or has no registered idle states.
#[inline]
fn entered_idle_states(
    power_domain_set: &PowerDomainSet,
    cpu: CpuNum,
    peek_state: impl FnOnce(CpuNum) -> CpuIdleState,
) -> Option<&[IdlePowerState]> {
    let CpuIdleState::Idle(entered_idx) = peek_state(cpu) else {
        return None;
    };
    let idle_states = power_domain_set.find_by_cpu_num(cpu)?.model().idle_states();
    let first = idle_states.first()?;
    debug_assert!(matches!(first.power_model(), IdlePowerModel::ClockGated));
    let max_idx = (entered_idx as usize).min(idle_states.len() - 1);
    Some(&idle_states[..=max_idx])
}

/// Returns true if every active CPU in `remaining_cpus` is currently idle in a
/// hardware state whose coordination scope covers `required_scope` (and is
/// `PowerGated` when `require_power_gated` is true).
fn all_scope_cpus_cover_deep_idle(
    power_domain_set: &PowerDomainSet,
    mut remaining_cpus: u64,
    required_scope: u64,
    require_power_gated: bool,
    peek_state: impl Fn(CpuNum) -> CpuIdleState + Copy,
) -> bool {
    while remaining_cpus != 0 {
        let peer_cpu = remaining_cpus.trailing_zeros();
        remaining_cpus &= remaining_cpus - 1;
        let Some(peer_state) =
            entered_idle_states(power_domain_set, peer_cpu, peek_state).and_then(|s| s.last())
        else {
            return false;
        };
        if require_power_gated
            && !matches!(peer_state.power_model(), IdlePowerModel::PowerGated { .. })
        {
            return false;
        }
        if (peer_state.scope_cpu_mask() & required_scope) != required_scope {
            return false;
        }
    }
    true
}

/// Computes `cpu_num`'s effective hardware idle exit latency and whether its
/// coordinated multi-CPU hardware idle domain (e.g. a shared-L2 cluster) is
/// power-gated, reading per-CPU idle state via `peek_state`.
#[inline]
pub(super) fn lookup_cpu_idle_placement_info(
    power_domain_set: &PowerDomainSet,
    cpu_num: CpuNum,
    active_mask: CpuMask,
    idle_mask: CpuMask,
    peek_state: impl Fn(CpuNum) -> CpuIdleState + Copy,
) -> IdlePlacementInfo {
    let cpu_mask = cpu_num_to_mask(cpu_num);
    if (idle_mask & cpu_mask) == 0 || power_domain_set.is_empty() {
        return IdlePlacementInfo::ZERO;
    }
    lookup_cpu_idle_placement_info_slow(
        power_domain_set,
        cpu_num,
        active_mask,
        idle_mask,
        peek_state,
    )
}

#[inline(never)]
fn lookup_cpu_idle_placement_info_slow(
    power_domain_set: &PowerDomainSet,
    cpu_num: CpuNum,
    active_mask: CpuMask,
    idle_mask: CpuMask,
    peek_state: impl Fn(CpuNum) -> CpuIdleState + Copy,
) -> IdlePlacementInfo {
    // Out of line: keeps the `PowerDomainSet` and scope-peer walks out of
    // `Scheduler::find_target_cpu`'s frame and instruction footprint.
    let Some(entered_states) = entered_idle_states(power_domain_set, cpu_num, peek_state) else {
        return IdlePlacementInfo::ZERO;
    };
    let cpu_bit = cpu_num_to_mask(cpu_num) as u64;

    // Walk from the CPU's entered state down to shallower states so that if an
    // active sibling in a multi-CPU cluster scope has woken up (keeping the
    // shared cluster rail and L2 cache powered on), we charge only the deepest
    // satisfied shallower state rather than a full cluster power-up.
    for state in entered_states.iter().rev() {
        let scope_mask = state.scope_cpu_mask();
        if (scope_mask & !cpu_bit) == 0 {
            return IdlePlacementInfo {
                exit_latency_ns: SchedDuration::from_raw(state.exit_latency_ns()),
                scope_in_deep_idle: false,
            };
        }

        let is_power_gated = matches!(state.power_model(), IdlePowerModel::PowerGated { .. });
        // Exclude siblings in `DeepSuspend` from `active_scope`, just like inactive/unplugged
        // CPUs: a CPU powered off in place does not keep the shared cluster awake, even though its
        // bit remains in `active_mask`.
        let mut active_scope = scope_mask & (active_mask as u64);
        let mut peers = active_scope & !cpu_bit;
        while peers != 0 {
            let peer_cpu = peers.trailing_zeros();
            let peer_bit = 1u64 << peer_cpu;
            peers &= !peer_bit;
            if peek_state(peer_cpu) == CpuIdleState::DeepSuspend {
                active_scope &= !peer_bit;
            }
        }
        if (active_scope & cpu_bit) != 0
            && (active_scope & !(idle_mask as u64)) == 0
            && all_scope_cpus_cover_deep_idle(
                power_domain_set,
                active_scope,
                scope_mask,
                is_power_gated,
                peek_state,
            )
        {
            return IdlePlacementInfo {
                exit_latency_ns: SchedDuration::from_raw(state.exit_latency_ns()),
                scope_in_deep_idle: is_power_gated,
            };
        }
    }

    IdlePlacementInfo::ZERO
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
pub(super) struct CandidatePlacement {
    is_valid: bool,
    pub(super) cpu: CpuNum,
    cluster: usize,
    /// True if the candidate's scheduler last selected its idle/power thread (`IDLE_SCHEDULERS`).
    pub(super) is_idle: bool,
    /// True if the candidate is in the woken thread's last cluster.
    is_last_cluster: bool,
    /// Estimated queue time of the candidate's runnable fair threads at its current processing
    /// rate, less the woken thread's own reservation on its last CPU and, when variable demand
    /// placement is enabled, the current thread's share on a synchronous wakeup. Zero for an
    /// idle candidate and for a deadline wakeup. Used by the `queue-time` placement affinity
    /// policy; see `queue_time_from_load`.
    pub(super) queue_time_ns: SchedDuration,
    /// Hardware exit latency of the candidate's current idle state, or zero when busy or in a
    /// zero-latency shallow idle state (`WFI`).
    pub(super) idle_exit_latency_ns: SchedDuration,
    /// True if every active CPU in the candidate's coordinated multi-CPU hardware idle scope
    /// (`scope_cpu_mask`) has entered a `PowerGated` idle state covering that scope (so shared
    /// cluster cache state is already cold/powered down). Tracks the hardware idle coordination
    /// scope rather than a DVFS `PowerDomain`.
    pub(super) scope_in_deep_idle: bool,
    /// For a fair thread, true if the candidate is idle or its projected fair headroom covers
    /// the thread's demand (at least `PLACEMENT_UNKNOWN_DEMAND_FLOOR`), i.e. the thread would get
    /// what it needs there without waiting out a busier CPU's work. Used by the `headroom`
    /// placement affinity policy. See `fair_candidate_available`.
    pub(super) is_available: bool,
    processing_rate: SchedProcessingRate,
    max_processing_rate: SchedProcessingRate,
    /// Total processing rate required including fair demand (`deadline + fair + thread`), used
    /// for energy estimation and operating-point selection in `evaluate`.
    pub(super) required_processing_rate: SchedProcessingRate,
    /// Processing rate required by constant demand and the woken thread alone
    /// (`cpu_deadline_utilization + thread_utilization`), used for deadline admission
    /// (`is_admissible` / `capacity_shortfall`) because fair demand is compressible.
    pub(super) deadline_required_processing_rate: SchedProcessingRate,
    pub(super) deadline_utilization: SchedUtilization,
    /// Candidate fair utilization after `candidate_load` (zero when variable demand placement
    /// is disabled). Breaks ties among deadline candidates so CPUs with less fair work to
    /// squeeze are preferred.
    pub(super) fair_utilization: SchedUtilization,
    /// For a fair thread, how much of its demand the candidate cannot supply under weighted
    /// fair sharing of the capacity left after constant demand (see `projected_fair_share`).
    /// Zero for deadline threads, whose feasibility is `capacity_shortfall`.
    fair_deficit: SchedUtilization,
    /// For a fair thread, the processing rate it could claim on this candidate if its demand
    /// were a full CPU (`max(unused, entitlement)` when variable demand is enabled, or
    /// `entitlement` when disabled). Orders candidates whose `fair_deficit` ties.
    pub(super) fair_headroom: SchedUtilization,
    /// For a fair thread, its weight-only share of the candidate's post-deadline capacity
    /// (`surplus * w / (W + w)`). Breaks ties when `fair_headroom` is equal.
    fair_entitlement: SchedUtilization,
    pub(super) estimated_power_delta_nw: u64,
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
            idle_exit_latency_ns: SchedDuration::from_raw(0),
            scope_in_deep_idle: false,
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
    pub(super) fn project(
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
            idle_exit_latency_ns: SchedDuration::from_raw(0),
            scope_in_deep_idle: false,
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

    /// Returns the total delay before a newly placed fair thread begins running on this CPU,
    /// combining queued fair work ahead of it with any hardware idle exit latency.
    #[inline]
    pub(super) fn effective_queue_time_ns(&self) -> SchedDuration {
        self.queue_time_ns + self.idle_exit_latency_ns
    }

    /// Returns true if the candidate is idle in a shallow state that wakes within
    /// `SHALLOW_IDLE_EXIT_LATENCY_THRESHOLD` (e.g. `WFI`).
    #[inline]
    fn is_shallow_idle(&self) -> bool {
        self.is_idle && self.idle_exit_latency_ns <= SHALLOW_IDLE_EXIT_LATENCY_THRESHOLD
    }

    /// Returns true if the candidate is in the thread's last scheduler `cluster` and that
    /// cluster's shared cache has not been flushed by a coordinated multi-CPU `PowerGated` idle
    /// state.
    ///
    /// Assumes any multi-CPU `PowerGated` state's `scope_cpu_mask` covers at least the candidate's
    /// cache-sharing scheduler `cluster` (either matching the scheduler `cluster` 1:1, or spanning
    /// multiple scheduler clusters that share a common DSU/cluster cache rail; never a proper
    /// subset of a scheduler `cluster`, which would mark the whole cluster cold while sibling
    /// sub-slices remained powered; for other clusters in a multi-cluster scope, `is_last_cluster`
    /// is already `false`).
    #[inline]
    fn has_warm_cluster_affinity(&self) -> bool {
        self.is_last_cluster && !self.scope_in_deep_idle
    }

    /// Populates `idle_exit_latency_ns`, `scope_in_deep_idle`, and multi-domain
    /// `estimated_power_delta_nw` from `power_domain_set` and `peek_state`.
    pub(super) fn apply_idle_and_power(
        &mut self,
        current_required_processing_rate: SchedProcessingRate,
        power_domain_set: &PowerDomainSet,
        active_mask: CpuMask,
        idle_mask: CpuMask,
        peek_state: impl Fn(CpuNum) -> CpuIdleState + Copy,
    ) {
        let idle_info = lookup_cpu_idle_placement_info(
            power_domain_set,
            self.cpu,
            active_mask,
            idle_mask,
            peek_state,
        );
        self.idle_exit_latency_ns = idle_info.exit_latency_ns;
        self.scope_in_deep_idle = idle_info.scope_in_deep_idle;

        let new_required_processing_rate = self.required_processing_rate;
        let cpu_processing_rate = self.processing_rate;

        // Estimated energy cost comparisons are only necessary in heterogeneous /
        // multi-domain systems. In strict SMP systems, where all CPUs have the same
        // power / performance characteristics and operating point changes affect
        // all CPUs simultaneously, only demand and processing rate requirements
        // need to be considered for task placement and admission control.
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
                    lookup_power_cost(power_domain_set, self.cpu, cpu_processing_rate);

                // If the task fits on the candidate without changing the processing rate,
                // estimate the power delta based only on the new demand. Otherwise, if the
                // candidate will become oversubscribed at the current rate, a higher
                // compatible rate must be selected, if one exists, and the estimated power
                // delta must include the effect on the entire domain.
                if new_required_processing_rate <= cpu_processing_rate {
                    let power_cost = FastFixed::<i64, 0>::from_raw(current_power_cost as i64);
                    self.estimated_power_delta_nw =
                        FastFixed::<i64, 0>::from(required_processing_rate_delta * power_cost)
                            .raw_value() as u64;
                } else {
                    let domain_utilization =
                        power_domain_set.lookup_total_normalized_utilization(self.cpu);
                    let new_power_cost =
                        lookup_power_cost(power_domain_set, self.cpu, new_required_processing_rate);

                    let new_power_cost = FastFixed::<i64, 0>::from_raw(new_power_cost as i64);
                    let current_power_cost =
                        FastFixed::<i64, 0>::from_raw(current_power_cost as i64);
                    self.estimated_power_delta_nw = FastFixed::<i64, 0>::from(
                        (domain_utilization + required_processing_rate_delta) * new_power_cost
                            - domain_utilization * current_power_cost,
                    )
                    .raw_value() as u64;
                }
            }
        }
    }

    /// Latches key values from the given CPU, demand, and power domain set.
    ///
    /// `power_domain_set` is borrowed and `(idle_mask, idle_states)` are snapshotted once per
    /// `find_target_cpu` search while the local scheduler's `queue_lock_` is held (when an energy
    /// model is registered), so every candidate and scope-peer check in one search observes a
    /// consistent snapshot without re-reading remote `PerCpu` cache lines; `active_mask` is the
    /// snapshot `find_target_cpu` took on entry before acquiring that lock.
    ///
    /// # Safety
    /// `cpu_num` must be an initialized CPU number (`< PerCpu::processor_count()`).
    pub(super) unsafe fn evaluate(
        cpu_num: CpuNum,
        demand: &ThreadDemand,
        power_domain_set: &PowerDomainSet,
        power_level_control_enabled: bool,
        active_mask: CpuMask,
        idle_mask: CpuMask,
        idle_states: &[CpuIdleState; SMP_MAX_CPUS],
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
        let is_idle = (idle_mask & cpu_num_to_mask(cpu_num)) != 0;

        let (mut candidate, current_required_processing_rate) = Self::project(
            cpu_num,
            cluster,
            is_idle,
            load,
            demand,
            power_level_control_enabled,
            SchedTime::from_raw(crate::platform_rs::timer::current_mono_time().0),
        );
        candidate.apply_idle_and_power(
            current_required_processing_rate,
            power_domain_set,
            active_mask,
            idle_mask,
            |cpu| idle_states.get(cpu as usize).copied().unwrap_or(CpuIdleState::Active),
        );

        let new_required_processing_rate = candidate.required_processing_rate;
        let cpu_processing_rate = load.processing_rate;

        local_ktrace_instant!(
            QUEUE,
            "evaluate",
            "cpu" => cpu_num,
            "idle" => is_idle,
            "queue time (excl exit)" => candidate.queue_time_ns,
            "idle exit latency" => candidate.idle_exit_latency_ns,
            "scope deep idle" => candidate.scope_in_deep_idle,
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

    pub(super) fn is_admissible(&self) -> bool {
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
    pub(super) fn deficit(&self, demand: &ThreadDemand) -> SchedUtilization {
        if demand.is_fair {
            self.fair_deficit
        } else {
            SchedUtilization::from_raw(self.capacity_shortfall().raw_value())
        }
    }

    /// Returns true if an admissible deadline thread placed on this candidate runs immediately,
    /// without waiting behind competing deadline work or a deeper hardware idle exit
    /// (`idle_exit_latency_ns <= SHALLOW_IDLE_EXIT_LATENCY_THRESHOLD`).
    ///
    /// When `demand.deadline_wake_affinity` is enabled, the thread's last CPU also qualifies
    /// while busy with fair work only (`deadline_utilization == 0` after `candidate_load`, net
    /// of the thread's own cached demand), because a deadline thread preempts fair work
    /// immediately and the last CPU is the cache-warm choice. Other busy CPUs do not qualify, so
    /// that when the last CPU is unavailable or has competing deadline work the search still
    /// reaches a shallow-idle CPU. `deadline_utilization == 0` is a conservative proxy for "no
    /// runnable deadline thread": under power level control another blocked deadline thread's
    /// cached demand keeps the candidate from being treated as running at once.
    pub(super) fn runs_at_once(&self, demand: &ThreadDemand) -> bool {
        self.is_shallow_idle()
            || (!self.is_idle
                && demand.deadline_wake_affinity
                && self.cpu == demand.woken_thread_last_cpu
                && self.deadline_utilization == SchedUtilization::from_raw(0))
    }

    /// Returns true if the load balancing objectives and constraints are
    /// sufficiently met that candidate selection can stop on this candidate.
    pub(super) fn is_sufficient(&self, demand: &ThreadDemand) -> bool {
        self.is_sufficient_with_policy(demand, demand.fair_placement_affinity)
    }

    /// `is_sufficient` under an explicit fair placement affinity `policy`.
    pub(super) fn is_sufficient_with_policy(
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

        // Under `cluster`, `idle`, and `headroom`, stop on any shallow-idle CPU
        // (`<= SHALLOW_IDLE_EXIT_LATENCY_THRESHOLD`) in the thread's warm home cluster that fits
        // its demand. Within the cluster all CPUs share the same capacity and power domain, so
        // accepting up to `SHALLOW_IDLE_EXIT_LATENCY_THRESHOLD` of wake latency avoids scanning
        // further just to shave microseconds off the exit-latency tie-break. A deeper-idle CPU in
        // a warm home cluster keeps searching for a shallower-idle home sibling (no foreign CPU can
        // outrank a fit, idle, warm home CPU because `!warm_last_cluster` precedes power cost, and
        // a busy sibling still ranks below any idle CPU). When the home cluster cache is cold, the
        // search also continues for a lower-power cluster. By contrast, `queue-time` weighs exit
        // latency against queued work and stops on any fit candidate within
        // `INTRA_CLUSTER_THRESHOLD`, regardless of cluster warmth.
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
                    fits && self.effective_queue_time_ns() <= INTRA_CLUSTER_THRESHOLD
                }
                _ => fits && self.is_shallow_idle() && self.has_warm_cluster_affinity(),
            }
        } else {
            fits && self.runs_at_once(demand) && self.estimated_power_delta_nw == 0
        }
    }

    /// Returns the leading tie-break keys for a fair thread under `policy` (lower is better).
    /// Cluster cache affinity (`has_warm_cluster_affinity`) is defended only while the last
    /// cluster's shared cache has not been flushed by a coordinated domain-wide deep idle state:
    ///
    /// - `cluster`: warm last cluster, then idle. A busy CPU in the last cluster beats an idle
    ///   CPU elsewhere, which keeps cache affinity but leaves a thread whose demand is not yet
    ///   known behind other work in a small cluster.
    /// - `idle` (default): idle, then warm last cluster. Any idle CPU beats a busy CPU in the
    ///   last cluster, including an idle CPU of a slower class.
    /// - `headroom`: available (idle, or projected headroom covers the demand), then warm last
    ///   cluster, then idle. Keeps light threads in their cluster, but on a heterogeneous device
    ///   it kept too many waking threads behind busy CPUs (see the boot option).
    /// - `queue-time`: not a tuple; see `is_better_than_with_policy`, which orders by effective
    ///   queue time within a warm cluster and leaves the last cluster when effective queue time
    ///   exceeds `INTER_CLUSTER_THRESHOLD` or the cluster is in coordinated deep idle.
    fn fair_affinity_criteria(
        &self,
        policy: boot_options::FairPlacementAffinity,
    ) -> (bool, bool, bool) {
        let warm_last_cluster = self.has_warm_cluster_affinity();
        match policy {
            boot_options::FairPlacementAffinity::Cluster => {
                (!warm_last_cluster, !self.is_idle, false)
            }
            boot_options::FairPlacementAffinity::Idle => (!self.is_idle, !warm_last_cluster, false),
            boot_options::FairPlacementAffinity::Headroom => {
                (!self.is_available, !warm_last_cluster, !self.is_idle)
            }
            // Unreachable for the comparison (handled before the tuple); order by idle for the
            // trace key and any future caller.
            boot_options::FairPlacementAffinity::QueueTime => {
                (!self.is_idle, !warm_last_cluster, false)
            }
        }
    }

    /// Returns true if this candidate is a better alternative than the current target.
    pub(super) fn is_better_than(&self, current_target: &Self, demand: &ThreadDemand) -> bool {
        self.is_better_than_with_policy(current_target, demand, demand.fair_placement_affinity)
    }

    /// `is_better_than` under an explicit fair placement affinity `policy`.
    pub(super) fn is_better_than_with_policy(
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
            "Current effective queue time" => current_target.effective_queue_time_ns(),
            "Current idle exit latency" => current_target.idle_exit_latency_ns,
            "Candidate cpu" => self.cpu,
            "Candidate cluster" => self.cluster as u64,
            "Candidate deficit" => self.deficit(demand),
            "Candidate idle" => self.is_idle,
            "Candidate effective queue time" => self.effective_queue_time_ns(),
            "Candidate idle exit latency" => self.idle_exit_latency_ns,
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
                // A CPU in the thread's warm last cluster with at most `INTER_CLUSTER_THRESHOLD`
                // effective queue time (queued work plus idle exit latency) beats any other CPU:
                // cache affinity is kept unless the whole cluster is loaded or powered down in
                // coordinated deep idle. Otherwise the least effective queue time wins, then warm
                // last cluster, and least deadline load. The key is a strict weak ordering
                // whichever cluster the search started in.
                let key = |c: &Self| {
                    let eff_queue_time = c.effective_queue_time_ns();
                    let warm_last_cluster = c.has_warm_cluster_affinity();
                    (
                        !(warm_last_cluster && eff_queue_time <= INTER_CLUSTER_THRESHOLD),
                        eff_queue_time,
                        !warm_last_cluster,
                        c.deadline_utilization,
                    )
                };
                return key(self) < key(current_target);
            }

            // Among candidates that serve the thread about equally well, weigh warm last-cluster
            // cache affinity against CPUs that are available now according to the placement
            // affinity policy (see `fair_affinity_criteria`), then prefer the lowest power cost,
            // then the lowest hardware idle exit latency, then the largest projected fair headroom
            // and weight entitlement, then the least deadline-loaded.
            let candidate_lead = (
                self.fair_affinity_criteria(policy),
                self.estimated_power_delta_nw,
                self.idle_exit_latency_ns,
            );
            let current_lead = (
                current_target.fair_affinity_criteria(policy),
                current_target.estimated_power_delta_nw,
                current_target.idle_exit_latency_ns,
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
        // so there is no projected share to compare. Among equal-power candidates, any CPU that
        // `runs_at_once` beats a deep-idle or busy CPU even if the shallow-idle CPU holds cached
        // or throttled `deadline_utilization` (or a newly enqueued deadline thread while still in
        // `IDLE_SCHEDULERS`), so a waking deadline thread does not wait out a C2/C3 exit or
        // preempt unrelated fair work when it fits immediately; `deadline_utilization` then breaks
        // ties within each tier. Candidates are evaluated in affinity order from the thread's last
        // CPU and replace the target only when strictly better, so an idle CPU elsewhere does not
        // displace a last CPU that `runs_at_once` when `deadline_wake_affinity` is enabled; zeroing
        // the shallow `idle_exit_latency_ns` (for `last_cpu`) and `fair_utilization` tie-breakers
        // in that case preserves the tie across power domains. Once `runs_at_once` candidates are
        // exhausted, prefer deeper-idle CPUs (by lower exit latency) over non-affine fair-busy CPUs
        // with equal deadline utilization (by lower fair load): `ThreadDemand` does not carry
        // relative deadline slack, and waking an idle CPU avoids forcing an immediate cross-CPU
        // preemption on unrelated running fair work.
        let key = |c: &Self| {
            let runs_at_once = c.runs_at_once(demand);
            let exit_tiebreak = if demand.deadline_wake_affinity
                && runs_at_once
                && c.cpu == demand.woken_thread_last_cpu
            {
                SchedDuration::from_raw(0)
            } else {
                c.idle_exit_latency_ns
            };
            let fair_tiebreak = if demand.deadline_wake_affinity && runs_at_once {
                SchedUtilization::from_raw(0)
            } else {
                c.fair_utilization
            };
            (
                c.estimated_power_delta_nw,
                !runs_at_once,
                c.deadline_utilization,
                !(runs_at_once || c.is_idle),
                exit_tiebreak,
                fair_tiebreak,
            )
        };

        key(self) < key(current_target)
    }
}

/// Removes the CPUs in `deep_suspend_mask` from the CPUs a thread may be placed on, unless that
/// leaves the thread nowhere to run.
///
/// `available_mask` is the thread's preferred set (see `SchedulerState::get_target_cpu_mask`) and
/// `hard_available_mask` is every active CPU its hard affinity allows. A thread placed on a
/// deep-suspended CPU does not run until that CPU is powered back on, and with an empty run queue
/// such a CPU otherwise looks like the best target. So prefer any other CPU, giving up soft
/// affinity before settling for a deep-suspended one.
#[inline]
pub(super) fn avoid_deep_suspend_cpus(
    available_mask: CpuMask,
    hard_available_mask: CpuMask,
    deep_suspend_mask: CpuMask,
) -> CpuMask {
    if (available_mask & deep_suspend_mask) == 0 {
        return available_mask;
    }
    core::hint::cold_path();
    let preferred = available_mask & !deep_suspend_mask;
    if preferred != 0 {
        return preferred;
    }
    let hard = hard_available_mask & !deep_suspend_mask;
    if hard != 0 { hard } else { available_mask }
}

/// Returns `state`'s effective CPU mask over `active_mask`, avoiding CPUs in `deep_suspend_mask`
/// unless doing so would leave the thread nowhere to run.
#[inline]
pub(super) fn effective_cpu_mask_avoiding_deep_suspend(
    state: &SchedulerState,
    active_mask: CpuMask,
    deep_suspend_mask: CpuMask,
) -> CpuMask {
    avoid_deep_suspend_cpus(
        state.get_effective_cpu_mask(active_mask),
        state.hard_affinity & active_mask,
        deep_suspend_mask,
    )
}

/// Raw-pointer equivalent of [`effective_cpu_mask_avoiding_deep_suspend`], for callers holding
/// only the owning scheduler's `queue_lock_`.
///
/// # Safety
///
/// `state` must point to a valid `SchedulerState` whose `hard_affinity` and `soft_affinity` are
/// stable for the duration of the call.
#[inline]
pub(super) unsafe fn effective_cpu_mask_avoiding_deep_suspend_raw(
    state: *const SchedulerState,
    active_mask: CpuMask,
    deep_suspend_mask: CpuMask,
) -> CpuMask {
    // SAFETY: Forwarded from caller; reading the affinity fields through raw pointers avoids
    // forming a reference to the whole `SchedulerState`.
    let effective = unsafe { SchedulerState::get_effective_cpu_mask_raw(state, active_mask) };
    let hard_affinity = unsafe { (*state).hard_affinity };
    avoid_deep_suspend_cpus(effective, hard_affinity & active_mask, deep_suspend_mask)
}

/// Returns `state`'s target CPU mask over `active_mask`, avoiding CPUs in `deep_suspend_mask`
/// unless doing so would leave the thread nowhere to run.
#[inline]
pub(super) fn target_cpu_mask_avoiding_deep_suspend(
    state: &SchedulerState,
    active_mask: CpuMask,
    processor_count: usize,
    deep_suspend_mask: CpuMask,
) -> CpuMask {
    avoid_deep_suspend_cpus(
        state.get_target_cpu_mask(active_mask, processor_count),
        state.hard_affinity & active_mask,
        deep_suspend_mask,
    )
}

/// Returns true if a ready thread on `current_cpu_mask` needs to migrate off it.
///
/// Checks `peek_deep_suspend` only on the cold path where `state.get_effective_cpu_mask` excludes
/// `current_cpu_mask`. Because the calling CPU is actively running a reschedule, it is not
/// deep-suspended itself, so excluding deep-suspended CPUs can never drop `current_cpu_mask` from
/// an effective mask that already contains it.
#[inline]
pub(super) fn needs_migration_for_cpu(
    state: &SchedulerState,
    active_mask: CpuMask,
    current_cpu_mask: CpuMask,
    peek_deep_suspend: impl FnOnce() -> CpuMask,
) -> bool {
    let effective = state.get_effective_cpu_mask(active_mask);
    if (effective & current_cpu_mask) != 0 {
        return false;
    }
    core::hint::cold_path();
    let effective =
        avoid_deep_suspend_cpus(effective, state.hard_affinity & active_mask, peek_deep_suspend());
    (effective & current_cpu_mask) == 0
}

impl Scheduler {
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

        // Skip CPUs that are powered off with their state kept, unless the thread can run nowhere
        // else. This is racy: a CPU can enter that state right after this check, in which case
        // the thread waits there until the CPU is powered back on. A thread with a migrate
        // function, such as a hypervisor vCPU, can also end up on such a CPU: `unblock_common`
        // sends it back to its last CPU instead of the one picked here, and it waits there too.
        let deep_suspend_mask = peek_deep_suspend_mask();
        let available_mask =
            avoid_deep_suspend_cpus(available_mask, hard_affinity & active_mask, deep_suspend_mask);

        local_ktrace_instant!(
            DETAILED,
            "target_mask",
            "online" => mp::get_online_mask(),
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

        // SAFETY: `guard` holds `scheduler`'s `queue_lock_`, and the loop below performs only
        // read-only candidate evaluation without mutating `power_state` or releasing `queue_lock_`.
        let power_state = unsafe { guard.power_state() };
        let power_level_control_enabled = power_state.is_enabled();
        let power_domain_set = power_state.power_domain_set();
        let idle_mask = peek_idle_mask();
        // Without an energy model no candidate consults per-CPU idle states; skip the remote reads.
        // Include `deep_suspend_mask` so peers powered off in place by a non-idle thread (not in
        // `idle_mask`) still snapshot as `DeepSuspend`.
        let idle_states = if power_domain_set.is_empty() {
            [CpuIdleState::Active; SMP_MAX_CPUS]
        } else {
            snapshot_cpu_idle_states(idle_mask | deep_suspend_mask, current_cpu)
        };

        // SAFETY: `starting_cpu` is a valid CPU number (`< PerCpu::processor_count()`).
        let search_set = &unsafe { PerCpu::get(starting_cpu) }.search_set;

        for entry in search_set.const_iterator() {
            let candidate_cpu = entry.cpu;
            let candidate_available = (available_mask & cpu_num_to_mask(candidate_cpu)) != 0;

            if candidate_available {
                // SAFETY: `candidate_cpu` is an initialized CPU number
                // (`< PerCpu::processor_count()`).
                let candidate_queue = unsafe {
                    CandidatePlacement::evaluate(
                        candidate_cpu,
                        &demand,
                        power_domain_set,
                        power_level_control_enabled,
                        active_mask,
                        idle_mask,
                        &idle_states,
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
        let deep_suspend_mask = peek_deep_suspend_mask();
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
                        effective_cpu_mask_avoiding_deep_suspend_raw(
                            Thread::scheduler_state_raw(thread),
                            active_cpu_mask,
                            deep_suspend_mask,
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
                    // SAFETY: `thread` is enqueued in `scheduler`, whose `queue_lock_` is held,
                    // excluding all writers of `profile`; `profile_ref` borrows only `profile`
                    // without forming `&SchedulerState`.
                    let is_scheduleable = unsafe {
                        let state_ptr = Thread::scheduler_state_raw(thread);
                        SchedulerState::profile_ref(state_ptr)
                            .effective_profile()
                            .deadline()
                            .utilization
                            <= processing_rate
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
                            SchedulerState::profile_ref(state_ptr).effective_profile().weight,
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
            mp::reschedule(cpus_to_reschedule_mask, 0);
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
    /// - `PerCpu::initialize_boot` has completed and the current CPU has a valid, live current
    ///   `Thread` with an initialized preemption state.
    /// - `this` points to the current CPU's initialized `Scheduler`
    ///   (`(*this).this_cpu() == curr_cpu_num()`).
    /// - Interrupts are disabled.
    /// - No `ChainLockTransaction`, scheduler `queue_lock_`, or `Thread::get_list_lock()` is held
    ///   (`TA_EXCL(chainlock_transaction_token, queue_lock_)`), and if any migrated thread can
    ///   target the current CPU without a preemption disable count, `Self::reschedule_mask`'s
    ///   local-preemption preconditions hold.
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

        let finish_migrating_thread =
            |mut dequeue_result: DequeueResult, trace_save_state: bool| -> CpuNum {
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
                        // Sample under `target`'s `queue_lock_` so `insert` cannot move
                        // `fair_affine_transform` backward.
                        let insert_now =
                            SchedTime::from_raw(crate::platform_rs::timer::current_mono_time().0);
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
            // SAFETY: Per the caller's contract, `PerCpu::initialize_boot` has completed, the
            // current CPU has a live current `Thread` with an initialized preemption state,
            // interrupts are disabled, no `ChainLockTransaction` or `queue_lock_` is held
            // (`_queue_guard` above has been dropped), and `Self::reschedule_mask`'s
            // local-preemption preconditions hold if `current_cpu` is targeted.
            unsafe { Self::reschedule_mask(cpus_to_reschedule_mask) };
        }
    }

    /// Sets the mask of valid CPUs that `thread` may run on. If a new mask
    /// is set, the thread will be migrated to satisfy the new constraint.
    ///
    /// # Safety
    /// The caller must ensure `PerCpu::initialize_boot` has completed, the current CPU has a
    /// valid, live current `Thread` with an initialized preemption state, `thread` points to a
    /// valid, initialized `Thread`, no `ChainLockTransaction`, `thread` lock, or scheduler
    /// `queue_lock_` is held (`TA_EXCL(chainlock_transaction_token, thread.get_lock(),
    /// queue_lock_)`), and either a preemption disable count is non-zero or
    /// `Self::reschedule_mask`'s active-transaction local-preemption preconditions hold.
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
                        let active_mask = peek_active_mask();
                        let deep_suspend_mask = peek_deep_suspend_mask();
                        // SAFETY: Both `thread_lock` and `scheduler`'s `queue_lock_` are held.
                        let (prev_aff, target_cpu_mask) = unsafe {
                            let prev = set_affinity(&mut *state_ptr, affinity, affinity_type);
                            let target_mask = target_cpu_mask_avoiding_deep_suspend(
                                &*state_ptr,
                                active_mask,
                                processor_count,
                                deep_suspend_mask,
                            );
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
                    // SAFETY: `PerCpu::initialize_boot` has completed and the current CPU has a
                    // live current `Thread` with an initialized preemption state per the caller's
                    // contract. Interrupts are disabled by `IRQ_SAVE_OPTION`, no `queue_lock_` is
                    // held (`_queue_guard` dropped above), `token` is finalized and holds 0 locks
                    // after releasing `thread_lock`, and either a preemption disable count is
                    // non-zero or `Self::reschedule_mask`'s local-preemption preconditions hold.
                    unsafe { Self::reschedule_mask(cpus_to_reschedule_mask) };
                    return TransactionResult::Value(previous_affinity);
                }

                // The thread container is a wait queue.
                // TODO(eieio): Why do we need to synchronize the affinity mask with the
                // wait queue?
                if matches!(thread_state, ThreadState::Blocked | ThreadState::BlockedReadLock) {
                    // SAFETY: `thread` is in `ThreadState::Blocked` or
                    // `ThreadState::BlockedReadLock`, and `thread_lock` is held through the raw
                    // `thread_lock` only, so no proof or guard for it exists.
                    // `WaitQueueBase::block_etc_preamble_with_ptr` records a non-null
                    // `blocking_wait_queue` together with the blocked state under both locks, and
                    // every exit clears it only while holding `thread_lock` and restoring it or
                    // changing `state` before releasing `thread_lock`. The wait queue remains live
                    // while `thread` is blocked in it, and no proof or guard for `wq` exists here.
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
                    // SAFETY: `state_ptr` points to the valid, initialized `SchedulerState` of
                    // `thread`. Both `thread_lock` and `wq_lock` (its sole container lock, since
                    // `thread_lock` stays held across blocking until `thread` leaves its
                    // scheduler) are held exclusively, excluding concurrent accesses to
                    // `SchedulerState` (including `effective_profile` and `state` under `wq_lock`).
                    let previous_affinity =
                        unsafe { set_affinity(&mut *state_ptr, affinity, affinity_type) };

                    // SAFETY: `wq_lock` and `thread_lock` were acquired above in `token`.
                    unsafe {
                        (*wq_lock).release(token);
                        (*thread_lock).release(token);
                    }
                    return TransactionResult::Value(previous_affinity);
                }

                // The thread has no container (`Initial`, `Sleeping`, `Suspended`, or `Death`).
                debug_assert!(matches!(
                    thread_state,
                    ThreadState::Initial
                        | ThreadState::Sleeping
                        | ThreadState::Suspended
                        | ThreadState::Death
                ));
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
