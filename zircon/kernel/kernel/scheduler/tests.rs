// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

/// Kernel unit tests for Rust scheduler components.
#[unittest::suite(name = "scheduler_rust")]
mod tests {
    use super::super::bandwidth_reservation::BandwidthReservationCache;
    use super::super::pi::{
        PiNodeState, PiTargetContext, join_deadline_pi_nodes, join_node_to_pi_graph_impl,
        split_node_from_pi_graph_impl, thread_base_profile_changed,
        update_base_profile_changed_dynamic_params,
    };
    use super::super::placement::{
        CandidateLoad, CandidatePlacement, INTER_CLUSTER_THRESHOLD, INTRA_CLUSTER_THRESHOLD,
        IdlePlacementInfo, PLACEMENT_DEFICIT_MARGIN, PLACEMENT_UNKNOWN_DEMAND_FLOOR,
        SHALLOW_IDLE_EXIT_LATENCY_THRESHOLD, ThreadDemand, avoid_deep_suspend_cpus,
        effective_cpu_mask_avoiding_deep_suspend, effective_cpu_mask_avoiding_deep_suspend_raw,
        lookup_cpu_idle_placement_info, needs_migration_for_cpu, projected_fair_share,
        queue_time_from_load, should_steal_fair, target_cpu_mask_avoiding_deep_suspend,
    };
    use super::super::power::{
        PowerLevelControlState, apply_active_power_level_update, on_power_domain_set_updated_in,
        update_processing_rate_in,
    };
    use super::super::profile::{
        AffinityType, BaseProfile, EffectiveProfile, InheritedProfileValues, K_MAX_DEADLINE_WEIGHT,
        NO_RESERVATION_CPU, RunQueueKind, SchedDeadlineParams, SchedulerState,
    };
    use super::super::{
        Affine, CpuIdlePowerCache, CpuIdleState, DEEP_IDLE_ACCOUNTING, K_DEFAULT_FAIR_PERIOD,
        K_MINIMUM_FAIR_CAPACITY, K_RECIPROCAL_DEFAULT_FAIR_PERIOD, K_THREAD_UTILIZATION_MAX,
        MAX_BANDWIDTH_RESERVATIONS, MAX_OPP_DOWN_HYSTERESIS_US, PerCpu, QueueLockGuard,
        QueueLockIrqSaveGuard, RustSchedulerState, SCHEDULER_QUEUE_LOCK_STRING_REG, SchedDuration,
        SchedProcessingRate, SchedTime, SchedUtilization, SchedWeight, Scheduler,
        SchedulerQueueLockClass, ScopedCpuDeepSuspend, ScopedCpuIdleState, Slope, UnblockType,
        ZX_TIME_INFINITE, clamp_opp_down_hysteresis_us, cpu_stats_get, peek_active_mask,
        peek_cpu_idle_state, peek_deep_suspend_mask, pi_target_eligibility_enabled, sched_ms,
        sched_ns, sched_us, set_cpu_idle_state, shallow_idle_energy_nj, snapshot_cpu_idle_states,
        thread_blocking_wait_queue, thread_get_lock, unblock_list_raw, unblock_raw,
        unblock_synchronous_raw,
    };
    use crate::arch_rs::ops::num_spinlocks_held;
    use crate::arch_rs::{InterruptDisableGuard, curr_cpu_num};
    use crate::kconcurrent::{
        ChainLockGuard, ChainLockTransaction, ChainLockTransactionToken,
        EAGER_RESCHED_DISABLE_AND_IRQ_SAVE_OPTION, IRQ_SAVE_OPTION, NO_IRQ_SAVE_OPTION,
        PREEMPT_DISABLE_AND_IRQ_SAVE_OPTION, TransactionResult, clt_tag, single_chain_lock_guard,
        single_chain_lock_guard_owned,
    };
    use crate::kernel::brwlock::{BrwLock, BrwLockEnablePi, enable_pi};
    use crate::kernel::mp;
    use crate::kernel::scheduler_state::{
        HIGHEST_PRIORITY, LOWEST_PRIORITY, SchedulerStateBaseProfile, ThreadStateKind,
    };
    use crate::kernel::spin_tracing::{
        IdStringRef, LOCK_TYPE_SPINLOCK, LockNameStorage, LockNameStorageOps,
    };
    use crate::kernel::thread::{
        AutoPreemptDisabler, DEFAULT_PRIORITY, Thread, ThreadPtr, UnblockList, create_etc,
        eager_resched_disable_count, preempt_disable_count, preempts_pending, sleep_relative,
        r#yield as thread_yield,
    };
    use crate::kernel::types::{
        BOOT_CPU_ID, CPU_MASK_ALL, INVALID_CPU, SMP_MAX_CPUS, cpu_mask_t as CpuMask,
        cpu_num_t as CpuNum, cpu_num_to_mask,
    };
    use crate::kernel::wait_queue::WaitQueueBase;
    use crate::platform_rs::power::{platform_is_idle_state_supported, platform_supports_cpu_idle};
    use crate::platform_rs::timer::{
        DurationBoot, DurationMono, InstantMono, current_boot_time, current_mono_time,
    };
    use crate::power_management::{
        ActivePowerLevelConfig, ControlInterface, EnergyModel, IdlePowerModel,
        IdlePowerStateConfig, IdleStateFlags, IdleWakeupPredictor, PowerDomain, PowerDomainConfig,
        PowerDomainSet, PowerState, TimerStopSupport,
    };
    use boot_options::FairPlacementAffinity::{Cluster, Headroom, Idle, QueueTime};
    use core::cell::Cell;
    use core::mem::DropGuard;
    use core::ptr::NonNull;
    use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
    use zx_status::Status;
    use zx_types::ZX_KOID_INVALID;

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

        for _ in 0..10000 {
            let x = SchedTime::from_raw(next_u64() as i64);
            unittest::expect_eq!(affine.monotonic_to_variable(x).raw_value(), x.raw_value());
            unittest::expect_eq!(affine.variable_to_monotonic(x).raw_value(), x.raw_value());
        }

        // Divide the interval [0, max_time] into equal sub-intervals and randomly choose one new
        // reference time and slope to test in each successive interval.
        let interval_count: i64 = 10000;
        let samples_per_interval = 10;
        let interval_size = max_time.raw_value() / interval_count;
        let min_slope_raw = Affine::K_MIN_SLOPE.raw_value();
        let max_slope_raw = Affine::K_MAX_SLOPE.raw_value();
        let slope_span = (max_slope_raw - min_slope_raw + 1) as u64;

        // Accumulate the error statistics in place rather than collecting the samples, to avoid
        // allocating in the kernel. The sums saturate so that an out-of-bounds error is reported
        // by the checks below rather than panicking on overflow.
        let mut samples: i64 = 0;
        let mut sum_errors: i64 = 0;
        let mut sum_squared_errors: i64 = 0;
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
            for _ in 0..samples_per_interval {
                let monotonic = SchedTime::from_raw(
                    reference_time.raw_value() + (next_u64() % rem_span) as i64,
                );
                let variable_from_monotonic = affine.monotonic_to_variable(monotonic);
                let monotonic_from_variable = affine.variable_to_monotonic(variable_from_monotonic);
                let error = (monotonic_from_variable - monotonic).raw_value().abs();
                samples += 1;
                sum_errors = sum_errors.saturating_add(error);
                sum_squared_errors = sum_squared_errors.saturating_add(error.saturating_mul(error));
                max_error = max_error.max(error);
            }
        }

        // Simple mean.
        let mean_error = sum_errors / samples;

        // Variance and standard deviation. The sum of squared deviations from the mean is expanded
        // as sum(e^2) - 2 * mean * sum(e) + n * mean^2, which is exact for the integer mean.
        // The arithmetic saturates (and the variance is clamped to be non-negative) for the same
        // reason as the sums above.
        let sum_squared_deviations = sum_squared_errors
            .saturating_sub(mean_error.saturating_mul(sum_errors).saturating_mul(2))
            .saturating_add(samples.saturating_mul(mean_error).saturating_mul(mean_error));
        let variance = (sum_squared_deviations / samples).max(0);
        let standard_deviation = variance.isqrt();

        unittest::expect_le!(max_error, error_limit);
        unittest::expect_le!(mean_error, error_limit * 60 / 100); // 60%.
        unittest::expect_le!(standard_deviation, error_limit * 341 / 1000); // 1 sigma = 34.1%.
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
        let pack = |ep: &EffectiveProfile| -> i32 { ep.get_weight_or_packed_deadline_params() };

        // Test case 1: Nominal deadline values (multiple of 10us)
        // Capacity 1ms (100 in 10us units), Deadline 10ms (1000 in 10us units)
        // Expected packed value: -1001000
        {
            let ep = make_deadline_ep(sched_ms(1), sched_ms(10));
            unittest::expect_eq!(pack(&ep), -1_001_000);
            unittest::expect_eq!(ep.weight.raw_value(), K_MAX_DEADLINE_WEIGHT.raw_value());
        }

        // Test case 2: Unaligned capacity
        // Capacity 1ms + 5us (1,005,000 ns) -> 100 units; Deadline 10ms -> 1000 units.
        {
            let ep = make_deadline_ep(sched_ns(1_005_000), sched_ms(10));
            unittest::expect_eq!(pack(&ep), -1_001_000);
        }

        // Test case 3: Clamping small values (< 10us -> 1 unit)
        {
            let ep = make_deadline_ep(sched_ns(1_000), sched_ns(2_000));
            unittest::expect_eq!(pack(&ep), -10_001);
        }

        // Test case 4: Clamping large values (1s -> 9,999 units)
        {
            let ep = make_deadline_ep(sched_ms(1_000), sched_ms(1_000));
            unittest::expect_eq!(pack(&ep), -99_999_999);
        }

        // Test case 5: Fair weights
        {
            let mut ep = EffectiveProfile::new(&BaseProfile::new_fair(0));
            ep.set_fair(SchedWeight::from_raw(0));
            unittest::expect_eq!(pack(&ep), 0);

            ep.set_fair(SchedWeight::from_raw(12345));
            unittest::expect_eq!(pack(&ep), 12345);
        }

        // Test case 6: Updating deadline parameters is reflected immediately without mutating
        // `weight`
        {
            let mut ep = make_deadline_ep(sched_ms(1), sched_ms(10));
            unittest::expect_eq!(pack(&ep), -1_001_000);
            unittest::expect_eq!(ep.weight.raw_value(), K_MAX_DEADLINE_WEIGHT.raw_value());

            ep.set_deadline(
                SchedDeadlineParams {
                    capacity_ns: sched_ms(2),
                    deadline_ns: sched_ms(5),
                    utilization: SchedUtilization::from_raw(0),
                },
                false,
            );
            unittest::expect_eq!(pack(&ep), -2_000_500);
            unittest::expect_eq!(ep.weight.raw_value(), K_MAX_DEADLINE_WEIGHT.raw_value());
        }
    }

    /// Verifies `ThreadProfile` atomic updates and `RunQueueKind` mapping.
    #[test]
    fn test_thread_profile_atomic_updates_and_run_queue_kind() {
        let mut state = SchedulerState::new(BaseProfile::new_fair(16));
        let base_weight = state.base_profile().fair_weight();
        unittest::expect_true!(state.effective_profile().is_fair());
        unittest::expect_false!(state.effective_profile().critical);
        unittest::expect_eq!(state.effective_profile().weight.raw_value(), base_weight.raw_value());
        unittest::expect_eq!(state.effective_profile().run_queue_kind(), RunQueueKind::Fair);

        // Inheriting a critical deadline promotes effective_profile to CriticalDeadline atomically.
        let dl = SchedDeadlineParams::new(sched_ms(2), sched_ms(10));
        let critical_ipv = InheritedProfileValues {
            total_weight: SchedWeight::from_raw(0),
            uncapped_utilization: dl.utilization,
            min_deadline: dl.deadline_ns,
            critical_count: 1,
        };
        let (old_ep, new_ep) = state.set_inherited_profile_values_for_test(critical_ipv);
        unittest::expect_true!(old_ep.is_fair());
        unittest::expect_true!(new_ep.is_deadline());
        unittest::expect_true!(new_ep.critical);
        unittest::expect_eq!(new_ep.run_queue_kind(), RunQueueKind::CriticalDeadline);
        unittest::expect_true!(
            *state.effective_profile()
                == EffectiveProfile::compute(
                    state.base_profile(),
                    state.inherited_profile_values()
                )
        );

        // Losing criticality while keeping deadline pressure moves to normal Deadline.
        let non_critical_ipv = InheritedProfileValues { critical_count: 0, ..critical_ipv };
        let (old_ep, new_ep) = state.set_inherited_profile_values_for_test(non_critical_ipv);
        unittest::expect_true!(old_ep.critical);
        unittest::expect_true!(new_ep.is_deadline());
        unittest::expect_false!(new_ep.critical);
        unittest::expect_eq!(new_ep.run_queue_kind(), RunQueueKind::Deadline);

        // Clearing inherited deadline pressure reverts to canonical Fair with `critical == false`
        // and zeroed deadline fields.
        let (_, fair_ep) =
            state.set_inherited_profile_values_for_test(InheritedProfileValues::default());
        unittest::expect_true!(fair_ep.is_fair());
        unittest::expect_false!(fair_ep.critical);
        unittest::expect_eq!(fair_ep.capacity_ns.raw_value(), 0);
        unittest::expect_eq!(fair_ep.deadline_ns.raw_value(), 0);
        unittest::expect_eq!(fair_ep.utilization.raw_value(), 0);
        unittest::expect_eq!(fair_ep.weight.raw_value(), base_weight.raw_value());
        unittest::expect_eq!(fair_ep.run_queue_kind(), RunQueueKind::Fair);

        // Replacing base_profile with a critical deadline updates effective_profile immediately.
        let (_, base_dl_ep) = state.set_base_profile_for_test(BaseProfile::new_deadline(dl, true));
        unittest::expect_true!(base_dl_ep.is_deadline());
        unittest::expect_true!(base_dl_ep.critical);
        unittest::expect_eq!(base_dl_ep.run_queue_kind(), RunQueueKind::CriticalDeadline);
        unittest::expect_true!(
            *state.effective_profile()
                == EffectiveProfile::compute(
                    state.base_profile(),
                    state.inherited_profile_values()
                )
        );

        // Calling `EffectiveProfile::set_fair` directly on a critical deadline profile clears its
        // deadline fields and `critical` in place.
        let mut ep = base_dl_ep;
        unittest::expect_true!(ep.capacity_ns.raw_value() > 0);
        unittest::expect_true!(ep.deadline_ns.raw_value() > 0);
        unittest::expect_true!(ep.utilization.raw_value() > 0);
        ep.set_fair(base_weight);
        unittest::expect_true!(ep.is_fair());
        unittest::expect_false!(ep.critical);
        unittest::expect_eq!(ep.capacity_ns.raw_value(), 0);
        unittest::expect_eq!(ep.deadline_ns.raw_value(), 0);
        unittest::expect_eq!(ep.utilization.raw_value(), 0);
        unittest::expect_eq!(ep.weight.raw_value(), base_weight.raw_value());
        unittest::expect_eq!(ep.run_queue_kind(), RunQueueKind::Fair);

        // Verify `InheritedProfileValues::is_consistent` accepts valid values and rejects
        // inconsistent `critical_count` or `min_deadline` / `uncapped_utilization` pairs.
        unittest::expect_true!(InheritedProfileValues::default().is_consistent());
        unittest::expect_true!(critical_ipv.is_consistent());
        unittest::expect_false!(
            InheritedProfileValues { critical_count: -1, ..critical_ipv }.is_consistent()
        );
        unittest::expect_false!(
            InheritedProfileValues { critical_count: 1, ..InheritedProfileValues::default() }
                .is_consistent()
        );
        unittest::expect_false!(
            InheritedProfileValues {
                min_deadline: SchedDuration::from_raw(i64::MAX),
                ..critical_ipv
            }
            .is_consistent()
        );
        unittest::expect_false!(
            InheritedProfileValues {
                min_deadline: dl.deadline_ns,
                ..InheritedProfileValues::default()
            }
            .is_consistent()
        );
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
        state.set_base_profile_for_test(BaseProfile::new_deadline(
            SchedDeadlineParams::new(sched_ms(1), sched_ms(10)),
            false,
        ));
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
    ) -> super::super::SchedulerState {
        let mut state = super::super::SchedulerState::new(BaseProfile::new_deadline(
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
        waiter: &super::super::SchedulerState,
    ) -> (super::super::SchedulerState, EffectiveProfile, EffectiveProfile) {
        let mut target = super::super::SchedulerState::new(BaseProfile::new_fair(16));
        let params = waiter.effective_profile().deadline();
        let (_, old_ep) = target.set_inherited_profile_values_for_test(InheritedProfileValues {
            uncapped_utilization: params.utilization,
            min_deadline: params.deadline_ns,
            ..InheritedProfileValues::default()
        });
        assert!(old_ep.is_deadline());
        let (_, new_ep) =
            target.set_inherited_profile_values_for_test(InheritedProfileValues::default());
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

        super::super::pi::split_node_from_pi_graph_impl(
            &mut waiter,
            &mut target,
            &old_ep,
            &new_ep,
            || {
                super::super::pi::PiTargetContext::detached(SchedTime::from_raw(
                    sched_ms(11).raw_value(),
                ))
            },
        );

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

        super::super::pi::split_node_from_pi_graph_impl(
            &mut waiter,
            &mut target,
            &old_ep,
            &new_ep,
            || {
                super::super::pi::PiTargetContext::detached(SchedTime::from_raw(
                    sched_ms(11).raw_value(),
                ))
            },
        );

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

        super::super::pi::split_node_from_pi_graph_impl(
            &mut waiter,
            &mut target,
            &old_ep,
            &new_ep,
            || {
                super::super::pi::PiTargetContext::detached(SchedTime::from_raw(
                    sched_ms(1).raw_value(),
                ))
            },
        );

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
        let floor_runtime = SchedDuration::from(floor * super::super::K_DEFAULT_FAIR_PERIOD);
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
        use super::super::fair_starvation::fair_starvation_ms_to_ns as to_ns;
        unittest::expect_eq!(to_ns(0), 0);
        unittest::expect_eq!(to_ns(2000), 2000 * FS_MS);
        unittest::expect_eq!(to_ns(u64::MAX), i64::MAX);
        unittest::expect_eq!(to_ns(1u64 << 63), i64::MAX);
        unittest::expect_eq!(to_ns(i64::MAX as u64), i64::MAX);
    }

    /// Verifies when the fair starvation clock starts, stops and reports.
    #[test]
    fn test_fair_starvation_clock_and_poll() {
        use super::super::fair_starvation::{FairStarvationCpuState, FairStarvationEpisode};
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
        use super::super::fair_starvation::FairStarvationCpuState;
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
        use super::super::fair_starvation::FairStarvationCpuState;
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
        use super::super::fair_starvation::FairStarvationCpuState;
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
        use super::super::fair_starvation::FairStarvationCpuState;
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
        use super::super::fair_starvation::{FAIR_STARVATION_DUMP_SLOTS, FairStarvationDumpPool};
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
        use super::super::fair_starvation::effective_fair_starvation_threshold_ms as effective;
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
        let half = SchedProcessingRate::from_raw(1 << 30);
        let mut state = PowerLevelControlState::new();

        unittest::expect_false!(state.is_processing_rate_update_pending());

        // Same processing rate with a pending coefficient update still triggers re-latching.
        state.has_pending_power_coefficient_update = true;
        unittest::expect_true!(state.is_processing_rate_update_pending());

        // Clearing the coefficient flag with a distinct updated rate also triggers an update.
        state.has_pending_power_coefficient_update = false;
        state.updated_processing_rate = half;
        unittest::expect_true!(state.is_processing_rate_update_pending());
    }

    const TEST_ACTIVE_LEVELS: [ActivePowerLevelConfig<'static>; 1] = [ActivePowerLevelConfig {
        options: 0,
        processing_rate: 1_000,
        frequency_khz: 0,
        active_power_nw: 1_000_000,
        static_power_nw: 100_000,
        control_interface: ControlInterface::CpuDriver,
        control_argument: 0,
        diagnostic_name: "opp0",
    }];

    /// Builds a two-domain (`mid_cpu` + `big_cpu`) `PowerDomainSet` backed by a test
    /// power level controller with custom idle-state tables on each domain.
    fn make_two_domain_idle_set(
        mid_cpu: CpuNum,
        mid_idle_states: &[IdlePowerStateConfig<'_>],
        big_cpu: CpuNum,
        big_idle_states: &[IdlePowerStateConfig<'_>],
    ) -> Result<PowerDomainSet, Status> {
        let mid_mask = cpu_num_to_mask(mid_cpu) as u64;
        let big_mask = cpu_num_to_mask(big_cpu) as u64;
        let mid_cfg = PowerDomainConfig {
            domain_id: 0,
            cpu_mask: mid_mask,
            active_levels: &TEST_ACTIVE_LEVELS,
            idle_states: mid_idle_states,
            active_transitions: &[],
        };
        let big_cfg = PowerDomainConfig {
            domain_id: 1,
            cpu_mask: big_mask,
            active_levels: &TEST_ACTIVE_LEVELS,
            idle_states: big_idle_states,
            active_transitions: &[],
        };
        let mid_model = EnergyModel::create_from_config(&mid_cfg, 1_000)?;
        let big_model = EnergyModel::create_from_config(&big_cfg, 1_000)?;
        let mid_domain = PowerDomain::create_for_test(0, mid_mask, mid_model)?;
        let big_domain = PowerDomain::create_for_test(1, big_mask, big_model)?;
        PowerDomainSet::create(&mut [Some(mid_domain), Some(big_domain)])
    }

    /// Builds a two-domain (`mid_cpu` + `big_cpu`) `PowerDomainSet` backed by a test
    /// power level controller where `big_cpu` is a single-CPU DVFS domain that shares
    /// a coordinated `cluster-c3` hardware idle state (`scope_cpu_mask = mid_mask | big_mask`)
    /// with `mid_cpu`.
    fn make_cross_domain_cluster_set(
        mid_cpu: CpuNum,
        big_cpu: CpuNum,
    ) -> Result<PowerDomainSet, Status> {
        let cluster_mask = (cpu_num_to_mask(mid_cpu) | cpu_num_to_mask(big_cpu)) as u64;
        let mid_idle_states = [
            IdlePowerStateConfig::ARM_WFI,
            IdlePowerStateConfig {
                power_model: IdlePowerModel::PowerGated { residual_power_nw: 0 },
                flags: IdleStateFlags::LOCAL_TIMER_STOPS,
                min_residency_ns: 3_000_000,
                entry_latency_ns: 100_000,
                exit_latency_ns: 274_000,
                scope_cpu_mask: 0,
                control_interface: ControlInterface::ArmPsci,
                control_argument: 1,
                diagnostic_name: "mid-c2",
            },
            IdlePowerStateConfig {
                power_model: IdlePowerModel::PowerGated { residual_power_nw: 0 },
                flags: IdleStateFlags::LOCAL_TIMER_STOPS,
                min_residency_ns: 10_000_000,
                entry_latency_ns: 200_000,
                exit_latency_ns: 553_000,
                scope_cpu_mask: cluster_mask,
                control_interface: ControlInterface::ArmPsci,
                control_argument: 2,
                diagnostic_name: "cluster-c3",
            },
        ];
        let big_idle_states = [
            IdlePowerStateConfig::ARM_WFI,
            IdlePowerStateConfig {
                exit_latency_ns: 250_000,
                diagnostic_name: "big-c2",
                ..mid_idle_states[1]
            },
            mid_idle_states[2],
        ];
        make_two_domain_idle_set(mid_cpu, &mid_idle_states, big_cpu, &big_idle_states)
    }

    /// Builds a single-CPU test `PowerDomainSet` for `cpu` with custom `idle_states`.
    fn make_single_domain_idle_set(
        cpu: CpuNum,
        idle_states: &[IdlePowerStateConfig<'_>],
    ) -> Result<PowerDomainSet, Status> {
        let cpu_mask = cpu_num_to_mask(cpu) as u64;
        let cfg = PowerDomainConfig {
            domain_id: 0,
            cpu_mask,
            active_levels: &TEST_ACTIVE_LEVELS,
            idle_states,
            active_transitions: &[],
        };
        let model = EnergyModel::create_from_config(&cfg, 1_000)?;
        let domain = PowerDomain::create_for_test(0, cpu_mask, model)?;
        PowerDomainSet::create_for_test(domain)
    }

    /// Verifies `CpuIdleState` raw `u16` encoding round-trips and saturates above `256`.
    #[test]
    fn test_cpu_idle_state_encoding() {
        for (state, raw) in [
            (CpuIdleState::Active, 0u16),
            (CpuIdleState::Idle(0), 1),
            (CpuIdleState::Idle(127), 128),
            (CpuIdleState::Idle(u8::MAX), 256),
            (CpuIdleState::DeepSuspend, u16::MAX),
        ] {
            unittest::expect_eq!(state.to_raw(), raw);
            unittest::expect_true!(CpuIdleState::from_raw(raw) == state);
        }
        // `u16::MAX` encodes `DeepSuspend`, so saturation stops one short of it.
        for raw in [257u16, u16::MAX - 1] {
            unittest::expect_true!(CpuIdleState::from_raw(raw) == CpuIdleState::Idle(u8::MAX));
        }
        unittest::expect_true!(
            peek_cpu_idle_state(super::super::PerCpu::processor_count() as CpuNum)
                == CpuIdleState::Active
        );
        unittest::expect_true!(peek_cpu_idle_state(SMP_MAX_CPUS as CpuNum) == CpuIdleState::Active);
    }

    /// Verifies that `peek_deep_suspend_mask` follows the idle state published for a CPU.
    #[test]
    fn test_deep_suspend_mask_follows_idle_state() {
        // Keep interrupts disabled, so that nothing else runs on this CPU and publishes another
        // idle state for it meanwhile.
        let _irqd = InterruptDisableGuard::new();
        let cpu = curr_cpu_num();
        let mask = cpu_num_to_mask(cpu);
        unittest::expect_eq!(0, peek_deep_suspend_mask() & mask);
        {
            let _deep_suspend = ScopedCpuDeepSuspend::enter(cpu);
            unittest::expect_true!(peek_cpu_idle_state(cpu) == CpuIdleState::DeepSuspend);
            unittest::expect_eq!(mask, peek_deep_suspend_mask() & mask);

            // Passing `idle_mask | deep_suspend_mask` still snapshots `DeepSuspend` for a peer
            // powered off by a non-idle thread (whose bit is absent from `idle_mask`).
            let peer_cpu = if cpu == 0 { 1 } else { 0 };
            let without_mask = snapshot_cpu_idle_states(0, peer_cpu);
            unittest::expect_true!(without_mask[cpu as usize] == CpuIdleState::Active);
            let with_mask = snapshot_cpu_idle_states(peek_deep_suspend_mask(), peer_cpu);
            unittest::expect_true!(with_mask[cpu as usize] == CpuIdleState::DeepSuspend);
        }
        unittest::expect_true!(peek_cpu_idle_state(cpu) == CpuIdleState::Active);
        unittest::expect_eq!(0, peek_deep_suspend_mask() & mask);

        // Any other state clears the CPU from the mask, not only `Active`.
        set_cpu_idle_state(cpu, CpuIdleState::DeepSuspend);
        unittest::expect_eq!(mask, peek_deep_suspend_mask() & mask);
        set_cpu_idle_state(cpu, CpuIdleState::Idle(0));
        unittest::expect_eq!(0, peek_deep_suspend_mask() & mask);
        set_cpu_idle_state(cpu, CpuIdleState::Active);
        unittest::expect_true!(peek_cpu_idle_state(cpu) == CpuIdleState::Active);
    }

    /// Verifies that `find_target_cpu` itself skips a deep-suspended CPU when it can.
    #[test]
    fn test_find_target_cpu_avoids_deep_suspend_cpu() {
        // `test_avoid_deep_suspend_cpus` covers the rule. This covers that `find_target_cpu`
        // applies it, without powering anything off: the calling CPU is published as
        // deep-suspended while interrupts are disabled, so that nothing else can run here and
        // publish another idle state for it, and a thread that is not in any run queue is placed
        // directly.
        unsafe extern "C" fn noop_entry(_arg: *mut core::ffi::c_void) -> i32 {
            0
        }

        // Stay on the boot CPU, so that "this CPU" means the same thing throughout.
        // SAFETY: Kernel unit tests run in normal thread context with no thread lock, scheduler
        // queue lock, or `ChainLockTransaction` held.
        let previous_affinity =
            unsafe { ThreadPtr::current().set_cpu_affinity(cpu_num_to_mask(BOOT_CPU_ID)) };
        let _restore_affinity = zr::defer(move || {
            // SAFETY: As above.
            let _ = unsafe { ThreadPtr::current().set_cpu_affinity(previous_affinity) };
        });
        let this_cpu = BOOT_CPU_ID;
        unittest::assert_eq!(this_cpu, curr_cpu_num());
        let this_mask = cpu_num_to_mask(this_cpu);
        let others = peek_active_mask() & mp::get_online_mask() & !this_mask;
        if others == 0 {
            kprint::kprintln!("no second CPU, skipping test");
            return true;
        }
        let other_cpu = others.trailing_zeros() as CpuNum;
        let other_mask = cpu_num_to_mask(other_cpu);

        // A thread that has not been started is not in any run queue, which is what
        // `find_target_cpu` requires.
        // SAFETY: A null `t` allocates the `Thread`, `noop_entry` ignores its argument, blocking
        // is permitted, no `ChainLockTransaction` is active, and the thread is joined below.
        let t = unittest::unwrap_ok!(unsafe {
            create_etc(
                core::ptr::null_mut(),
                b"find_target_cpu-test",
                Some(noop_entry),
                core::ptr::null_mut(),
                &BaseProfile::new_fair(DEFAULT_PRIORITY),
                None,
            )
        });

        // Places `t` with this CPU published as deep-suspended or not, and returns both the CPU
        // the placement ran on and the CPU chosen.
        let place = |deep_suspended: bool| -> (CpuNum, CpuNum) {
            // SAFETY: `t` is a valid thread that has not been destroyed.
            let lock = unsafe { &*thread_get_lock(t.as_raw()) };
            // Holding the thread's lock disables interrupts until the end of this closure.
            single_chain_lock_guard!(
                _guard,
                IRQ_SAVE_OPTION,
                lock,
                clt_tag!("test_find_target_cpu_avoids_deep_suspend_cpu")
            );
            let current = curr_cpu_num();
            let _deep_suspend = (deep_suspended && current == this_cpu)
                .then(|| ScopedCpuDeepSuspend::enter(this_cpu));
            // SAFETY: `t` is valid and not enqueued in any run queue, its lock is held by
            // `_guard` with interrupts disabled, and no scheduler's queue lock is held.
            let chosen = unsafe { Scheduler::find_target_cpu(t.as_raw(), UnblockType::Normal) };
            (current, chosen)
        };

        macro_rules! expect_place {
            ($deep_suspended:expr, $expected:expr) => {{
                let (ran_on, chosen) = place($deep_suspended);
                unittest::expect_eq!(this_cpu, ran_on);
                unittest::expect_eq!($expected, chosen);
            }};
        }

        // The thread may run on this CPU or one other, and prefers this one. So this CPU is the
        // only candidate that honors its soft affinity, and placement must pick it.
        // SAFETY: `t` is valid, and no thread lock, queue lock or `ChainLockTransaction` is held.
        unsafe {
            let _ = t.set_cpu_affinity(this_mask | other_mask);
            let _ = t.set_soft_cpu_affinity(this_mask);
        }
        expect_place!(false, this_cpu);
        // With this CPU deep-suspended, placement must give up the soft affinity and pick the
        // other CPU instead.
        expect_place!(true, other_cpu);

        // A thread that may run nowhere else is still placed on a deep-suspended CPU.
        // SAFETY: As above.
        let _ = unsafe { t.set_cpu_affinity(this_mask) };
        expect_place!(true, this_cpu);

        // Let the thread run and exit.
        // SAFETY: `t` was created above and has not been resumed, joined or detached; it is
        // allowed to run on this CPU.
        let ret = unsafe {
            t.resume();
            t.join(InstantMono::INFINITE)
        };
        unittest::expect_true!(ret == Ok(0));
    }

    /// Verifies that placement leaves out deep-suspended CPUs unless the thread has no other CPU.
    #[test]
    fn test_avoid_deep_suspend_cpus() {
        // Nothing is deep-suspended, or nothing the thread can use is.
        unittest::expect_eq!(avoid_deep_suspend_cpus(0b0111, 0b1111, 0), 0b0111);
        unittest::expect_eq!(avoid_deep_suspend_cpus(0b0011, 0b0111, 0b1000), 0b0011);
        // Some of the preferred CPUs are deep-suspended: use the rest of them.
        unittest::expect_eq!(avoid_deep_suspend_cpus(0b0111, 0b1111, 0b0110), 0b0001);
        // All of the preferred (soft affinity) CPUs are: fall back to hard affinity.
        unittest::expect_eq!(avoid_deep_suspend_cpus(0b0110, 0b1111, 0b0110), 0b1001);
        // Every CPU the thread may use is: it has to be placed on one of them anyway.
        unittest::expect_eq!(avoid_deep_suspend_cpus(0b0010, 0b0010, 0b0010), 0b0010);
        unittest::expect_eq!(avoid_deep_suspend_cpus(0b0110, 0b0110, 0b1110), 0b0110);
    }

    /// Verifies that scheduler mask helpers stay consistent with `avoid_deep_suspend_cpus`.
    #[test]
    fn test_deep_suspend_scheduler_masks() {
        let active_mask = 0b0111;
        let cpu0 = cpu_num_to_mask(0);
        let cpu1 = cpu_num_to_mask(1);
        let cpu2 = cpu_num_to_mask(2);

        // `needs_migration_for_cpu` fast path: when `get_effective_cpu_mask` already includes the
        // current CPU, `peek_deep_suspend` is not called.
        let mut state = SchedulerState::new(BaseProfile::new_fair(0));
        state.hard_affinity = CPU_MASK_ALL;
        state.soft_affinity = cpu0 | cpu1;
        let mut peeked = false;
        unittest::expect_false!(needs_migration_for_cpu(&state, active_mask, cpu0, || {
            peeked = true;
            cpu1
        }));
        unittest::expect_false!(peeked);

        // `needs_migration_for_cpu` cold path: soft affinity names only deep-suspended `cpu1`,
        // while hard affinity allows awake `cpu0`. Thread stays on `cpu0` instead of bouncing.
        state.soft_affinity = cpu1;
        let mut peeked = false;
        unittest::expect_false!(needs_migration_for_cpu(&state, active_mask, cpu0, || {
            peeked = true;
            cpu1
        }));
        unittest::expect_true!(peeked);

        // If `cpu1` is not deep-suspended, soft affinity still asks to migrate off `cpu0`.
        unittest::expect_true!(needs_migration_for_cpu(&state, active_mask, cpu0, || 0));

        // If hard affinity itself excludes `cpu0`, migration is still required even when `cpu1` is
        // deep-suspended.
        state.hard_affinity = cpu1 | cpu2;
        unittest::expect_true!(needs_migration_for_cpu(&state, active_mask, cpu0, || cpu1));

        // Work stealing (`effective_cpu_mask_avoiding_deep_suspend_raw`) and demand migration
        // (`effective_cpu_mask_avoiding_deep_suspend`):
        // - Awake `cpu0` can steal a thread whose soft affinity names only deep-suspended `cpu1`.
        state.hard_affinity = CPU_MASK_ALL;
        state.soft_affinity = cpu1;
        // SAFETY: `state` is a live local value.
        let steal_mask = unsafe {
            effective_cpu_mask_avoiding_deep_suspend_raw(&raw const state, active_mask, cpu1)
        };
        unittest::expect_eq!(steal_mask, cpu0 | cpu2);
        unittest::expect_true!((steal_mask & cpu0) != 0);

        // - Demand migration from awake `cpu0` skips deep-suspended peer CPUs (`cpu1 | cpu2`).
        state.soft_affinity = CPU_MASK_ALL;
        let demand_candidates =
            effective_cpu_mask_avoiding_deep_suspend(&state, active_mask, cpu1 | cpu2) & !cpu0;
        unittest::expect_eq!(demand_candidates, 0);

        // `set_cpu_affinity` (`target_cpu_mask_avoiding_deep_suspend`):
        // - Setting soft affinity to deep-suspended `cpu1` keeps awake `cpu0` in the target mask.
        state.hard_affinity = CPU_MASK_ALL;
        state.soft_affinity = cpu1;
        let target = target_cpu_mask_avoiding_deep_suspend(&state, active_mask, 4, cpu1);
        unittest::expect_true!((target & cpu0) != 0);

        // - Widening hard affinity for a thread sitting on deep-suspended `cpu1` drops `cpu1` from
        //   the target mask so it migrates to an awake CPU instead of staying stranded.
        state.hard_affinity = cpu0 | cpu1;
        state.soft_affinity = CPU_MASK_ALL;
        let target = target_cpu_mask_avoiding_deep_suspend(&state, active_mask, 4, cpu1);
        unittest::expect_eq!(target, cpu0);

        // - Remaining hard-pinned solely to deep-suspended `cpu1` keeps `cpu1` in the target mask.
        state.hard_affinity = cpu1;
        let target = target_cpu_mask_avoiding_deep_suspend(&state, active_mask, 4, cpu1);
        unittest::expect_eq!(target, cpu1);
    }

    /// Verifies `lookup_cpu_idle_placement_info` across topology, race, and config edge cases.
    #[test]
    fn test_lookup_cpu_idle_placement_info() {
        macro_rules! expect_idle_info {
            ($actual:expr, $expected_ns:expr, $expected_deep:expr $(,)?) => {{
                let actual: IdlePlacementInfo = $actual;
                unittest::expect_eq!(actual.exit_latency_ns.raw_value(), $expected_ns);
                unittest::expect_eq!(actual.scope_in_deep_idle as u8, ($expected_deep) as u8);
            }};
        }

        let mid_cpu: CpuNum = 0;
        let big_cpu: CpuNum = 1;
        let extra_cpu: CpuNum = 2;
        let mid_mask = cpu_num_to_mask(mid_cpu);
        let big_mask = cpu_num_to_mask(big_cpu);
        let extra_mask = cpu_num_to_mask(extra_cpu);
        let both_mask = mid_mask | big_mask;
        let domain_set = unittest::unwrap_ok!(make_cross_domain_cluster_set(mid_cpu, big_cpu));

        // Empty `PowerDomainSet` or unregistered candidate CPU returns `ZERO`.
        expect_idle_info!(
            lookup_cpu_idle_placement_info(
                &PowerDomainSet::new(),
                big_cpu,
                both_mask,
                both_mask,
                |_| CpuIdleState::Idle(2),
            ),
            0,
            false,
        );
        expect_idle_info!(
            lookup_cpu_idle_placement_info(
                &domain_set,
                extra_cpu,
                both_mask | extra_mask,
                both_mask | extra_mask,
                |_| CpuIdleState::Idle(2),
            ),
            0,
            false,
        );

        // Race windows between `IDLE_SCHEDULERS` and `PerCpu::cpu_idle_state`:
        // 1. Marked in `idle_mask` before entering `CpuIdleState::Idle(_)`: `ZERO`.
        expect_idle_info!(
            lookup_cpu_idle_placement_info(&domain_set, big_cpu, both_mask, both_mask, |_| {
                CpuIdleState::Active
            }),
            0,
            false,
        );
        // 2. Removed from `idle_mask` before waking CPU clears `CpuIdleState::Idle(_)`: `ZERO`.
        expect_idle_info!(
            lookup_cpu_idle_placement_info(&domain_set, big_cpu, both_mask, 0, |_| {
                CpuIdleState::Idle(2)
            }),
            0,
            false,
        );

        // WFI (`Idle(0)`): 0 exit latency, not in deep idle.
        expect_idle_info!(
            lookup_cpu_idle_placement_info(&domain_set, big_cpu, both_mask, big_mask, |c| {
                if c == big_cpu { CpuIdleState::Idle(0) } else { CpuIdleState::Active }
            }),
            0,
            false,
        );

        // `big_cpu` requested cluster C3 (`Idle(2)`), while active peer `mid_cpu` fails one of the
        // three cluster-C3 checks independently (excluded from `idle_mask` with `Idle(2)` slot,
        // included in `idle_mask` with `Active` slot, or in per-core C2 `Idle(1)`), or `big_cpu`
        // itself is deactivating (`active_mask = mid_mask`): demotes to per-core `big-c2` (250 us).
        expect_idle_info!(
            lookup_cpu_idle_placement_info(&domain_set, big_cpu, both_mask, big_mask, |_| {
                CpuIdleState::Idle(2)
            }),
            250_000,
            false,
        );
        expect_idle_info!(
            lookup_cpu_idle_placement_info(&domain_set, big_cpu, both_mask, both_mask, |c| {
                if c == big_cpu { CpuIdleState::Idle(2) } else { CpuIdleState::Active }
            }),
            250_000,
            false,
        );
        expect_idle_info!(
            lookup_cpu_idle_placement_info(&domain_set, big_cpu, both_mask, both_mask, |c| {
                if c == big_cpu { CpuIdleState::Idle(2) } else { CpuIdleState::Idle(1) }
            }),
            250_000,
            false,
        );
        expect_idle_info!(
            lookup_cpu_idle_placement_info(&domain_set, big_cpu, mid_mask, both_mask, |_| {
                CpuIdleState::Idle(2)
            }),
            250_000,
            false,
        );

        // Both active peers in cluster C3 (`Idle(2)`), and out-of-bounds `Idle(u8::MAX)` clamping
        // to deepest state: full cluster C3 (553 us, `true`).
        for entered in [2u8, u8::MAX] {
            expect_idle_info!(
                lookup_cpu_idle_placement_info(&domain_set, big_cpu, both_mask, both_mask, |_| {
                    CpuIdleState::Idle(entered)
                }),
                553_000,
                true,
            );
        }

        // Offline scope peer (`active_mask = big_mask`, `mid_cpu` offline and `Active`): the
        // remaining active subset of `cluster_mask` satisfies cluster C3 (`553 us`, `true`).
        expect_idle_info!(
            lookup_cpu_idle_placement_info(&domain_set, big_cpu, big_mask, big_mask, |c| {
                if c == big_cpu { CpuIdleState::Idle(2) } else { CpuIdleState::Active }
            }),
            553_000,
            true,
        );

        // Deep-suspended scope peer (`mid_cpu` in `DeepSuspend`, still present in `active_mask`):
        // treated like an offline peer so `big_cpu` still reports cluster C3 (`553 us`, `true`),
        // whether or not `mid_cpu`'s bit is set in `idle_mask`.
        for idle_mask in [both_mask, big_mask] {
            expect_idle_info!(
                lookup_cpu_idle_placement_info(&domain_set, big_cpu, both_mask, idle_mask, |c| {
                    if c == big_cpu { CpuIdleState::Idle(2) } else { CpuIdleState::DeepSuspend }
                }),
                553_000,
                true,
            );
        }

        // Candidate CPU itself in `DeepSuspend`: `entered_idle_states` returns `None` -> `ZERO`.
        expect_idle_info!(
            lookup_cpu_idle_placement_info(&domain_set, big_cpu, both_mask, both_mask, |_| {
                CpuIdleState::DeepSuspend
            }),
            0,
            false,
        );

        // Registered domain with empty `idle_states: &[]` returns `ZERO`.
        let empty_set = unittest::unwrap_ok!(make_single_domain_idle_set(big_cpu, &[]));
        expect_idle_info!(
            lookup_cpu_idle_placement_info(&empty_set, big_cpu, big_mask, big_mask, |_| {
                CpuIdleState::Idle(0)
            }),
            0,
            false,
        );

        // Single-CPU explicit self `scope_cpu_mask == big_mask` and `ClockGated` multi-CPU scope
        // both keep `scope_in_deep_idle == false` (shared cluster cache is still warm).
        let self_scope_c2 = [
            IdlePowerStateConfig::ARM_WFI,
            IdlePowerStateConfig {
                power_model: IdlePowerModel::PowerGated { residual_power_nw: 0 },
                flags: IdleStateFlags::LOCAL_TIMER_STOPS,
                min_residency_ns: 3_000_000,
                entry_latency_ns: 100_000,
                exit_latency_ns: 250_000,
                scope_cpu_mask: big_mask as u64,
                control_interface: ControlInterface::ArmPsci,
                control_argument: 1,
                diagnostic_name: "self-scope-c2",
            },
        ];
        let self_scope_set =
            unittest::unwrap_ok!(make_single_domain_idle_set(big_cpu, &self_scope_c2));
        expect_idle_info!(
            lookup_cpu_idle_placement_info(&self_scope_set, big_cpu, big_mask, big_mask, |_| {
                CpuIdleState::Idle(1)
            }),
            250_000,
            false,
        );

        let clock_gated_cluster = [IdlePowerStateConfig {
            power_model: IdlePowerModel::ClockGated,
            flags: IdleStateFlags::empty(),
            min_residency_ns: 100_000,
            entry_latency_ns: 5_000,
            exit_latency_ns: 15_000,
            scope_cpu_mask: both_mask as u64,
            control_interface: ControlInterface::ArmWfi,
            control_argument: 0,
            diagnostic_name: "cluster-clk-gate",
        }];
        let big_c3_states = [
            clock_gated_cluster[0],
            IdlePowerStateConfig {
                power_model: IdlePowerModel::PowerGated { residual_power_nw: 0 },
                flags: IdleStateFlags::LOCAL_TIMER_STOPS,
                min_residency_ns: 10_000_000,
                entry_latency_ns: 200_000,
                exit_latency_ns: 553_000,
                scope_cpu_mask: both_mask as u64,
                control_interface: ControlInterface::ArmPsci,
                control_argument: 2,
                diagnostic_name: "cluster-c3",
            },
        ];
        let mixed_clk_set = unittest::unwrap_ok!(make_two_domain_idle_set(
            mid_cpu,
            &clock_gated_cluster,
            big_cpu,
            &big_c3_states,
        ));
        // `mid_cpu` in `ClockGated` cluster state does not satisfy `big_cpu`'s `PowerGated` C3,
        // falling back to `ClockGated` `(15_000, false)`.
        expect_idle_info!(
            lookup_cpu_idle_placement_info(&mixed_clk_set, big_cpu, both_mask, both_mask, |c| {
                if c == big_cpu { CpuIdleState::Idle(1) } else { CpuIdleState::Idle(0) }
            }),
            15_000,
            false,
        );
        // When `mid_cpu` is awake (`idle_mask = big_mask`), neither multi-CPU state in
        // `big_c3_states` is satisfied, exhausting the reverse walk to `IdlePlacementInfo::ZERO`.
        expect_idle_info!(
            lookup_cpu_idle_placement_info(&mixed_clk_set, big_cpu, both_mask, big_mask, |_| {
                CpuIdleState::Idle(1)
            }),
            0,
            false,
        );

        // Non-empty idle-state tables without a leading `ClockGated` baseline `WFI` are rejected
        // by `EnergyModel::create_from_config`; verify rejection, then exercise unregistered
        // active peers and proper-subset/superset `PowerGated` scopes on valid `WFI`-rooted tables.
        let pkg_cluster_with_wfi = [
            IdlePowerStateConfig::ARM_WFI,
            IdlePowerStateConfig {
                power_model: IdlePowerModel::PowerGated { residual_power_nw: 0 },
                flags: IdleStateFlags::LOCAL_TIMER_STOPS,
                min_residency_ns: 3_000_000,
                entry_latency_ns: 100_000,
                exit_latency_ns: 250_000,
                scope_cpu_mask: 0,
                control_interface: ControlInterface::ArmPsci,
                control_argument: 1,
                diagnostic_name: "c2",
            },
            IdlePowerStateConfig {
                power_model: IdlePowerModel::PowerGated { residual_power_nw: 0 },
                flags: IdleStateFlags::LOCAL_TIMER_STOPS,
                min_residency_ns: 10_000_000,
                entry_latency_ns: 200_000,
                exit_latency_ns: 553_000,
                scope_cpu_mask: (both_mask | extra_mask) as u64,
                control_interface: ControlInterface::ArmPsci,
                control_argument: 2,
                diagnostic_name: "pkg-c3",
            },
        ];
        let mid_wfi_and_pkg = [IdlePowerStateConfig::ARM_WFI, pkg_cluster_with_wfi[2]];
        unittest::expect_err!(
            make_two_domain_idle_set(
                mid_cpu,
                &pkg_cluster_with_wfi[2..],
                big_cpu,
                &pkg_cluster_with_wfi,
            ),
            Status::INVALID_ARGS
        );
        unittest::expect_err!(
            make_two_domain_idle_set(
                mid_cpu,
                &mid_wfi_and_pkg,
                big_cpu,
                &pkg_cluster_with_wfi[1..],
            ),
            Status::INVALID_ARGS
        );
        let pkg_set = unittest::unwrap_ok!(make_two_domain_idle_set(
            mid_cpu,
            &mid_wfi_and_pkg,
            big_cpu,
            &pkg_cluster_with_wfi,
        ));
        // Candidate `Idle(0)` (`ARM_WFI`) returns `ZERO`.
        expect_idle_info!(
            lookup_cpu_idle_placement_info(&pkg_set, big_cpu, both_mask, both_mask, |_| {
                CpuIdleState::Idle(0)
            }),
            0,
            false,
        );
        // Peer `mid_cpu` in `Idle(0)` (`ARM_WFI`) rejects `pkg-c3` and demotes `big_cpu`
        // (`Idle(2)`) to `c2` `(250_000, false)`.
        expect_idle_info!(
            lookup_cpu_idle_placement_info(&pkg_set, big_cpu, both_mask, both_mask, |c| {
                if c == big_cpu { CpuIdleState::Idle(2) } else { CpuIdleState::Idle(0) }
            }),
            250_000,
            false,
        );
        // Unregistered active peer `extra_cpu` in `active_mask` also rejects `pkg-c3` `(250_000)`.
        expect_idle_info!(
            lookup_cpu_idle_placement_info(
                &pkg_set,
                big_cpu,
                both_mask | extra_mask,
                both_mask | extra_mask,
                |c| if c == big_cpu { CpuIdleState::Idle(2) } else { CpuIdleState::Idle(1) },
            ),
            250_000,
            false,
        );
        // Registered peer `mid_cpu` in a non-zero proper-subset `PowerGated` scope (`both_mask`)
        // does not cover `big_cpu`'s wider `pkg-c3` scope (`both_mask | extra_mask` with
        // `extra_cpu` offline), failing `(peer_state.scope_cpu_mask() & required_scope) !=
        // required_scope` and demoting `big_cpu` to per-core `c2` `(250_000, false)`.
        let mid_wfi_and_subset = [
            IdlePowerStateConfig::ARM_WFI,
            IdlePowerStateConfig {
                scope_cpu_mask: both_mask as u64,
                diagnostic_name: "cluster-c3-subset",
                ..pkg_cluster_with_wfi[2]
            },
        ];
        let subset_with_wfi_set = unittest::unwrap_ok!(make_two_domain_idle_set(
            mid_cpu,
            &mid_wfi_and_subset,
            big_cpu,
            &pkg_cluster_with_wfi,
        ));
        expect_idle_info!(
            lookup_cpu_idle_placement_info(
                &subset_with_wfi_set,
                big_cpu,
                both_mask,
                both_mask,
                |c| if c == big_cpu { CpuIdleState::Idle(2) } else { CpuIdleState::Idle(1) },
            ),
            250_000,
            false,
        );
        // Conversely, registered peer `big_cpu` in a wider proper-superset `PowerGated` scope
        // (`pkg-c3`, `both_mask | extra_mask`) covers `mid_cpu`'s narrower `cluster-c3-subset`
        // (`both_mask`), satisfying `(peer_state.scope_cpu_mask() & required_scope) ==
        // required_scope`.
        expect_idle_info!(
            lookup_cpu_idle_placement_info(
                &subset_with_wfi_set,
                mid_cpu,
                both_mask,
                both_mask,
                |c| if c == big_cpu { CpuIdleState::Idle(2) } else { CpuIdleState::Idle(1) },
            ),
            553_000,
            true,
        );

        // Two-level coordinated `PowerGated` hierarchy (inner 2-CPU cluster scope under a 3-CPU
        // outer package scope): when `extra_cpu` is awake while `mid_cpu` and `big_cpu` are in
        // their cluster/package states, `big_cpu` demotes to the satisfied inner cluster scope
        // while keeping `scope_in_deep_idle == true`.
        let big_two_level_scopes = [
            IdlePowerStateConfig::ARM_WFI,
            IdlePowerStateConfig {
                min_residency_ns: 3_000_000,
                exit_latency_ns: 250_000,
                scope_cpu_mask: both_mask as u64,
                diagnostic_name: "cluster-c3-inner",
                ..pkg_cluster_with_wfi[2]
            },
            pkg_cluster_with_wfi[2],
        ];
        let two_level_set = unittest::unwrap_ok!(make_two_domain_idle_set(
            mid_cpu,
            &mid_wfi_and_subset,
            big_cpu,
            &big_two_level_scopes,
        ));
        expect_idle_info!(
            lookup_cpu_idle_placement_info(
                &two_level_set,
                big_cpu,
                both_mask | extra_mask,
                both_mask,
                |c| {
                    if c == big_cpu {
                        CpuIdleState::Idle(2)
                    } else if c == mid_cpu {
                        CpuIdleState::Idle(1)
                    } else {
                        CpuIdleState::Active
                    }
                },
            ),
            250_000,
            true,
        );

        // Registered active scope peer with an empty idle table never satisfies a coordinated
        // scope (`entered_idle_states` returns `None` at `idle_states.first()?`).
        let empty_peer_set = unittest::unwrap_ok!(make_two_domain_idle_set(
            mid_cpu,
            &[],
            big_cpu,
            &pkg_cluster_with_wfi,
        ));
        expect_idle_info!(
            lookup_cpu_idle_placement_info(&empty_peer_set, big_cpu, both_mask, both_mask, |c| {
                if c == big_cpu { CpuIdleState::Idle(2) } else { CpuIdleState::Idle(1) }
            },),
            250_000,
            false,
        );
    }

    /// Verifies `CandidatePlacement` accounts for `idle_exit_latency_ns` and `scope_in_deep_idle`.
    #[test]
    fn test_candidate_placement_idle_exit_latency_and_deep_idle() {
        let w = unit_weight();
        let none = SchedWeight::from_raw(0);
        let demand = fair_demand(0, true);

        // Intra-cluster comparison: CPU 1 (`last_cpu`, cluster 0) is asleep in C2 (274 us exit
        // latency), while sibling CPU 0 in cluster 0 is in WFI (0 exit latency). Under all four
        // policies, CPU 1 does not terminate the search early (`!is_sufficient`) and the WFI
        // sibling beats it.
        let mut home_c2 = candidate(&demand, 1, 0, true, ONE, 0, 0, none);
        home_c2.idle_exit_latency_ns = sched_us(274);
        let home_wfi = candidate(&demand, 0, 0, true, ONE, 0, 0, none);
        for policy in [Cluster, Idle, Headroom, QueueTime] {
            unittest::expect_false!(home_c2.is_sufficient_with_policy(&demand, policy));
            unittest::expect_true!(home_wfi.is_sufficient_with_policy(&demand, policy));
            unittest::expect_true!(home_wfi.is_better_than_with_policy(&home_c2, &demand, policy));
            unittest::expect_false!(home_c2.is_better_than_with_policy(&home_wfi, &demand, policy));
        }

        // Under `Idle`/`Cluster`/`Headroom`, `idle_exit_latency_ns` precedes `fair_headroom`: a
        // lower-capacity WFI candidate (0.8) beats a higher-capacity C2 candidate (1.0) at equal
        // zero deficit and equal power.
        let home_wfi_smaller = candidate(&demand, 0, 0, true, ONE * 8 / 10, 0, 0, none);
        for policy in [Cluster, Idle, Headroom] {
            unittest::expect_true!(
                home_wfi_smaller.is_better_than_with_policy(&home_c2, &demand, policy)
            );
            unittest::expect_false!(home_c2.is_better_than_with_policy(
                &home_wfi_smaller,
                &demand,
                policy
            ));
        }

        // Exact `SHALLOW_IDLE_EXIT_LATENCY_THRESHOLD` (under `Cluster`/`Idle`/`Headroom`) and
        // `INTRA_CLUSTER_THRESHOLD` (under `QueueTime`) boundaries (both currently 25 us), plus
        // unmasking `has_warm_cluster_affinity()` when `is_shallow_idle()` is true (10 us) on a
        // cold domain.
        let mut home_at_shallow = home_wfi;
        home_at_shallow.idle_exit_latency_ns = SHALLOW_IDLE_EXIT_LATENCY_THRESHOLD;
        let mut home_over_shallow = home_wfi;
        home_over_shallow.idle_exit_latency_ns = SHALLOW_IDLE_EXIT_LATENCY_THRESHOLD + sched_ns(1);
        for policy in [Cluster, Idle, Headroom] {
            unittest::expect_true!(home_at_shallow.is_sufficient_with_policy(&demand, policy));
            unittest::expect_false!(home_over_shallow.is_sufficient_with_policy(&demand, policy));
        }
        let mut home_at_queue_intra = home_wfi;
        home_at_queue_intra.idle_exit_latency_ns = INTRA_CLUSTER_THRESHOLD;
        let mut home_over_queue_intra = home_wfi;
        home_over_queue_intra.idle_exit_latency_ns = INTRA_CLUSTER_THRESHOLD + sched_ns(1);
        unittest::expect_true!(home_at_queue_intra.is_sufficient_with_policy(&demand, QueueTime));
        unittest::expect_false!(
            home_over_queue_intra.is_sufficient_with_policy(&demand, QueueTime)
        );
        let mut home_shallow_cold = home_wfi;
        home_shallow_cold.idle_exit_latency_ns = sched_us(10);
        home_shallow_cold.scope_in_deep_idle = true;
        for policy in [Cluster, Idle, Headroom] {
            unittest::expect_false!(home_shallow_cold.is_sufficient_with_policy(&demand, policy));
        }
        // `QueueTime` stops on any unloaded CPU regardless of cluster warmth.
        unittest::expect_true!(home_shallow_cold.is_sufficient_with_policy(&demand, QueueTime));

        // Under `QueueTime`, a busy sibling in the same cluster with 100 us queued (0 exit
        // latency) beats `home_c2` (0 queued, 274 us exit latency), whereas under `Cluster`,
        // `Idle`, and `Headroom` any idle sibling (`home_c2`) still ranks ahead of a busy sibling.
        // Idle candidates always keep `queue_time_ns == 0` even when `fair_utilization` holds
        // blocked threads' deferred `variable_reservation_cache` reservations (whether
        // `fair_weight_total` is zero or non-zero).
        let home_busy_100 = candidate(&demand, 0, 0, false, ONE, 0, ONE / 100, w);
        unittest::expect_true!(near(
            home_busy_100.queue_time_ns.raw_value(),
            sched_us(100).raw_value()
        ));
        unittest::expect_true!(
            home_busy_100.is_better_than_with_policy(&home_c2, &demand, QueueTime)
        );
        unittest::expect_false!(home_c2.is_better_than_with_policy(
            &home_busy_100,
            &demand,
            QueueTime
        ));
        for policy in [Cluster, Idle, Headroom] {
            unittest::expect_true!(home_c2.is_better_than_with_policy(
                &home_busy_100,
                &demand,
                policy
            ));
            unittest::expect_false!(
                home_busy_100.is_better_than_with_policy(&home_c2, &demand, policy)
            );
        }
        let home_idle_reserved_only = candidate(&demand, 0, 0, true, ONE, 0, ONE / 100, none);
        unittest::expect_eq!(home_idle_reserved_only.queue_time_ns.raw_value(), 0);
        let mut home_idle_with_weight = candidate(&demand, 0, 0, true, ONE, 0, ONE / 100, w);
        home_idle_with_weight.idle_exit_latency_ns = sched_us(180);
        unittest::expect_eq!(home_idle_with_weight.queue_time_ns.raw_value(), 0);
        unittest::expect_eq!(
            home_idle_with_weight.effective_queue_time_ns().raw_value(),
            sched_us(180).raw_value()
        );
        let foreign_wfi = candidate(&demand, 2, 1, true, ONE, 0, 0, none);
        let home_busy_280 = candidate(&demand, 0, 0, false, ONE, 0, ONE * 28 / 1_000, w);
        unittest::expect_true!(foreign_wfi.is_better_than_with_policy(
            &home_busy_280,
            &demand,
            QueueTime,
        ));

        // Exact `INTER_CLUSTER_THRESHOLD` boundary (250 us keeps warm home cluster under
        // `QueueTime`; 250 us + 1 ns leaves for `foreign_wfi`).
        let mut home_at_inter = candidate(&demand, 1, 0, true, ONE, 0, 0, none);
        home_at_inter.idle_exit_latency_ns = INTER_CLUSTER_THRESHOLD;
        let mut home_over_inter = home_at_inter;
        home_over_inter.idle_exit_latency_ns = INTER_CLUSTER_THRESHOLD + sched_ns(1);
        unittest::expect_true!(home_at_inter.is_better_than_with_policy(
            &foreign_wfi,
            &demand,
            QueueTime,
        ));
        unittest::expect_true!(foreign_wfi.is_better_than_with_policy(
            &home_over_inter,
            &demand,
            QueueTime,
        ));

        // Control case isolating `scope_in_deep_idle` at identical 180 us exit latency (below
        // `INTER_CLUSTER_THRESHOLD` = 250 us): when `scope_in_deep_idle` is false (warm cluster
        // cache), the home cluster retains affinity against a foreign WFI CPU; flipping only
        // `scope_in_deep_idle` to true waives cold cluster affinity so the foreign WFI CPU wins.
        let mut home_warm_180 = candidate(&demand, 1, 0, true, ONE, 0, 0, none);
        home_warm_180.idle_exit_latency_ns = sched_us(180);
        home_warm_180.scope_in_deep_idle = false;
        let mut home_cold_180 = home_warm_180;
        home_cold_180.scope_in_deep_idle = true;

        for policy in [Cluster, Idle, Headroom, QueueTime] {
            unittest::expect_false!(foreign_wfi.is_better_than_with_policy(
                &home_warm_180,
                &demand,
                policy,
            ));
            unittest::expect_true!(home_warm_180.is_better_than_with_policy(
                &foreign_wfi,
                &demand,
                policy,
            ));
            unittest::expect_true!(foreign_wfi.is_better_than_with_policy(
                &home_cold_180,
                &demand,
                policy,
            ));
            unittest::expect_false!(home_cold_180.is_better_than_with_policy(
                &foreign_wfi,
                &demand,
                policy,
            ));
        }

        // Equal effective queue time above `INTER_CLUSTER_THRESHOLD` (300 us) under `QueueTime`:
        // warm home cluster still breaks the tie over a foreign cluster, whereas cold deep-idle
        // home cluster waives the tie-breaker.
        let mut home_warm_300 = candidate(&demand, 1, 0, true, ONE, 0, 0, none);
        home_warm_300.idle_exit_latency_ns = sched_us(300);
        let mut home_cold_300 = home_warm_300;
        home_cold_300.scope_in_deep_idle = true;
        let mut foreign_300 = candidate(&demand, 2, 1, true, ONE, 0, 0, none);
        foreign_300.idle_exit_latency_ns = sched_us(300);
        unittest::expect_true!(home_warm_300.is_better_than_with_policy(
            &foreign_300,
            &demand,
            QueueTime,
        ));
        unittest::expect_false!(home_cold_300.is_better_than_with_policy(
            &foreign_300,
            &demand,
            QueueTime,
        ));
        unittest::expect_false!(foreign_300.is_better_than_with_policy(
            &home_cold_300,
            &demand,
            QueueTime,
        ));

        // Capacity and power cost still govern cross-cluster placement when the home cluster is
        // in coordinated deep idle (`scope_in_deep_idle = true`): a light thread (0.1) on a cold
        // low-power home cluster (100 nW) is not migrated onto a higher-power awake big core
        // (800 nW) under `Idle`/`Cluster`/`Headroom` (while latency-first `QueueTime` prefers the
        // 0-delay awake core), whereas a heavy thread (0.5 > 0.4 little capacity) still migrates
        // on `deficit` under every policy.
        let light = fair_demand(ONE / 10, true);
        let mut cold_little = candidate(&light, 1, 0, true, ONE * 4 / 10, 0, 0, none);
        cold_little.idle_exit_latency_ns = sched_us(500);
        cold_little.scope_in_deep_idle = true;
        cold_little.estimated_power_delta_nw = 100;
        let mut awake_big = candidate(&light, 7, 2, true, ONE, 0, 0, none);
        awake_big.estimated_power_delta_nw = 800;
        for policy in [Cluster, Idle, Headroom] {
            unittest::expect_true!(
                cold_little.is_better_than_with_policy(&awake_big, &light, policy)
            );
            unittest::expect_false!(awake_big.is_better_than_with_policy(
                &cold_little,
                &light,
                policy,
            ));
        }
        unittest::expect_true!(awake_big.is_better_than_with_policy(
            &cold_little,
            &light,
            QueueTime
        ));
        unittest::expect_false!(
            cold_little.is_better_than_with_policy(&awake_big, &light, QueueTime)
        );
        // Conversely, a warm higher-power home cluster beats a lower-power foreign cluster,
        // whereas waiving cold cluster affinity (`scope_in_deep_idle = true`) lets the
        // lower-power foreign cluster win even with higher exit latency.
        let mut warm_big_home = candidate(&light, 1, 0, true, ONE, 0, 0, none);
        warm_big_home.estimated_power_delta_nw = 800;
        let mut cold_big_home = warm_big_home;
        cold_big_home.scope_in_deep_idle = true;
        let mut foreign_little_c3 = candidate(&light, 7, 2, true, ONE * 4 / 10, 0, 0, none);
        foreign_little_c3.idle_exit_latency_ns = sched_us(500);
        foreign_little_c3.estimated_power_delta_nw = 100;
        for policy in [Cluster, Idle, Headroom] {
            unittest::expect_true!(warm_big_home.is_better_than_with_policy(
                &foreign_little_c3,
                &light,
                policy
            ));
            unittest::expect_false!(foreign_little_c3.is_better_than_with_policy(
                &warm_big_home,
                &light,
                policy
            ));
            unittest::expect_true!(foreign_little_c3.is_better_than_with_policy(
                &cold_big_home,
                &light,
                policy
            ));
            unittest::expect_false!(cold_big_home.is_better_than_with_policy(
                &foreign_little_c3,
                &light,
                policy
            ));
        }

        let heavy = fair_demand(ONE / 2, true);
        let mut cold_little_heavy = candidate(&heavy, 1, 0, true, ONE * 4 / 10, 0, 0, none);
        cold_little_heavy.idle_exit_latency_ns = sched_us(500);
        cold_little_heavy.scope_in_deep_idle = true;
        cold_little_heavy.estimated_power_delta_nw = 100;
        let mut awake_big_heavy = candidate(&heavy, 7, 2, true, ONE, 0, 0, none);
        awake_big_heavy.estimated_power_delta_nw = 800;
        for policy in [Cluster, Idle, Headroom, QueueTime] {
            unittest::expect_true!(awake_big_heavy.is_better_than_with_policy(
                &cold_little_heavy,
                &heavy,
                policy,
            ));
        }
    }

    /// Verifies deadline placement accounts for `idle_exit_latency_ns` and wake affinity.
    #[test]
    fn test_deadline_placement_idle_exit_latency() {
        let w = unit_weight();
        let none = SchedWeight::from_raw(0);
        // Exact `SHALLOW_IDLE_EXIT_LATENCY_THRESHOLD` boundary on `runs_at_once` and
        // `is_sufficient`; shallow-idle (10 us) `last_cpu` stays sticky against a foreign 0 ns WFI
        // CPU and reclaims `last_cpu` over a 5 us foreign shallow-idle CPU at equal non-zero power
        // when `deadline_wake_affinity` is enabled; wake-affine fair-busy `last_cpu` and WFI beat
        // C2/C3; C2 beats C3; and C3 still beats preempting a non-affine fair-busy CPU.
        let dl = ThreadDemand {
            is_fair: false,
            deadline_wake_affinity: true,
            woken_thread_utilization: SchedUtilization::from_raw(ONE / 10),
            ..fair_demand(0, true)
        };
        let dl_no_affinity = ThreadDemand { deadline_wake_affinity: false, ..dl };
        let mut dl_at_shallow = candidate(&dl, 1, 0, true, ONE, 0, 0, none);
        dl_at_shallow.idle_exit_latency_ns = SHALLOW_IDLE_EXIT_LATENCY_THRESHOLD;
        let mut dl_over_shallow = dl_at_shallow;
        dl_over_shallow.idle_exit_latency_ns = SHALLOW_IDLE_EXIT_LATENCY_THRESHOLD + sched_ns(1);
        unittest::expect_true!(dl_at_shallow.runs_at_once(&dl));
        unittest::expect_true!(dl_at_shallow.is_sufficient(&dl));
        unittest::expect_false!(dl_over_shallow.runs_at_once(&dl));
        unittest::expect_false!(dl_over_shallow.is_sufficient(&dl));

        let mut dl_last_shallow_10 = candidate(&dl, 1, 0, true, ONE, 0, 0, none);
        dl_last_shallow_10.idle_exit_latency_ns = sched_us(10);
        dl_last_shallow_10.estimated_power_delta_nw = 200;
        let mut dl_foreign_shallow_5 = candidate(&dl, 2, 1, true, ONE, 0, 0, none);
        dl_foreign_shallow_5.idle_exit_latency_ns = sched_us(5);
        dl_foreign_shallow_5.estimated_power_delta_nw = 200;
        let mut dl_foreign_wfi_200 = candidate(&dl, 3, 1, true, ONE, 0, 0, none);
        dl_foreign_wfi_200.estimated_power_delta_nw = 200;
        unittest::expect_false!(dl_foreign_wfi_200.is_better_than(&dl_last_shallow_10, &dl));
        unittest::expect_true!(dl_last_shallow_10.is_better_than(&dl_foreign_shallow_5, &dl));
        unittest::expect_true!(dl_foreign_wfi_200.is_better_than(&dl_foreign_shallow_5, &dl));
        unittest::expect_true!(
            dl_foreign_wfi_200.is_better_than(&dl_last_shallow_10, &dl_no_affinity)
        );

        unittest::expect_false!(dl_foreign_wfi_200.is_sufficient(&dl));
        let mut dl_low_power_c3 = candidate(&dl, 2, 1, true, ONE, 0, 0, none);
        dl_low_power_c3.idle_exit_latency_ns = sched_us(553);
        dl_low_power_c3.estimated_power_delta_nw = 100;
        unittest::expect_true!(dl_low_power_c3.is_better_than(&dl_foreign_wfi_200, &dl));
        unittest::expect_false!(dl_foreign_wfi_200.is_better_than(&dl_low_power_c3, &dl));

        let dl_last_fair_busy = candidate(&dl, 1, 0, false, ONE, 0, ONE / 4, w);
        let mut dl_last_c2 = candidate(&dl, 1, 0, true, ONE, 0, 0, none);
        dl_last_c2.idle_exit_latency_ns = sched_us(274);
        let mut dl_other_c3 = candidate(&dl, 2, 1, true, ONE, 0, 0, none);
        dl_other_c3.idle_exit_latency_ns = sched_us(553);
        let mut dl_other_c3_reserved = candidate(&dl, 5, 1, true, ONE, 0, ONE / 4, none);
        dl_other_c3_reserved.idle_exit_latency_ns = sched_us(553);
        let dl_other_wfi = candidate(&dl, 3, 1, true, ONE, 0, 0, none);
        let dl_other_fair_busy = candidate(&dl, 4, 1, false, ONE, 0, ONE / 4, w);
        unittest::expect_false!(dl_last_c2.runs_at_once(&dl));
        unittest::expect_true!(dl_last_fair_busy.runs_at_once(&dl));
        unittest::expect_true!(dl_other_wfi.runs_at_once(&dl));
        unittest::expect_false!(dl_other_fair_busy.runs_at_once(&dl));
        unittest::expect_false!(dl_last_c2.is_sufficient(&dl));
        unittest::expect_true!(dl_other_wfi.is_sufficient(&dl));
        unittest::expect_false!(dl_other_wfi.is_better_than(&dl_last_fair_busy, &dl));
        unittest::expect_true!(dl_other_wfi.is_better_than(&dl_last_fair_busy, &dl_no_affinity));
        unittest::expect_true!(dl_other_wfi.is_better_than(&dl_last_c2, &dl));
        unittest::expect_true!(dl_last_fair_busy.is_better_than(&dl_other_c3, &dl));
        unittest::expect_true!(dl_last_c2.is_better_than(&dl_other_c3, &dl));
        // `deadline_wake_affinity` does not zero `exit_tiebreak` once `last_cpu` is deep-idle
        // (`!runs_at_once`): a shallower deep-idle foreign CPU (C2) beats a deeper `last_cpu` (C3).
        let mut dl_last_c3 = candidate(&dl, 1, 0, true, ONE, 0, 0, none);
        dl_last_c3.idle_exit_latency_ns = sched_us(553);
        let mut dl_other_c2 = candidate(&dl, 2, 1, true, ONE, 0, 0, none);
        dl_other_c2.idle_exit_latency_ns = sched_us(274);
        unittest::expect_true!(dl_other_c2.is_better_than(&dl_last_c3, &dl));
        unittest::expect_false!(dl_last_c3.is_better_than(&dl_other_c2, &dl));
        unittest::expect_true!(dl_other_c3.is_better_than(&dl_other_c3_reserved, &dl));
        unittest::expect_false!(dl_other_c3_reserved.is_better_than(&dl_other_c3, &dl));
        unittest::expect_true!(dl_other_c3.is_better_than(&dl_other_fair_busy, &dl));
        unittest::expect_false!(dl_other_fair_busy.is_better_than(&dl_other_c3, &dl));

        // Among admissible equal-power candidates, `!runs_at_once` precedes `deadline_utilization`:
        // a shallow-idle WFI CPU with nonzero `deadline_utilization` (cached demand under power
        // level control, or throttled / newly enqueued deadline work while still in
        // `IDLE_SCHEDULERS` even without an energy model) beats both an unloaded C2/C3 CPU and an
        // unloaded non-affine fair-busy CPU, while `deadline_utilization` still prefers an unloaded
        // WFI CPU over a loaded WFI CPU (and an unloaded C3 CPU over a deadline-busy CPU), and
        // `deficit` still rejects an overfull WFI CPU.
        let dl_wfi_with_dl_load = candidate(&dl, 6, 1, true, ONE, ONE / 5, 0, none);
        let dl_busy_with_dl_load = candidate(&dl, 7, 1, false, ONE, ONE / 5, 0, none);
        let dl_wfi_overfull = candidate(&dl, 6, 1, true, ONE / 4, ONE / 5, 0, none);
        unittest::expect_true!(dl_wfi_with_dl_load.runs_at_once(&dl));
        unittest::expect_true!(dl_wfi_with_dl_load.is_better_than(&dl_last_c2, &dl));
        unittest::expect_false!(dl_last_c2.is_better_than(&dl_wfi_with_dl_load, &dl));
        unittest::expect_true!(dl_wfi_with_dl_load.is_better_than(&dl_other_c3, &dl));
        unittest::expect_false!(dl_other_c3.is_better_than(&dl_wfi_with_dl_load, &dl));
        unittest::expect_true!(dl_wfi_with_dl_load.is_better_than(&dl_other_fair_busy, &dl));
        unittest::expect_false!(dl_other_fair_busy.is_better_than(&dl_wfi_with_dl_load, &dl));
        unittest::expect_true!(dl_other_wfi.is_better_than(&dl_wfi_with_dl_load, &dl));
        unittest::expect_false!(dl_wfi_with_dl_load.is_better_than(&dl_other_wfi, &dl));
        unittest::expect_true!(dl_other_c3.is_better_than(&dl_busy_with_dl_load, &dl));
        unittest::expect_false!(dl_busy_with_dl_load.is_better_than(&dl_other_c3, &dl));
        unittest::expect_true!(dl_other_c3.is_better_than(&dl_wfi_overfull, &dl));
        unittest::expect_false!(dl_wfi_overfull.is_better_than(&dl_other_c3, &dl));

        // Opposing adjacent-tuple checks: `deadline_utilization` precedes `!(runs_at_once ||
        // is_idle)` (unloaded non-affine fair-busy beats a deep-idle C3 CPU with cached deadline
        // utilization), and `exit_tiebreak` precedes `fair_tiebreak` (C2 with deferred fair
        // utilization beats unloaded C3).
        let mut dl_c3_with_dl_load = candidate(&dl, 5, 1, true, ONE, ONE / 5, 0, none);
        dl_c3_with_dl_load.idle_exit_latency_ns = sched_us(553);
        let mut dl_c2_reserved = candidate(&dl, 5, 1, true, ONE, 0, ONE / 4, none);
        dl_c2_reserved.idle_exit_latency_ns = sched_us(274);
        unittest::expect_true!(dl_other_fair_busy.is_better_than(&dl_c3_with_dl_load, &dl));
        unittest::expect_false!(dl_c3_with_dl_load.is_better_than(&dl_other_fair_busy, &dl));
        unittest::expect_true!(dl_c2_reserved.is_better_than(&dl_other_c3, &dl));
        unittest::expect_false!(dl_other_c3.is_better_than(&dl_c2_reserved, &dl));
    }

    /// Verifies `apply_idle_and_power` across single-domain and multi-OPP paths.
    #[test]
    fn test_candidate_placement_apply_idle_and_power() {
        let mid_cpu: CpuNum = 0;
        let big_cpu: CpuNum = 1;
        let mid_mask = cpu_num_to_mask(mid_cpu);
        let big_mask = cpu_num_to_mask(big_cpu);
        let both_mask = mid_mask | big_mask;

        // Two active power levels on `big_cpu`:
        // - `opp0`: rate 0.5 (500 / 1000), active 250_000 nW -> cost = 500_000 nW/rate
        // - `opp1`: rate 1.0 (1000 / 1000), active 1_000_000 nW -> cost = 1_000_000 nW/rate
        let two_levels = [
            ActivePowerLevelConfig {
                options: 0,
                processing_rate: 500,
                frequency_khz: 0,
                active_power_nw: 250_000,
                static_power_nw: 50_000,
                control_interface: ControlInterface::CpuDriver,
                control_argument: 0,
                diagnostic_name: "opp0",
            },
            ActivePowerLevelConfig {
                options: 0,
                processing_rate: 1_000,
                frequency_khz: 0,
                active_power_nw: 1_000_000,
                static_power_nw: 100_000,
                control_interface: ControlInterface::CpuDriver,
                control_argument: 1,
                diagnostic_name: "opp1",
            },
        ];
        let idle_states = [
            IdlePowerStateConfig::ARM_WFI,
            IdlePowerStateConfig {
                power_model: IdlePowerModel::PowerGated { residual_power_nw: 0 },
                flags: IdleStateFlags::LOCAL_TIMER_STOPS,
                min_residency_ns: 10_000_000,
                entry_latency_ns: 200_000,
                exit_latency_ns: 553_000,
                scope_cpu_mask: both_mask as u64,
                control_interface: ControlInterface::ArmPsci,
                control_argument: 2,
                diagnostic_name: "cluster-c3",
            },
        ];
        let mid_cfg = PowerDomainConfig {
            domain_id: 0,
            cpu_mask: mid_mask as u64,
            active_levels: &two_levels,
            idle_states: &idle_states,
            active_transitions: &[],
        };
        let big_cfg = PowerDomainConfig {
            domain_id: 1,
            cpu_mask: big_mask as u64,
            active_levels: &two_levels,
            idle_states: &idle_states,
            active_transitions: &[],
        };
        let smp_cfg = PowerDomainConfig {
            domain_id: 0,
            cpu_mask: both_mask as u64,
            active_levels: &two_levels,
            idle_states: &idle_states,
            active_transitions: &[],
        };
        let smp_model = unittest::unwrap_ok!(EnergyModel::create_from_config(&smp_cfg, 1_000));
        let mid_model = unittest::unwrap_ok!(EnergyModel::create_from_config(&mid_cfg, 1_000));
        let big_model = unittest::unwrap_ok!(EnergyModel::create_from_config(&big_cfg, 1_000));
        let smp_dom =
            unittest::unwrap_ok!(PowerDomain::create_for_test(0, both_mask as u64, smp_model));
        let mid_dom =
            unittest::unwrap_ok!(PowerDomain::create_for_test(0, mid_mask as u64, mid_model));
        let big_dom =
            unittest::unwrap_ok!(PowerDomain::create_for_test(1, big_mask as u64, big_model));
        let single_set = unittest::unwrap_ok!(PowerDomainSet::create_for_test(smp_dom));
        let multi_set =
            unittest::unwrap_ok!(PowerDomainSet::create(&mut [Some(mid_dom), Some(big_dom)]));

        let demand = fair_demand(ONE / 4, true);
        let load_half_rate = CandidateLoad {
            processing_rate: SchedProcessingRate::from_raw(ONE / 2),
            max_processing_rate: SchedProcessingRate::from_raw(ONE),
            deadline_utilization: SchedUtilization::from_raw(0),
            fair_utilization: SchedUtilization::from_raw(0),
            fair_weight_total: SchedWeight::from_raw(0),
            woken_reservation_present: false,
        };

        // 1. Single-domain (`count() == 1`): skips energy delta (`0`), still populates C3 latency.
        let (mut cand_single, cur_single) =
            CandidatePlacement::project(big_cpu, 1, true, load_half_rate, &demand, false, TEST_NOW);
        cand_single.apply_idle_and_power(cur_single, &single_set, both_mask, both_mask, |_| {
            CpuIdleState::Idle(1)
        });
        unittest::expect_eq!(cand_single.estimated_power_delta_nw, 0);
        unittest::expect_eq!(cand_single.idle_exit_latency_ns.raw_value(), 553_000);
        unittest::expect_true!(cand_single.scope_in_deep_idle);

        // 2. Multi-domain non-oversubscribed (`new_required = 0.25 <= cpu_processing_rate = 0.5`):
        // `delta (0.25) * opp0_cost (500_000) == 125_000 nW`.
        let (mut cand_fit, cur_fit) =
            CandidatePlacement::project(big_cpu, 1, true, load_half_rate, &demand, false, TEST_NOW);
        cand_fit.apply_idle_and_power(cur_fit, &multi_set, both_mask, both_mask, |_| {
            CpuIdleState::Idle(1)
        });
        unittest::expect_eq!(cand_fit.estimated_power_delta_nw, 125_000);
        unittest::expect_eq!(cand_fit.idle_exit_latency_ns.raw_value(), 553_000);
        unittest::expect_true!(cand_fit.scope_in_deep_idle);

        // 3. Multi-domain oversubscribed OPP step-up (`cpu_processing_rate = 0.5`, existing fair
        // load `0.5` + `demand = 0.25` -> `new_required = 0.75 > 0.5` selects `opp1` at cost
        // `1_000_000`, with `domain_utilization = 0.5` registered via `PowerState`):
        // `(0.5 + 0.25) * 1_000_000 - 0.5 * 500_000 == 750_000 - 250_000 == 500_000 nW`.
        let mut ps = PowerState::new();
        ps.init_domain(unittest::unwrap_some!(multi_set.find_by_cpu_num(big_cpu)));
        ps.update_utilization(SchedUtilization::from_raw(ONE / 2));
        // `ps` shares `big_dom` with `multi_set`; this is the `domain_utilization` used below.
        unittest::expect_eq!(
            multi_set.lookup_total_normalized_utilization(big_cpu).raw_value(),
            ONE / 2
        );
        let load_oversub = CandidateLoad {
            fair_utilization: SchedUtilization::from_raw(ONE / 2),
            fair_weight_total: unit_weight(),
            ..load_half_rate
        };
        let (mut cand_step, cur_step) =
            CandidatePlacement::project(big_cpu, 1, false, load_oversub, &demand, false, TEST_NOW);
        cand_step
            .apply_idle_and_power(cur_step, &multi_set, both_mask, 0, |_| CpuIdleState::Active);
        unittest::expect_eq!(cand_step.estimated_power_delta_nw, 500_000);
        unittest::expect_eq!(cand_step.idle_exit_latency_ns.raw_value(), 0);
        unittest::expect_false!(cand_step.scope_in_deep_idle);

        // Zero required-rate delta on an already-oversubscribed domain (`0.75 > 0.5`) does not
        // charge the pending domain OPP step-up to a zero-demand wakeup.
        let zero_delta_demand = fair_demand(0, true);
        let load_already_oversub = CandidateLoad {
            fair_utilization: SchedUtilization::from_raw(ONE * 3 / 4),
            fair_weight_total: unit_weight(),
            ..load_half_rate
        };
        let (mut cand_zero_delta, cur_zero_delta) = CandidatePlacement::project(
            big_cpu,
            1,
            false,
            load_already_oversub,
            &zero_delta_demand,
            false,
            TEST_NOW,
        );
        cand_zero_delta.apply_idle_and_power(cur_zero_delta, &multi_set, both_mask, 0, |_| {
            CpuIdleState::Active
        });
        unittest::expect_eq!(cand_zero_delta.estimated_power_delta_nw, 0);
    }

    /// Verifies `ScopedCpuIdleState`, `snapshot_cpu_idle_states`, and `evaluate` on `curr_cpu_num()`.
    #[test]
    fn test_candidate_placement_evaluate_and_snapshot_cpu_idle_states() {
        let demand = fair_demand(ONE / 4, true);
        let (local_cpu, local_mask, eval_set, _irqd) = loop {
            let candidate_cpu = curr_cpu_num();
            let peer_cpu = if candidate_cpu == 0 { 1 } else { 0 };
            let set = unittest::unwrap_ok!(make_cross_domain_cluster_set(peer_cpu, candidate_cpu));
            let irqd = InterruptDisableGuard::new();
            if curr_cpu_num() == candidate_cpu {
                break (candidate_cpu, cpu_num_to_mask(candidate_cpu), set, irqd);
            }
            drop(irqd);
        };
        unittest::expect_true!(peek_cpu_idle_state(local_cpu) == CpuIdleState::Active);
        let active_snapshot = snapshot_cpu_idle_states(0, local_cpu);
        // SAFETY: `local_cpu` is `curr_cpu_num()` (`< PerCpu::processor_count()`).
        let eval = unsafe {
            CandidatePlacement::evaluate(
                local_cpu,
                &demand,
                &eval_set,
                false,
                local_mask,
                0,
                &active_snapshot,
            )
        };
        unittest::expect_eq!(eval.cpu, local_cpu);
        unittest::expect_eq!(eval.idle_exit_latency_ns.raw_value(), 0);
        unittest::expect_false!(eval.scope_in_deep_idle);
        // `evaluate` reads `local_cpu`'s live exported load, so `new_required` can take either
        // the fit or oversubscribed branch; both yield `0.25 * 1_000_000` because
        // `TEST_ACTIVE_LEVELS` has a single OPP (cost clamps to 1_000_000 nW/rate at any rate)
        // and `eval_set`'s fresh domain has zero `total_normalized_utilization`.
        unittest::expect_eq!(eval.estimated_power_delta_nw, 250_000);

        {
            let _scoped = ScopedCpuIdleState::enter(local_cpu, 2);
            let peer_cpu = if local_cpu == 0 { 1 } else { 0 };
            let peer_mask = cpu_num_to_mask(peer_cpu);
            unittest::expect_true!(peek_cpu_idle_state(local_cpu) == CpuIdleState::Idle(2));
            // A CPU absent from `idle_mask` (woken, slot not yet cleared) snapshots as `Active`
            // when read from a remote calling CPU.
            let unmasked_snapshot = snapshot_cpu_idle_states(0, peer_cpu);
            unittest::expect_true!(unmasked_snapshot[local_cpu as usize] == CpuIdleState::Active);
            // When `calling_cpu == local_cpu` (waking ISR inside `enter_idle_state()`),
            // `snapshot_cpu_idle_states` treats `calling_cpu` as `Active` rather than charging
            // stale sleep exit latency.
            let self_snapshot = snapshot_cpu_idle_states(local_mask, local_cpu);
            unittest::expect_true!(self_snapshot[local_cpu as usize] == CpuIdleState::Active);
            // SAFETY: `local_cpu` is `curr_cpu_num()` (`< PerCpu::processor_count()`).
            let eval_self = unsafe {
                CandidatePlacement::evaluate(
                    local_cpu,
                    &demand,
                    &eval_set,
                    false,
                    local_mask,
                    local_mask,
                    &self_snapshot,
                )
            };
            unittest::expect_true!(eval_self.is_idle);
            unittest::expect_eq!(eval_self.idle_exit_latency_ns.raw_value(), 0);
            unittest::expect_false!(eval_self.scope_in_deep_idle);

            // When snapshotted from another valid calling CPU (`peer_cpu < SMP_MAX_CPUS`,
            // matching `Scheduler::find_target_cpu`), `snapshot_cpu_idle_states` masks out
            // `peer_cpu`, reads `peek_cpu_idle_state(local_cpu)` (`Idle(2)`) once, and
            // `evaluate` resolves cluster C3.
            let remote_snapshot = snapshot_cpu_idle_states(local_mask | peer_mask, peer_cpu);
            unittest::expect_true!(remote_snapshot[local_cpu as usize] == CpuIdleState::Idle(2));
            let invalid_cpu_snapshot = snapshot_cpu_idle_states(local_mask, INVALID_CPU);
            unittest::expect_true!(
                invalid_cpu_snapshot[local_cpu as usize] == CpuIdleState::Idle(2)
            );
            // SAFETY: `local_cpu` is `curr_cpu_num()` (`< PerCpu::processor_count()`).
            let eval_remote = unsafe {
                CandidatePlacement::evaluate(
                    local_cpu,
                    &demand,
                    &eval_set,
                    false,
                    local_mask,
                    local_mask,
                    &remote_snapshot,
                )
            };
            unittest::expect_true!(eval_remote.is_idle);
            unittest::expect_eq!(eval_remote.idle_exit_latency_ns.raw_value(), 553_000);
            unittest::expect_true!(eval_remote.scope_in_deep_idle);
        }
        unittest::expect_true!(peek_cpu_idle_state(local_cpu) == CpuIdleState::Active);
    }

    /// Verifies `RustSchedulerState::init()` and `PowerLevelControlState::new()` default values.
    #[test]
    fn test_rust_scheduler_state_init_defaults() {
        pin_init::stack_pin_init!(let state = RustSchedulerState::init());
        let state = state.as_ref().get_ref();
        let one_rate = 1i64 << 31;

        unittest::expect_true!(state.fair_run_queue.is_empty());
        unittest::expect_true!(state.deadline_run_queue.is_empty());
        unittest::expect_true!(state.critical_deadline_run_queue.is_empty());
        unittest::expect_eq!(state.runnable_task_count, 0);
        unittest::expect_true!(state.active_thread.is_null());
        unittest::expect_eq!(state.fair_period.raw_value(), K_DEFAULT_FAIR_PERIOD.raw_value());
        unittest::expect_eq!(
            state.reciprocal_fair_period.raw_value(),
            K_RECIPROCAL_DEFAULT_FAIR_PERIOD.raw_value()
        );
        unittest::expect_eq!(state.target_preemption_time_ns.raw_value(), ZX_TIME_INFINITE);
        unittest::expect_eq!(state.this_cpu, INVALID_CPU);
        unittest::expect_false!(state.cpu_deactivating.load(Ordering::Relaxed));
        unittest::expect_eq!(state.exported_processing_rate.load(), one_rate);
        unittest::expect_eq!(state.exported_max_processing_rate.load(), one_rate);
        unittest::expect_true!(state.previous_thread.load(Ordering::Relaxed).is_null());
        unittest::expect_eq!(
            state.active_thread_weight.raw_value(),
            SchedWeight::max().raw_value()
        );
        unittest::expect_eq!(
            state.fair_affine_transform.slope.raw_value(),
            Affine::K_MAX_SLOPE.raw_value()
        );
        unittest::expect_eq!(state.fair_affine_transform.monotonic_reference_time.raw_value(), 0);
        unittest::expect_eq!(state.fair_affine_transform.variable_reference_time.raw_value(), 0);

        unittest::expect_eq!(state.exported_reservation_tids.len(), MAX_BANDWIDTH_RESERVATIONS);
        for slot in &state.exported_reservation_tids {
            unittest::expect_eq!(slot.load(), ZX_KOID_INVALID);
        }

        unittest::expect_eq!(
            state.bandwidth_reservation_cache.total_deferred_utilization.raw_value(),
            0
        );
        for entry in &state.bandwidth_reservation_cache.entries {
            unittest::expect_false!(entry.is_valid());
        }
        unittest::expect_eq!(
            state.variable_reservation_cache.total_deferred_utilization.raw_value(),
            0
        );
        for entry in &state.variable_reservation_cache.entries {
            unittest::expect_false!(entry.is_valid());
        }

        let plc = &state.power_level_control;
        unittest::expect_eq!(plc.processing_rate.raw_value(), one_rate);
        unittest::expect_eq!(plc.processing_rate_reciprocal.raw_value(), one_rate);
        unittest::expect_eq!(plc.updated_processing_rate.raw_value(), one_rate);
        unittest::expect_eq!(plc.default_processing_rate.raw_value(), one_rate);
        unittest::expect_eq!(plc.max_processing_rate.raw_value(), one_rate);
        unittest::expect_eq!(plc.processing_rate_limit_min.raw_value(), 0);
        unittest::expect_eq!(plc.processing_rate_limit_max.raw_value(), one_rate);
        unittest::expect_eq!(plc.active_power_coefficient_nw, 0);
        unittest::expect_eq!(plc.idle_power_nw, 0);
        unittest::expect_false!(plc.has_pending_update_request);
        unittest::expect_false!(plc.has_pending_power_coefficient_update);
        unittest::expect_false!(plc.is_processing_rate_update_pending());
    }

    /// Verifies hysteresis upper clamping and reservation-cache preemption deadline clamping.
    #[test]
    fn test_opp_down_hysteresis_clamp_and_reservation_deadline() {
        unittest::expect_eq!(clamp_opp_down_hysteresis_us(0).raw_value(), 0);
        unittest::expect_eq!(clamp_opp_down_hysteresis_us(500).raw_value(), 500_000);
        unittest::expect_eq!(
            clamp_opp_down_hysteresis_us(MAX_OPP_DOWN_HYSTERESIS_US).raw_value(),
            (MAX_OPP_DOWN_HYSTERESIS_US * 1_000) as i64
        );
        unittest::expect_eq!(
            clamp_opp_down_hysteresis_us(MAX_OPP_DOWN_HYSTERESIS_US + 1).raw_value(),
            (MAX_OPP_DOWN_HYSTERESIS_US * 1_000) as i64
        );
        unittest::expect_eq!(
            clamp_opp_down_hysteresis_us(u64::MAX).raw_value(),
            (MAX_OPP_DOWN_HYSTERESIS_US * 1_000) as i64
        );

        let now = sched_ms(100);
        let mut bw_cache: BandwidthReservationCache<4> = BandwidthReservationCache::new();
        let mut var_cache: BandwidthReservationCache<4> = BandwidthReservationCache::new();
        let util = SchedUtilization::from_raw(1 << 28);

        // Empty caches yield `SchedTime::max()` (`ZX_TIME_INFINITE`).
        unittest::expect_eq!(
            Scheduler::next_reservation_preempt_deadline(&bw_cache, &var_cache, now).raw_value(),
            SchedTime::max().raw_value()
        );

        // Future reservation finishes at its finish time.
        let future_bw = sched_ms(120);
        let _ = bw_cache.add(1, future_bw, util);
        unittest::expect_eq!(
            Scheduler::next_reservation_preempt_deadline(&bw_cache, &var_cache, now).raw_value(),
            future_bw.raw_value()
        );

        // Earlier future variable reservation tightens the deadline.
        let future_var = sched_ms(110);
        let _ = var_cache.add_evicting_expired(2, now, future_var, util);
        unittest::expect_eq!(
            Scheduler::next_reservation_preempt_deadline(&bw_cache, &var_cache, now).raw_value(),
            future_var.raw_value()
        );

        // Once `now` advances past a cached reservation's finish time without pruning, the
        // returned deadline is clamped up to `now` rather than programmed into the past.
        let later_now = sched_ms(115);
        unittest::expect_eq!(
            Scheduler::next_reservation_preempt_deadline(&bw_cache, &var_cache, later_now)
                .raw_value(),
            later_now.raw_value()
        );
    }

    /// Verifies `ScopedCpuIdleState::update` narrows published idle states while remaining idle.
    #[test]
    fn test_scoped_cpu_idle_state_update() {
        let _irqd = InterruptDisableGuard::new();
        let local_cpu = curr_cpu_num();
        {
            let scoped = ScopedCpuIdleState::enter(local_cpu, 2);
            unittest::expect_true!(peek_cpu_idle_state(local_cpu) == CpuIdleState::Idle(2));
            scoped.update(1);
            unittest::expect_true!(peek_cpu_idle_state(local_cpu) == CpuIdleState::Idle(1));
            scoped.update(0);
            unittest::expect_true!(peek_cpu_idle_state(local_cpu) == CpuIdleState::Idle(0));
        }
        unittest::expect_true!(peek_cpu_idle_state(local_cpu) == CpuIdleState::Active);
    }

    /// Verifies the deep-vs-shallow idle energy split helper across clamping and multi-hour spans.
    #[test]
    fn test_shallow_idle_energy_split() {
        const SHALLOW_POWER_NW: u64 = 12_345_678;
        // Full or over-accounted deep interval charges zero shallow energy.
        unittest::expect_eq!(shallow_idle_energy_nj(10_000_000, 10_000_000, SHALLOW_POWER_NW), 0);
        unittest::expect_eq!(shallow_idle_energy_nj(10_000_000, 12_000_000, SHALLOW_POWER_NW), 0);
        // Mixed interval charges shallow power only on the non-deep remainder (0.25 s at 10 mW =
        // 2_500_000 nJ).
        unittest::expect_eq!(
            shallow_idle_energy_nj(500_000_000, 250_000_000, 10_000_000),
            2_500_000
        );
        // Multi-second shallow interval (2.5 s at 10 mW = 25 mJ) and multi-hour interval (5 h at
        // 10 mW = 180 J) do not saturate.
        unittest::expect_eq!(
            shallow_idle_energy_nj(3_000_000_000, 500_000_000, 10_000_000),
            25_000_000
        );
        unittest::expect_eq!(
            shallow_idle_energy_nj(18_000_000_000_000, 0, 10_000_000),
            180_000_000_000
        );
        // Zero-deep sub-second intervals with exact 64-bit integer arithmetic
        // (`floor(power_nw * subsec_ns / 1e9)`) against `SHALLOW_POWER_NW = 12_345_678`:
        for (subsec_ns, expected_nj) in
            [(1_000i64, 12u64), (500_000, 6_172), (12_345_678, 152_415), (999_999_999, 12_345_677)]
        {
            unittest::expect_eq!(
                shallow_idle_energy_nj(subsec_ns, 0, SHALLOW_POWER_NW),
                expected_nj
            );
        }
    }

    /// Verifies `Scheduler` governed idle selection, deep energy accounting, and idle-time reset.
    #[test]
    fn test_governed_cpu_idle_selection_and_deep_energy() {
        // High synthetic non-powerdown PSCI `control_argument` values keep both power-down
        // `StateType` bits (bit 16 in Original format and bit 30 in Extended format) clear and
        // avoid colliding with standard low-numbered firmware standby IDs in `DISABLED_PSCI_STATES`.
        const TEST_C2_ARG: u64 = 0x0afe_0001;
        const TEST_C3_ARG: u64 = 0x0afe_0002;
        const TEST_C4_ARG: u64 = 0x0afe_0003;

        // Verify live `platform_is_idle_state_supported` rejects unsupported interfaces and
        // out-of-range arguments, and matches `platform_supports_cpu_idle()` for a non-powerdown
        // `ArmPsci` state.
        unittest::expect_false!(platform_is_idle_state_supported(ControlInterface::CpuDriver, 0));
        unittest::expect_false!(platform_is_idle_state_supported(ControlInterface::RiscvSbi, 0));
        unittest::expect_false!(platform_is_idle_state_supported(
            ControlInterface::ArmPsci,
            u64::from(u32::MAX) + 1,
        ));
        unittest::expect_eq!(
            platform_is_idle_state_supported(ControlInterface::ArmPsci, TEST_C2_ARG),
            platform_supports_cpu_idle()
        );

        let test_is_supported = |interface: ControlInterface, control_argument: u64| {
            interface == ControlInterface::ArmPsci && u32::try_from(control_argument).is_ok()
        };

        // Pin to a fixed active CPU so local idle accounting tests run cleanly on `local_cpu`
        // while all idle-state selection tests use purely local `PowerDomain`s and `AtomicU8`
        // flags without mutating live scheduler power domains.
        // SAFETY: Called from normal thread context with no spinlocks held.
        let previous_affinity =
            unsafe { crate::kernel::thread::ThreadPtr::current().get_cpu_affinity() };
        let _restore_affinity = zr::defer(move || {
            // SAFETY: Restores the original CPU affinity on exit (with interrupts enabled).
            let _ = unsafe {
                crate::kernel::thread::ThreadPtr::current().set_cpu_affinity(previous_affinity)
            };
        });
        let target_cpu = curr_cpu_num();
        // SAFETY: Pins the test thread to `target_cpu` with no spinlocks held.
        let _ = unsafe {
            crate::kernel::thread::ThreadPtr::current()
                .set_cpu_affinity(cpu_num_to_mask(target_cpu))
        };
        let local_cpu = curr_cpu_num();
        unittest::expect_eq!(local_cpu, target_cpu);

        let cpu_bit = cpu_num_to_mask(local_cpu) as u64;
        let cluster_mask = cpu_bit | (1u64 << ((local_cpu + 1) % u64::BITS));
        let system_mask = cluster_mask | (1u64 << ((local_cpu + 2) % u64::BITS));
        let wfi_only_set = unittest::unwrap_ok!(make_single_domain_idle_set(
            local_cpu,
            &[IdlePowerStateConfig::ARM_WFI],
        ));
        let c4_state = IdlePowerStateConfig {
            power_model: IdlePowerModel::PowerGated { residual_power_nw: 20_000 },
            flags: IdleStateFlags::LOCAL_TIMER_STOPS,
            min_residency_ns: 30_000_000,
            entry_latency_ns: 500_000,
            exit_latency_ns: 1_500_000,
            scope_cpu_mask: system_mask,
            control_interface: ControlInterface::ArmPsci,
            control_argument: TEST_C4_ARG,
            diagnostic_name: "test-c4",
        };
        let deep_states = [
            IdlePowerStateConfig::ARM_WFI,
            IdlePowerStateConfig {
                power_model: IdlePowerModel::PowerGated { residual_power_nw: 500_000 },
                flags: IdleStateFlags::empty(),
                min_residency_ns: 2_000_000,
                entry_latency_ns: 100_000,
                exit_latency_ns: 200_000,
                scope_cpu_mask: 0,
                control_interface: ControlInterface::ArmPsci,
                control_argument: TEST_C2_ARG,
                diagnostic_name: "test-c2",
            },
            IdlePowerStateConfig {
                power_model: IdlePowerModel::PowerGated { residual_power_nw: 100_000 },
                flags: IdleStateFlags::empty(),
                min_residency_ns: 8_000_000,
                entry_latency_ns: 200_000,
                exit_latency_ns: 500_000,
                scope_cpu_mask: cluster_mask,
                control_interface: ControlInterface::ArmPsci,
                control_argument: TEST_C3_ARG,
                diagnostic_name: "test-c3",
            },
            c4_state,
        ];
        let deep_set = unittest::unwrap_ok!(make_single_domain_idle_set(local_cpu, &deep_states));
        let timer_stops_set = unittest::unwrap_ok!(make_single_domain_idle_set(
            local_cpu,
            &[
                IdlePowerStateConfig::ARM_WFI,
                IdlePowerStateConfig { power_model: IdlePowerModel::ClockGated, ..c4_state },
            ],
        ));
        let wfi_domain = wfi_only_set.find_by_cpu_num(local_cpu);
        let deep_domain = deep_set.find_by_cpu_num(local_cpu);
        let timer_stops_domain = timer_stops_set.find_by_cpu_num(local_cpu);

        let cache = CpuIdlePowerCache::new();
        let predictor = IdleWakeupPredictor::new();

        // 1. Empty domain: no selectable deep idle state under either timer-stop mode.
        cache.refresh_selectable_deep_idle(local_cpu, None, test_is_supported);
        unittest::expect_false!(cache.has_selectable_deep_idle(TimerStopSupport::Unsupported));
        unittest::expect_false!(
            cache.has_selectable_deep_idle(TimerStopSupport::AlwaysOnWakeupTimer)
        );
        unittest::expect_true!(
            cache
                .select_idle_power_state(
                    local_cpu,
                    None,
                    TimerStopSupport::Unsupported,
                    20_000_000,
                    &predictor,
                    test_is_supported,
                )
                .is_none()
        );

        // 2. WFI-only domain: still no selectable deep idle state.
        cache.refresh_selectable_deep_idle(local_cpu, wfi_domain, test_is_supported);
        unittest::expect_false!(cache.has_selectable_deep_idle(TimerStopSupport::Unsupported));
        unittest::expect_false!(
            cache.has_selectable_deep_idle(TimerStopSupport::AlwaysOnWakeupTimer)
        );
        unittest::expect_true!(
            cache
                .select_idle_power_state(
                    local_cpu,
                    wfi_domain,
                    TimerStopSupport::Unsupported,
                    20_000_000,
                    &predictor,
                    test_is_supported,
                )
                .is_none()
        );

        // 3. Deep idle domain: `platform_is_idle_state_supported` matches
        //    `platform_supports_cpu_idle()`, and with an injected support predicate selects [C2]
        //    for 3 ms, [C3, C2] for 20 ms, and [C4, C3, C2] for 50 ms, latching each candidate's
        //    steady-state idle power at selection time.
        cache.refresh_selectable_deep_idle(
            local_cpu,
            deep_domain,
            platform_is_idle_state_supported,
        );
        unittest::expect_eq!(
            cache.has_selectable_deep_idle(TimerStopSupport::Unsupported),
            platform_supports_cpu_idle()
        );
        unittest::expect_eq!(
            cache.has_selectable_deep_idle(TimerStopSupport::AlwaysOnWakeupTimer),
            platform_supports_cpu_idle()
        );
        cache.refresh_selectable_deep_idle(local_cpu, deep_domain, test_is_supported);
        unittest::expect_true!(cache.has_selectable_deep_idle(TimerStopSupport::Unsupported));
        unittest::expect_true!(
            cache.has_selectable_deep_idle(TimerStopSupport::AlwaysOnWakeupTimer)
        );
        let c2_only = unittest::unwrap_some!(cache.select_idle_power_state(
            local_cpu,
            deep_domain,
            TimerStopSupport::Unsupported,
            3_000_000,
            &predictor,
            test_is_supported,
        ));
        unittest::expect_eq!(c2_only.states.as_slice().len(), 1);
        unittest::expect_eq!(c2_only.states.primary().state_index(), 1);
        unittest::expect_true!(c2_only.power_nw_for_state(1) == Some(500_000));
        unittest::expect_true!(c2_only.power_nw_for_state(0).is_none());
        unittest::expect_true!(c2_only.power_nw_for_state(2).is_none());

        let c3_chain = unittest::unwrap_some!(cache.select_idle_power_state(
            local_cpu,
            deep_domain,
            TimerStopSupport::Unsupported,
            20_000_000,
            &predictor,
            test_is_supported,
        ));
        unittest::expect_eq!(c3_chain.states.as_slice().len(), 2);
        unittest::expect_eq!(c3_chain.states.as_slice()[0].state_index(), 2);
        unittest::expect_eq!(c3_chain.states.as_slice()[1].state_index(), 1);
        unittest::expect_true!(c3_chain.power_nw_for_state(2) == Some(100_000));
        unittest::expect_true!(c3_chain.power_nw_for_state(1) == Some(500_000));
        unittest::expect_true!(c3_chain.power_nw_for_state(3).is_none());

        // Under `Unsupported`, `LOCAL_TIMER_STOPS` C4 is excluded, leaving [C3, C2];
        // `AlwaysOnWakeupTimer` forwards into the governor and includes C4.
        let c4_excluded = unittest::unwrap_some!(cache.select_idle_power_state(
            local_cpu,
            deep_domain,
            TimerStopSupport::Unsupported,
            50_000_000,
            &predictor,
            test_is_supported,
        ));
        unittest::expect_eq!(c4_excluded.states.as_slice().len(), 2);
        unittest::expect_eq!(c4_excluded.states.as_slice()[0].state_index(), 2);
        unittest::expect_eq!(c4_excluded.states.as_slice()[1].state_index(), 1);

        let c4_chain = unittest::unwrap_some!(cache.select_idle_power_state(
            local_cpu,
            deep_domain,
            TimerStopSupport::AlwaysOnWakeupTimer,
            50_000_000,
            &predictor,
            test_is_supported,
        ));
        unittest::expect_eq!(c4_chain.states.as_slice().len(), 3);
        unittest::expect_eq!(c4_chain.states.as_slice()[0].state_index(), 3);
        unittest::expect_eq!(c4_chain.states.as_slice()[1].state_index(), 2);
        unittest::expect_eq!(c4_chain.states.as_slice()[2].state_index(), 1);
        unittest::expect_true!(c4_chain.power_nw_for_state(3) == Some(20_000));

        // 4. Platform-disabled state filtering and self-healing `cache` refresh: disabling C2
        //    skips C2 while keeping the fast-path flags set (even on a short 100 us horizon where
        //    C3 is still supported); disabling both `Unsupported` states (C2 and C3) clears
        //    `SELECTABLE_DEEP_IDLE_UNSUPPORTED_BIT` while keeping `AlwaysOnWakeupTimer` (`C4`)
        //    set; disabling all states clears both bits; refreshing restores both bits.
        let skip_c2 = unittest::unwrap_some!(cache.select_idle_power_state(
            local_cpu,
            deep_domain,
            TimerStopSupport::Unsupported,
            20_000_000,
            &predictor,
            |_, arg| arg != TEST_C2_ARG,
        ));
        unittest::expect_eq!(skip_c2.states.as_slice().len(), 1);
        unittest::expect_eq!(skip_c2.states.as_slice()[0].state_index(), 2);
        unittest::expect_true!(
            cache
                .select_idle_power_state(
                    local_cpu,
                    deep_domain,
                    TimerStopSupport::Unsupported,
                    100_000,
                    &predictor,
                    |_, arg| arg != TEST_C2_ARG,
                )
                .is_none()
        );
        unittest::expect_true!(cache.has_selectable_deep_idle(TimerStopSupport::Unsupported));
        unittest::expect_true!(
            cache
                .select_idle_power_state(
                    local_cpu,
                    deep_domain,
                    TimerStopSupport::Unsupported,
                    100_000,
                    &predictor,
                    |_, arg| arg != TEST_C2_ARG && arg != TEST_C3_ARG,
                )
                .is_none()
        );
        unittest::expect_false!(cache.has_selectable_deep_idle(TimerStopSupport::Unsupported));
        unittest::expect_true!(
            cache.has_selectable_deep_idle(TimerStopSupport::AlwaysOnWakeupTimer)
        );
        unittest::expect_true!(
            cache
                .select_idle_power_state(
                    local_cpu,
                    deep_domain,
                    TimerStopSupport::AlwaysOnWakeupTimer,
                    50_000_000,
                    &predictor,
                    |_, _| false,
                )
                .is_none()
        );
        unittest::expect_false!(
            cache.has_selectable_deep_idle(TimerStopSupport::AlwaysOnWakeupTimer)
        );
        cache.refresh_selectable_deep_idle(local_cpu, deep_domain, test_is_supported);
        unittest::expect_true!(cache.has_selectable_deep_idle(TimerStopSupport::Unsupported));
        unittest::expect_true!(
            cache.has_selectable_deep_idle(TimerStopSupport::AlwaysOnWakeupTimer)
        );

        // 5. `LOCAL_TIMER_STOPS`-only `ClockGated` domain: cached flags distinguish `Unsupported`
        //    (`false`) from `AlwaysOnWakeupTimer` (`true`), selection latches the active OPP's
        //    `static_power_nw` (`0` when active level is `None`, then `100_000 nW` at level 0),
        //    and refreshing with `None` clears `AlwaysOnWakeupTimer` back to `false`.
        cache.refresh_selectable_deep_idle(
            local_cpu,
            timer_stops_domain,
            platform_is_idle_state_supported,
        );
        unittest::expect_false!(cache.has_selectable_deep_idle(TimerStopSupport::Unsupported));
        unittest::expect_eq!(
            cache.has_selectable_deep_idle(TimerStopSupport::AlwaysOnWakeupTimer),
            platform_supports_cpu_idle()
        );
        cache.refresh_selectable_deep_idle(local_cpu, timer_stops_domain, test_is_supported);
        unittest::expect_false!(cache.has_selectable_deep_idle(TimerStopSupport::Unsupported));
        unittest::expect_true!(
            cache.has_selectable_deep_idle(TimerStopSupport::AlwaysOnWakeupTimer)
        );
        cache.set_active_power_level(None);
        let before_active_level = cache.select_idle_power_state(
            local_cpu,
            timer_stops_domain,
            TimerStopSupport::AlwaysOnWakeupTimer,
            50_000_000,
            &predictor,
            test_is_supported,
        );
        unittest::expect_true!(
            before_active_level.and_then(|selected| selected.power_nw_for_state(1)) == Some(0)
        );
        cache.set_active_power_level(Some(0));
        let latched_clock_gated = cache.select_idle_power_state(
            local_cpu,
            timer_stops_domain,
            TimerStopSupport::AlwaysOnWakeupTimer,
            50_000_000,
            &predictor,
            test_is_supported,
        );
        unittest::expect_true!(
            latched_clock_gated.and_then(|selected| selected.power_nw_for_state(1))
                == Some(TEST_ACTIVE_LEVELS[0].static_power_nw)
        );
        cache.refresh_selectable_deep_idle(local_cpu, None, test_is_supported);
        unittest::expect_false!(cache.has_selectable_deep_idle(TimerStopSupport::Unsupported));
        unittest::expect_false!(
            cache.has_selectable_deep_idle(TimerStopSupport::AlwaysOnWakeupTimer)
        );

        // 6. Lock-free `complete_deep_idle`, consumer accounting swap, and
        //    `reset_processor_idle_time` on `local_cpu` with interrupts disabled (preserving
        //    pre-existing idle accounting and leaving power domains untouched).
        let mut acquired_irqd = None;
        for _ in 0..100 {
            let irqd = InterruptDisableGuard::new();
            if curr_cpu_num() == local_cpu {
                acquired_irqd = Some(irqd);
                break;
            }
            drop(irqd);
        }
        let _irqd = unittest::unwrap_some!(
            acquired_irqd,
            "failed to disable interrupts while running on pinned target CPU"
        );

        let sched = &PerCpu::get_current().scheduler;
        let read_idle_energy_nj = || {
            // SAFETY: Interrupts are disabled on `local_cpu` and `queue_lock_` is not held.
            let _q = unsafe { QueueLockGuard::acquire((&raw const *sched).cast_mut()) };
            // SAFETY: `local_cpu` is initialized and `_q` holds `queue_lock_`.
            unsafe { (*cpu_stats_get(local_cpu)).idle_energy_consumption_nj }
        };
        let (orig_idle_ns, orig_deep_ns, orig_deep_energy_nj, orig_idle_energy_nj) = {
            // SAFETY: Interrupts are disabled on `local_cpu` and `queue_lock_` is not held.
            let _q = unsafe { QueueLockGuard::acquire((&raw const *sched).cast_mut()) };
            let accounting = DEEP_IDLE_ACCOUNTING[local_cpu as usize].get();
            // SAFETY: `_q` holds `queue_lock_` and `local_cpu` is initialized.
            unsafe {
                (
                    sched.processor_idle_time().raw_value(),
                    accounting.time_ns.load(),
                    accounting.energy_nj.load(),
                    (*cpu_stats_get(local_cpu)).idle_energy_consumption_nj,
                )
            }
        };
        let _restore_state = zr::defer(|| {
            // SAFETY: Interrupts remain disabled on `local_cpu` (`_irqd` outlives this defer)
            // and `queue_lock_` is not held.
            unsafe {
                let _q = QueueLockGuard::acquire((&raw const *sched).cast_mut());
                (*sched.state.get()).processor_idle_time_ns.store(orig_idle_ns);
                let accounting = DEEP_IDLE_ACCOUNTING[local_cpu as usize].get();
                accounting.time_ns.store(orig_deep_ns);
                accounting.energy_nj.store(orig_deep_energy_nj);
                (*cpu_stats_get(local_cpu)).idle_energy_consumption_nj = orig_idle_energy_nj;
            }
        });

        macro_rules! expect_deep_accounting {
            ($expected_time_ns:expr, $expected_energy_nj:expr) => {{
                let accounting = DEEP_IDLE_ACCOUNTING[local_cpu as usize].get();
                unittest::expect_eq!(accounting.time_ns.load(), $expected_time_ns);
                unittest::expect_eq!(accounting.energy_nj.load(), $expected_energy_nj);
            }};
        }

        sched.reset_processor_idle_time();
        unittest::expect_eq!(sched.processor_idle_time().raw_value(), 0);
        expect_deep_accounting!(0, 0);
        let energy_before = read_idle_energy_nj();

        // Non-positive duration is a no-op.
        sched.complete_deep_idle(Some(500_000), SchedDuration::from_raw(0));
        sched.complete_deep_idle(Some(500_000), SchedDuration::from_raw(-100));
        unittest::expect_eq!(sched.processor_idle_time().raw_value(), 0);
        expect_deep_accounting!(0, 0);

        // Shallow (`None`) adds `processor_idle_time_ns` without deep accounting.
        sched.complete_deep_idle(None, SchedDuration::from_raw(250_000_000));
        unittest::expect_eq!(sched.processor_idle_time().raw_value(), 250_000_000);
        expect_deep_accounting!(0, 0);
        unittest::expect_eq!(read_idle_energy_nj(), energy_before);

        // Deep (`Some(500_000)` for 0.5 s = 250_000 nJ, `Some(100_000)` for 0.5 s = 50_000 nJ,
        // and `Some(0)` for 0.25 s = 0 nJ) accumulate lock-free (even while `queue_lock_` is
        // held) without mutating `CpuStats` directly until `take_processor_idle_accounting`.
        {
            // SAFETY: Interrupts are disabled on `local_cpu` and `queue_lock_` is not held.
            let _q = unsafe { QueueLockGuard::acquire((&raw const *sched).cast_mut()) };
            sched.complete_deep_idle(
                c3_chain.power_nw_for_state(1),
                SchedDuration::from_raw(500_000_000),
            );
        }
        unittest::expect_eq!(sched.processor_idle_time().raw_value(), 750_000_000);
        expect_deep_accounting!(500_000_000, 250_000);
        unittest::expect_eq!(read_idle_energy_nj(), energy_before);
        sched.complete_deep_idle(
            c3_chain.power_nw_for_state(2),
            SchedDuration::from_raw(500_000_000),
        );
        expect_deep_accounting!(1_000_000_000, 300_000);
        // A 0 nW deep state still increments deep idle time so it is not billed as WFI.
        sched.complete_deep_idle(Some(0), SchedDuration::from_raw(250_000_000));
        expect_deep_accounting!(1_250_000_000, 300_000);

        // Consumer accounting swaps total time, deep time, and deep energy to 0 so the shallow
        // remainder (0.25 s at 1_000_000 nW = 250_000 nJ) combines cleanly with deep energy
        // (300_000 nJ) without double-counting or leaking into the next window.
        let (taken_idle, taken_deep, taken_deep_energy) = {
            // SAFETY: Interrupts are disabled on `local_cpu` and `queue_lock_` is not held.
            let _q = unsafe { QueueLockGuard::acquire((&raw const *sched).cast_mut()) };
            // SAFETY: `_q` holds `queue_lock_` exclusively.
            unsafe { sched.take_processor_idle_accounting() }
        };
        unittest::expect_eq!(taken_idle.raw_value(), 1_500_000_000);
        unittest::expect_eq!(taken_deep, 1_250_000_000);
        unittest::expect_eq!(taken_deep_energy, 300_000);
        unittest::expect_eq!(
            shallow_idle_energy_nj(taken_idle.raw_value(), taken_deep, 1_000_000),
            250_000
        );
        unittest::expect_eq!(sched.processor_idle_time().raw_value(), 0);
        expect_deep_accounting!(0, 0);

        // ClockGated deep state energy accumulation (100_000 nW * 0.5 s = 50_000 nJ).
        sched.complete_deep_idle(
            latched_clock_gated.and_then(|selected| selected.power_nw_for_state(1)),
            SchedDuration::from_raw(500_000_000),
        );
        expect_deep_accounting!(500_000_000, 50_000);

        // `reset_processor_idle_time` also clears total idle time, deep time, and deep energy.
        sched.reset_processor_idle_time();
        unittest::expect_eq!(sched.processor_idle_time().raw_value(), 0);
        expect_deep_accounting!(0, 0);
    }

    /// Verifies domain-init idle-cache refresh, OPP cache publication, and rate/coeff latching.
    #[test]
    fn test_power_domain_init_and_rate_latch_wiring() {
        use crate::kernel::relaxed_atomic::RelaxedAtomicI64;
        use crate::power_management::{
            ActivePowerLevelConfig, ControlInterface, EnergyModel, IdlePowerModel,
            IdlePowerStateConfig, IdleStateFlags, IdleWakeupPredictor, PowerDomain,
            PowerDomainConfig, PowerState, TimerStopSupport,
        };

        const TEST_C2_ARG: u64 = 0x101;
        const ACTIVE_LEVELS: [ActivePowerLevelConfig<'static>; 2] = [
            ActivePowerLevelConfig {
                options: 0,
                processing_rate: 500,
                frequency_khz: 500_000,
                active_power_nw: 250_000,
                static_power_nw: 80_000,
                control_interface: ControlInterface::CpuDriver,
                control_argument: 0,
                diagnostic_name: "low",
            },
            ActivePowerLevelConfig {
                options: 0,
                processing_rate: 1000,
                frequency_khz: 1_000_000,
                active_power_nw: 1_200_000,
                static_power_nw: 300_000,
                control_interface: ControlInterface::CpuDriver,
                control_argument: 1,
                diagnostic_name: "high",
            },
        ];
        const IDLE_STATES: [IdlePowerStateConfig<'static>; 2] = [
            IdlePowerStateConfig { diagnostic_name: "WFI", ..IdlePowerStateConfig::ARM_WFI },
            IdlePowerStateConfig {
                power_model: IdlePowerModel::ClockGated,
                entry_latency_ns: 20_000,
                exit_latency_ns: 20_000,
                min_residency_ns: 200_000,
                scope_cpu_mask: 0,
                flags: IdleStateFlags::LOCAL_TIMER_STOPS,
                control_interface: ControlInterface::ArmPsci,
                control_argument: TEST_C2_ARG,
                diagnostic_name: "C2",
            },
        ];

        let cpu = 0u32;
        let cfg = PowerDomainConfig {
            domain_id: 1,
            cpu_mask: 1u64 << cpu,
            active_levels: &ACTIVE_LEVELS,
            idle_states: &IDLE_STATES,
            active_transitions: &[],
        };
        let model = unittest::unwrap_ok!(EnergyModel::create_from_config(&cfg, 1000));
        let domain = unittest::unwrap_ok!(PowerDomain::create_for_test(1, cfg.cpu_mask, model));
        let mut power_state = PowerState::new();
        power_state.init_domain(&domain);
        let mut plc = PowerLevelControlState::new();
        let exported_rate = RelaxedAtomicI64::new(0);
        let exported_max_rate = RelaxedAtomicI64::new(0);
        let cache = CpuIdlePowerCache::new();
        let predictor = IdleWakeupPredictor::new();

        // 1. `on_power_domain_set_updated_in` initializes `plc`, notifies `on_idle_states_updated`,
        //    and populates `CpuIdlePowerCache`'s selectable deep-idle flags.
        let mut notified_cpu = u32::MAX;
        let mut notified_len = 0usize;
        on_power_domain_set_updated_in(
            cpu,
            &power_state,
            &mut plc,
            (&exported_rate, &exported_max_rate),
            Some(&cache),
            |c, states| {
                notified_cpu = c;
                notified_len = states.len();
            },
            |_, arg| arg == TEST_C2_ARG,
        );
        unittest::expect_eq!(notified_cpu, cpu);
        unittest::expect_eq!(notified_len, IDLE_STATES.len());
        unittest::expect_eq!(
            plc.max_processing_rate.raw_value(),
            power_state.max_processing_rate().raw_value()
        );
        unittest::expect_eq!(
            exported_max_rate.load(),
            plc.clamped_max_processing_rate().raw_value()
        );
        unittest::expect_false!(cache.has_selectable_deep_idle(TimerStopSupport::Unsupported));
        unittest::expect_true!(
            cache.has_selectable_deep_idle(TimerStopSupport::AlwaysOnWakeupTimer)
        );

        // 2. `apply_active_power_level_update` publishes the new active level into `cache` so
        //    `ClockGated` deep-idle selection immediately observes the OPP's `static_power_nw`.
        let (outcome0, _) = unittest::unwrap_ok!(apply_active_power_level_update(
            &mut power_state,
            &mut plc,
            &exported_rate,
            Some(&cache),
            0,
            true,
        ));
        unittest::expect_true!(outcome0.level_changed);
        unittest::expect_true!(outcome0.needs_reschedule);
        let sel0 = cache.select_idle_power_state(
            cpu,
            Some(&domain),
            TimerStopSupport::AlwaysOnWakeupTimer,
            50_000_000,
            &predictor,
            |_, arg| arg == TEST_C2_ARG,
        );
        unittest::expect_true!(
            sel0.and_then(|s| s.power_nw_for_state(1)) == Some(ACTIVE_LEVELS[0].static_power_nw)
        );

        // 3. `update_processing_rate_in` with `power_state.is_enabled() == true` latches the
        //    active and idle power coefficients and rate without overwriting `max_processing_rate`.
        let orig_max = plc.max_processing_rate;
        let updated0 = update_processing_rate_in(
            cpu,
            &power_state,
            &mut plc,
            &exported_rate,
            &exported_max_rate,
        );
        unittest::expect_true!(updated0);
        unittest::expect_false!(plc.has_pending_power_coefficient_update);
        unittest::expect_eq!(
            plc.active_power_coefficient_nw,
            power_state.active_power_coefficient_nw()
        );
        unittest::expect_eq!(plc.idle_power_nw, ACTIVE_LEVELS[0].static_power_nw);
        unittest::expect_eq!(plc.max_processing_rate.raw_value(), orig_max.raw_value());

        // Transition to OPP 1 and verify both cache static power and latched coefficients update.
        let (outcome1, _) = unittest::unwrap_ok!(apply_active_power_level_update(
            &mut power_state,
            &mut plc,
            &exported_rate,
            Some(&cache),
            1,
            true,
        ));
        unittest::expect_true!(outcome1.level_changed);
        let sel1 = cache.select_idle_power_state(
            cpu,
            Some(&domain),
            TimerStopSupport::AlwaysOnWakeupTimer,
            50_000_000,
            &predictor,
            |_, arg| arg == TEST_C2_ARG,
        );
        unittest::expect_true!(
            sel1.and_then(|s| s.power_nw_for_state(1)) == Some(ACTIVE_LEVELS[1].static_power_nw)
        );
        let updated1 = update_processing_rate_in(
            cpu,
            &power_state,
            &mut plc,
            &exported_rate,
            &exported_max_rate,
        );
        unittest::expect_true!(updated1);
        unittest::expect_eq!(
            plc.active_power_coefficient_nw,
            power_state.active_power_coefficient_nw()
        );
        unittest::expect_eq!(plc.idle_power_nw, ACTIVE_LEVELS[1].static_power_nw);
        unittest::expect_eq!(plc.max_processing_rate.raw_value(), orig_max.raw_value());
    }

    /// Verifies PI base-profile updates drop `queue_lock_` before rescheduling.
    #[test]
    fn test_pi_thread_base_profile_changed_drops_queue_lock_before_reschedule() {
        // Exercises the local `Running` thread under both disable options.
        // Drop-before-reschedule ordering is enforced by the
        // `#[cfg(debug_assertions)]` (`LK_DEBUGLEVEL >= 2`) check inside
        // `Scheduler::reschedule_mask`; without `debug_assertions`, the checks
        // below only inspect post-return state.
        for use_eager_resched_disable in [false, true] {
            let mut body = |token: &ChainLockTransactionToken| {
                // SAFETY: Kernel unit tests run after multi-threading and
                // `PerCpu::initialize_boot` are initialized.
                let current = unsafe { ThreadPtr::current() };
                let current_ptr = current.as_raw();
                // SAFETY: `thread_get_lock` returns `current`'s `ChainLock`
                // pointer, which is non-null, aligned, live for the full
                // transaction (past `drop(guard)` below, while `current` is
                // executing), and interior-mutable with no `&mut ChainLock`.
                let lock = unsafe { &*thread_get_lock(current_ptr) };
                let guard = ChainLockGuard::new(lock, token);
                ChainLockTransaction::finalize(token);
                // SAFETY: `current_ptr` is a running `Thread` whose
                // `SchedulerState` is initialized and whose `ChainLock` is held
                // exclusively by `guard` with no conflicting borrow; the shared
                // borrow ends immediately when `BaseProfile` is copied.
                let base_profile = unsafe {
                    *SchedulerState::profile_ref(Thread::scheduler_state_raw(current_ptr))
                        .base_profile()
                };
                let local_mask = cpu_num_to_mask(curr_cpu_num());
                // SAFETY: `current` is the running thread (non-null, aligned
                // per `ThreadPtr`, live for the call, and not queued), and
                // interrupts are disabled with `current`'s `ChainLock` held by
                // `guard`, excluding concurrent `&mut` subfield borrows.
                let current_ref = unsafe { current.as_ref() };
                // SAFETY: `PerCpu::initialize_boot` has completed and `current`
                // is the live running thread with an initialized preemption
                // state (and not blocked in any wait queue, so `guard` locks
                // the entire PI chain). The enclosing `until_done` option
                // (`PREEMPT_DISABLE_AND_IRQ_SAVE_OPTION` or
                // `EAGER_RESCHED_DISABLE_AND_IRQ_SAVE_OPTION`) disables
                // interrupts and sets a non-zero disable count. Normal
                // unit-test thread context holds no scheduler `queue_lock_`,
                // and no conflicting proof or borrow is live across the call.
                unsafe {
                    thread_base_profile_changed(current_ref, &base_profile, token);
                }
                let queue_lock_held =
                    PerCpu::get_current().scheduler.queue_lock().raw_mutex().is_held();
                let spinlocks_held = num_spinlocks_held();
                let pending = preempts_pending();
                let preempt_count = preempt_disable_count();
                let eager_count = eager_resched_disable_count();
                drop(guard);
                TransactionResult::Value((
                    queue_lock_held,
                    spinlocks_held,
                    local_mask,
                    pending,
                    preempt_count,
                    eager_count,
                ))
            };
            let (queue_lock_held, spinlocks_held, local_mask, pending, preempt_count, eager_count) =
                if use_eager_resched_disable {
                    ChainLockTransaction::until_done(
                        EAGER_RESCHED_DISABLE_AND_IRQ_SAVE_OPTION,
                        clt_tag!("test_pi_reschedule_eager_disable"),
                        &mut body,
                    )
                } else {
                    ChainLockTransaction::until_done(
                        PREEMPT_DISABLE_AND_IRQ_SAVE_OPTION,
                        clt_tag!("test_pi_reschedule_preempt_disable"),
                        &mut body,
                    )
                };
            unittest::expect_false!(queue_lock_held);
            unittest::expect_eq!(spinlocks_held, 0);
            unittest::expect_true!((pending & local_mask) != 0);
            if use_eager_resched_disable {
                unittest::expect_eq!(preempt_count, 0);
                unittest::expect_true!(eager_count > 0);
            } else {
                unittest::expect_true!(preempt_count > 0);
                unittest::expect_eq!(eager_count, 0);
            }
        }
    }

    /// Verifies unblock paths sample monotonic time under the target queue lock.
    #[test]
    fn test_unblock_samples_time_under_queue_lock() {
        // Holds the target CPU's `queue_lock_` while a peer CPU calls `unblock_raw`,
        // `unblock_synchronous_raw`, and `unblock_list_raw`, confirming a stalled unblock cannot
        // move `fair_affine_transform.monotonic_reference_time` backward.
        const MAX_ATTEMPTS: usize = 16;
        const READY_TIMEOUT: DurationBoot = DurationBoot(5_000_000_000);
        const WAKER_READY_SLICE: DurationBoot = DurationBoot(20_000_000);
        const CALLING_TIMEOUT: DurationBoot = DurationBoot(100_000_000);
        const HOLD_MONO: DurationMono = DurationMono::from_millis(5);
        const HOLD_BOOT_TIMEOUT: DurationBoot = DurationBoot(50_000_000);
        const DONE_TIMEOUT: DurationBoot = DurationBoot(2_000_000_000);
        const RETRY_BACKOFF: DurationMono = DurationMono::from_millis(1);

        // `WakerArgs::state` transitions:
        // - `waker`: `STATE_IDLE -> STATE_READY` (after disabling IRQs) and `STATE_READY ->
        //   STATE_IDLE` (before re-enabling IRQs if `main` did not claim `STATE_GO` in the slice).
        // - `main`: `STATE_READY -> STATE_GO` (under `queue_lock_` with `fair_run_queue` empty) or
        //   `* -> STATE_ABORT` on early exit/retry.
        const STATE_IDLE: u8 = 0;
        const STATE_READY: u8 = 1;
        const STATE_GO: u8 = 2;
        const STATE_ABORT: u8 = 3;

        #[derive(Clone, Copy, PartialEq, Eq)]
        enum UnblockKind {
            Normal,
            Synchronous,
            List,
        }

        /// Handshake state shared between the test thread and `waker`. `Acquire`/`Release`/`AcqRel`
        /// suffice because each atomic pairs one-way flags or state steps with no store-buffering
        /// dependency across fields.
        struct WakerArgs {
            kind: UnblockKind,
            wakee: NonNull<Thread>,
            state: AtomicU8,
            /// Set immediately before calling `unblock_*_raw`; once true, `waker` unconditionally
            /// unblocks `wakee`, so `main` reads it both to confirm contention under `queue_lock_`
            /// and (after `join_waker`) to skip a redundant `wakee.resume()`.
            calling: AtomicBool,
            done: AtomicBool,
            exited: AtomicBool,
        }

        struct ContendedSample {
            pivot_before: SchedTime,
            slope_before: Slope,
            count_before: i32,
            weight_before: SchedWeight,
        }

        unsafe extern "C" fn noop_entry(_arg: *mut core::ffi::c_void) -> i32 {
            0
        }

        /// Joins `waker` unconditionally, panicking on `Err` (which aborts under kernel
        /// `panic = "abort"` instead of unwinding) so the caller never drops stack-local
        /// `WakerArgs` while `waker` might still be running, since `ThreadPtr::join`'s `# Safety`
        /// contract does not document infallibility for `InstantMono::INFINITE`.
        ///
        /// # Safety
        ///
        /// Same as `ThreadPtr::join(InstantMono::INFINITE)`: `waker` must be a valid, resumed,
        /// non-detached, non-forgotten thread distinct from the current thread, not previously
        /// joined, and with no concurrent join, detach, or forget; called in normal thread context
        /// where blocking is permitted with no locks, `Thread::get_list_lock()`, or
        /// `ChainLockTransaction` held and no live `&Thread` to it. On return, `waker` has been
        /// joined and the handle is invalidated (must not be used again).
        unsafe fn join_waker(waker: ThreadPtr) -> i32 {
            // SAFETY: Forwarded from this helper's `# Safety` contract.
            match unsafe { waker.join(InstantMono::INFINITE) } {
                Ok(code) => code,
                Err(status) => panic!("failed to join waker thread: {status:?}"),
            }
        }

        /// # Safety
        ///
        /// - `void_arg` must be non-null, properly aligned, and point to a live, initialized
        ///   `WakerArgs` with no conflicting `&mut` aliases until after this thread is joined.
        /// - `WakerArgs::wakee` must point to a valid, initialized, non-idle `Thread` in
        ///   `ThreadState::Initial` that is not in any `RunQueue`, `SaveStateList`, wait queue, or
        ///   `UnblockList` (`unblock_list_node` unlinked), has no live Rust references to it or
        ///   its `SchedulerState`/`SchedulerQueueState` before `unblock_*_raw`, is not resumed,
        ///   unblocked, enqueued, detached, forgotten, or joined by any other thread before this
        ///   thread is joined, and remains alive until after this thread is joined.
        /// - The caller starts this thread after `PerCpu::initialize_boot` in normal kernel thread
        ///   context with a valid current `Thread` (with an initialized preemption state),
        ///   initialized per-CPU `Scheduler`s, no active `ChainLockTransaction`, and no held
        ///   `queue_lock_`.
        unsafe extern "C" fn waker_entry(void_arg: *mut core::ffi::c_void) -> i32 {
            // SAFETY: Caller guarantees `void_arg` is non-null, aligned, and points to a live,
            // initialized `WakerArgs` with no `&mut` aliases until this thread is joined; its
            // non-atomic fields (`kind`, `wakee`) are immutable after creation.
            let arg = unsafe { &*void_arg.cast::<WakerArgs>() };
            let _mark_exited = DropGuard::new((), |()| {
                arg.exited.store(true, Ordering::Release);
            });
            // Keep preemption disabled so peer threads on this CPU do not preempt the worker
            // during the handshake and `reschedule_mask` cannot reschedule locally if
            // `cpus_to_reschedule` includes this CPU.
            let _preempt = AutoPreemptDisabler::new();

            let overall_start = current_boot_time();
            let irqd = loop {
                // Disable interrupts across each bounded `STATE_READY` slice so an IRQ on this
                // CPU cannot acquire the target CPU's `queue_lock_` after `main` commits
                // `STATE_GO` under that lock (which would stall both CPUs until timeout).
                let irqd = InterruptDisableGuard::new();
                if arg
                    .state
                    .compare_exchange(STATE_IDLE, STATE_READY, Ordering::AcqRel, Ordering::Acquire)
                    .is_err()
                {
                    return 1;
                }

                let slice_start = current_boot_time();
                let mut committed = false;
                while current_boot_time() - slice_start < WAKER_READY_SLICE {
                    match arg.state.load(Ordering::Acquire) {
                        STATE_GO => {
                            committed = true;
                            break;
                        }
                        STATE_ABORT => return 1,
                        _ => libarch::r#yield(),
                    }
                }
                if committed {
                    break irqd;
                }
                match arg.state.compare_exchange(
                    STATE_READY,
                    STATE_IDLE,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => {}
                    Err(STATE_GO) => break irqd,
                    Err(_) => return 1,
                }
                drop(irqd);
                if current_boot_time() - overall_start >= READY_TIMEOUT {
                    return 1;
                }
                libarch::r#yield();
            };

            let wakee_ptr = arg.wakee.as_ptr();
            ChainLockTransaction::until_done(
                NO_IRQ_SAVE_OPTION,
                clt_tag!("test_unblock_samples_time_under_queue_lock"),
                |token| -> TransactionResult<()> {
                    // SAFETY: `wakee_ptr` points to a valid `Thread` (caller contract), its lock
                    // is the first lock acquired in `token`, and the temporary `&ChainLock` ends
                    // at the semicolon before `unblock_*_raw` releases the lock.
                    unsafe { (*thread_get_lock(wakee_ptr)).acquire_first_in_chain(token) };
                    ChainLockTransaction::finalize(token);
                    arg.calling.store(true, Ordering::Release);
                    match arg.kind {
                        UnblockKind::Normal => {
                            // SAFETY: Caller contract guarantees `PerCpu::initialize_boot` has
                            // completed, per-CPU `Scheduler`s are initialized, the current CPU has
                            // a valid current `Thread` with an initialized preemption state,
                            // `TA_EXCL(queue_lock_)`, and `wakee_ptr` is a valid, initialized,
                            // non-idle `Thread` not in any `RunQueue` or `SaveStateList` with no
                            // live Rust references to it or its
                            // `SchedulerState`/`SchedulerQueueState`. Its lock is the sole lock
                            // held in the active, finalized transaction with no live proof or
                            // guard, interrupts are disabled by `irqd`, and preemption is disabled
                            // by `_preempt`.
                            unsafe { unblock_raw(wakee_ptr) };
                        }
                        UnblockKind::Synchronous => {
                            // SAFETY: Same as `UnblockKind::Normal` above.
                            unsafe { unblock_synchronous_raw(wakee_ptr) };
                        }
                        UnblockKind::List => {
                            pin_init::stack_pin_init!(let list = UnblockList::new());
                            // SAFETY: `arg.wakee` is a valid, live `Thread` whose
                            // `unblock_list_node` is unlinked (caller contract), it remains alive
                            // beyond list membership, and `unblock_list_raw`'s `# Safety`
                            // postcondition guarantees `list` is drained solely via `pop_back`
                            // without calling mutable element accessors.
                            unsafe { list.as_mut().push_back_raw(arg.wakee) };
                            // SAFETY: Same `unblock_*_raw` preconditions as `UnblockKind::Normal`
                            // above for the sole element `arg.wakee`; `list` is drained empty and
                            // `arg.wakee`'s lock is released before return.
                            unsafe { unblock_list_raw(list) };
                        }
                    }
                    TransactionResult::Value(())
                },
            );
            arg.done.store(true, Ordering::Release);
            drop(irqd);
            0
        }

        // SAFETY: Kernel unit tests run after `LK_INIT_LEVEL_THREADING`.
        let current = unsafe { ThreadPtr::current() };
        let this_cpu = BOOT_CPU_ID;
        let this_mask = cpu_num_to_mask(this_cpu);
        let others = peek_active_mask() & mp::get_online_mask() & !this_mask;
        if others == 0 {
            kprint::kprintln!("no second CPU, skipping test");
            return true;
        }
        let other_cpu = others.trailing_zeros() as CpuNum;
        let other_mask = cpu_num_to_mask(other_cpu);
        let wakee_weight = SchedulerState::convert_priority_to_weight(HIGHEST_PRIORITY);

        // SAFETY: `current` is the live executing thread; normal thread context with no spinlocks,
        // thread lock, queue lock, or `ChainLockTransaction` held.
        let previous_affinity = unsafe { current.set_cpu_affinity(this_mask) };
        let _restore_affinity = DropGuard::new((), |()| {
            // SAFETY: Runs after all inner `preempt` and queue-lock guards drop, back in normal
            // thread context on the live `current` thread with no locks or transaction held.
            let _ = unsafe { current.set_cpu_affinity(previous_affinity) };
        });

        // SAFETY: `current` is the live executing thread in normal thread context with no
        // spinlocks, thread lock, or `ChainLockTransaction` held; no `ThreadPtr` wrapper exists
        // for `Thread::snapshot_base_profile`, and the borrow ends at this call.
        let orig_profile = unsafe { current.as_ref() }.snapshot_base_profile();
        // Run at `LOWEST_PRIORITY` (weight 53/1024) while waking a `HIGHEST_PRIORITY` (1024/1024)
        // thread: `insert` invokes `update_fair_bandwidth_period` before calling `queue_thread`,
        // so `get_min_weight()` reads `active_thread_weight` (`53`) against the updated
        // `weight_total` (`1077`), satisfying `min_weight < weight_total * K_MIN_FAIR_UTILIZATION`
        // (0.10) and invoking `Affine::change_slope_at_monotonic_time`.
        let low_profile = SchedulerStateBaseProfile::fair(LOWEST_PRIORITY, true);
        // SAFETY: `current` is the live executing thread in normal thread context with no
        // spinlocks, `current`'s lock, or `ChainLockTransaction` held.
        unsafe { current.set_base_profile(&low_profile) };
        let _restore_profile = DropGuard::new((), |()| {
            // SAFETY: Runs after all inner `preempt` and queue-lock guards drop, back in normal
            // thread context on the live `current` thread with no locks or transaction held.
            // `ThreadPtr::set_base_profile` accepts `&SchedulerStateBaseProfile` (whose inner
            // `BaseProfile` field is private), so restoring `orig_profile` calls
            // `Thread::set_base_profile` directly.
            unsafe { current.as_ref() }.set_base_profile(&orig_profile);
        });

        for kind in [UnblockKind::Normal, UnblockKind::Synchronous, UnblockKind::List] {
            let mut completed = false;
            for attempt in 0..MAX_ATTEMPTS {
                // SAFETY: Null `t` allocates a new `Thread`, `noop_entry` ignores its argument,
                // `alt_trampoline` is `None`, blocking is permitted, and no `ChainLockTransaction`
                // is active. `init_wakee_guard` / `wakee_guard` below join `wakee` on every path.
                let wakee = unittest::unwrap_ok!(unsafe {
                    create_etc(
                        core::ptr::null_mut(),
                        b"unblock-now-wakee",
                        Some(noop_entry),
                        core::ptr::null_mut(),
                        &BaseProfile::new_fair(HIGHEST_PRIORITY),
                        None,
                    )
                });
                // SAFETY: `wakee` is a valid, unstarted `Thread`; normal thread context with no
                // locks or `ChainLockTransaction` held.
                let _ = unsafe { wakee.set_cpu_affinity(this_mask) };

                let init_wakee_guard = DropGuard::new(wakee, |wakee| {
                    // SAFETY: `wakee` is a valid, non-idle, unstarted, non-detached `Thread` not
                    // yet shared with any worker; `num_spinlocks_held() == 0` with no locks or
                    // `ChainLockTransaction` held, and it is joined once below.
                    unsafe { wakee.resume() };
                    // SAFETY: `wakee` was just resumed, is distinct from `current`, non-detached,
                    // non-forgotten, not previously joined, has no concurrent join/detach/forget,
                    // and blocking is permitted with no locks, `Thread::get_list_lock()`,
                    // `ChainLockTransaction`, or live `&Thread` held.
                    let res = unsafe { wakee.join(InstantMono::INFINITE) };
                    assert!(res.is_ok(), "failed to join unstarted wakee thread: {res:?}");
                });
                let wakee_nn = unittest::unwrap_some!(
                    NonNull::new(init_wakee_guard.as_raw()),
                    "ThreadPtr is non-null"
                );
                let args = WakerArgs {
                    kind,
                    wakee: wakee_nn,
                    state: AtomicU8::new(STATE_IDLE),
                    calling: AtomicBool::new(false),
                    done: AtomicBool::new(false),
                    exited: AtomicBool::new(false),
                };
                let wakee = DropGuard::dismiss(init_wakee_guard);
                let wakee_guard = DropGuard::new(wakee, |wakee| {
                    // `waker_guard` (declared below) drops first and joins `waker`, so `waker` can
                    // no longer unblock `wakee` or write `args.calling` (`wakee` itself may still
                    // be running if already unblocked, until `wakee.join` returns).
                    if !args.calling.load(Ordering::Acquire) {
                        // SAFETY: `wakee` is a valid, non-idle, unstarted, non-detached `Thread`
                        // with `num_spinlocks_held() == 0` and no locks or `ChainLockTransaction`
                        // held.
                        unsafe { wakee.resume() };
                    }
                    // SAFETY: `wakee` was resumed or unblocked, is distinct from `current`,
                    // non-detached, non-forgotten, not previously joined, has no concurrent
                    // join/detach/forget, and is not used after `Ok`; blocking is permitted with
                    // no locks, `Thread::get_list_lock()`, `ChainLockTransaction`, or live
                    // `&Thread` held.
                    let res = unsafe { wakee.join(InstantMono::INFINITE) };
                    assert!(res.is_ok(), "failed to join wakee thread: {res:?}");
                });

                // SAFETY: Null `t` allocates a new `Thread`, `alt_trampoline` is `None`, blocking
                // is permitted, and no `ChainLockTransaction` is active. `args` is non-null,
                // aligned, and outlives `waker` (joined via `waker_guard` before `args` drops)
                // with no `&mut` aliases. `args.wakee` is a freshly created unstarted non-idle
                // `Thread` not linked in any queue, has no live Rust references, is not resumed,
                // unblocked, enqueued, detached, forgotten, or joined by any other thread until
                // after `waker` is joined, and stays alive until `wakee_guard` joins it.
                // `create_etc` starts `waker_entry` after `PerCpu::initialize_boot` in normal
                // kernel thread context with a valid current `Thread` (with an initialized
                // preemption state), initialized per-CPU `Scheduler`s, no active
                // `ChainLockTransaction`, and no held `queue_lock_`.
                let waker = unittest::unwrap_ok!(unsafe {
                    create_etc(
                        core::ptr::null_mut(),
                        b"unblock-now-waker",
                        Some(waker_entry),
                        core::ptr::from_ref(&args).cast_mut().cast(),
                        &BaseProfile::new_fair(DEFAULT_PRIORITY),
                        None,
                    )
                });
                // SAFETY: `waker` is a valid, unstarted `Thread`; normal thread context with no
                // locks or `ChainLockTransaction` held.
                let _ = unsafe { waker.set_cpu_affinity(other_mask) };
                // SAFETY: `waker` is a valid, non-idle, unstarted, non-detached `Thread` with
                // `num_spinlocks_held() == 0` and no thread lock, `queue_lock_`, or
                // `ChainLockTransaction` held; `waker_guard` below joins it once.
                unsafe { waker.resume() };
                let waker_guard = DropGuard::new(waker, |waker| {
                    args.state.store(STATE_ABORT, Ordering::Release);
                    // SAFETY: `waker` was resumed above, is distinct from `current`, non-detached,
                    // non-forgotten, not previously joined, has no concurrent join/detach/forget,
                    // and is not used after return; `preempt` (declared below) drops first,
                    // leaving normal thread context with no locks, `Thread::get_list_lock()`,
                    // `ChainLockTransaction`, or live `&Thread` held.
                    let _ = unsafe { join_waker(waker) };
                });

                // Disable preemption (not interrupts) across the attempt so `this_cpu` cannot
                // switch to `wakee` before reading post-insert state, while heartbeats and
                // cross-CPU `mp::sync_exec` remain responsive outside the two short queue-lock
                // critical sections. `set_cpu_affinity` above migrated `current` to the
                // non-unpluggable `this_cpu` synchronously before returning.
                let preempt = AutoPreemptDisabler::new();
                unittest::assert_eq!(curr_cpu_num(), this_cpu);

                // Callers only mutate interior-mutable fields of `Scheduler`, matching
                // `scheduler_get`.
                let sched_ptr = core::ptr::from_ref(&PerCpu::get_current().scheduler).cast_mut();
                let ready_start = current_boot_time();
                let mut sample: Option<ContendedSample> = None;
                while current_boot_time() - ready_start < READY_TIMEOUT {
                    if args.exited.load(Ordering::Acquire) {
                        break;
                    }
                    if args.state.load(Ordering::Acquire) != STATE_READY {
                        libarch::r#yield();
                        continue;
                    }

                    // SAFETY: `sched_ptr` points to `this_cpu`'s initialized `'static` `Scheduler`
                    // and `queue_lock_` is not currently held.
                    let _q = unsafe { QueueLockIrqSaveGuard::acquire(sched_ptr) };
                    // Require an empty `fair_run_queue` before committing so no already-queued
                    // unpinned fair thread can be stolen (via out-of-scope `steal_work`) once `_q`
                    // drops before the second lock acquisition.
                    // SAFETY: `sched_ptr` is non-null, aligned, and points to `this_cpu`'s
                    // initialized `'static` `Scheduler`. `_q` holds its `queue_lock_`, so
                    // `fair_run_queue()` points to an initialized `RunQueue` with no concurrent
                    // `&mut RunQueue` and no `&mut RustSchedulerState`, and the temporary
                    // `&RunQueue` borrow ends at the semicolon before `_q` drops.
                    let queue_empty = unsafe { (*(*sched_ptr).fair_run_queue()).is_empty() };
                    if !queue_empty {
                        args.state.store(STATE_ABORT, Ordering::Release);
                        break;
                    }
                    if args
                        .state
                        .compare_exchange(
                            STATE_READY,
                            STATE_GO,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_err()
                    {
                        continue;
                    }

                    let calling_start = current_boot_time();
                    while !args.calling.load(Ordering::Acquire)
                        && !args.exited.load(Ordering::Acquire)
                        && current_boot_time() - calling_start < CALLING_TIMEOUT
                    {
                        libarch::r#yield();
                    }
                    if !args.calling.load(Ordering::Acquire) {
                        args.state.store(STATE_ABORT, Ordering::Release);
                        break;
                    }

                    let hold_mono_end = current_mono_time() + HOLD_MONO;
                    let hold_boot_start = current_boot_time();
                    while current_mono_time() < hold_mono_end
                        && current_boot_time() - hold_boot_start < HOLD_BOOT_TIMEOUT
                    {
                        libarch::r#yield();
                    }
                    let pivot_before = SchedTime::from_raw(current_mono_time().into_nanos());
                    // SAFETY: `sched_ptr` is valid and `_q` holds its `queue_lock_`, guarding
                    // `fair_affine_transform`, `runnable_task_count`, and `weight_total`. Using a
                    // raw field projection preserves `Scheduler::state`'s no-`&mut` invariant, and
                    // the temporary `&Affine`/`&mut Affine` borrows end before `_q` drops.
                    let (slope_before, count_before, weight_before) = unsafe {
                        let affine = &raw mut (*(*sched_ptr).state.get()).fair_affine_transform;
                        let slope = (*affine).slope;
                        let var_before = (*affine).monotonic_to_variable(pivot_before);
                        (*affine).snap(pivot_before, var_before);
                        (slope, (*sched_ptr).runnable_task_count(), (*sched_ptr).weight_total())
                    };
                    sample = Some(ContendedSample {
                        pivot_before,
                        slope_before,
                        count_before,
                        weight_before,
                    });
                    break;
                }

                let mut post_state = None;
                if sample.is_some() {
                    let done_start = current_boot_time();
                    while !args.done.load(Ordering::Acquire)
                        && !args.exited.load(Ordering::Acquire)
                        && current_boot_time() - done_start < DONE_TIMEOUT
                    {
                        libarch::r#yield();
                    }
                    let observed_done = args.done.load(Ordering::Acquire);

                    // SAFETY: `sched_ptr` points to `this_cpu`'s initialized `'static` `Scheduler`
                    // (pinned by `preempt`) and `queue_lock_` is not currently held.
                    let _q = unsafe { QueueLockIrqSaveGuard::acquire(sched_ptr) };
                    // SAFETY: `sched_ptr` is valid and `_q` holds its `queue_lock_`, guarding
                    // `fair_affine_transform`, `runnable_task_count`, and `weight_total`. The
                    // shared borrow of `fair_affine_transform` avoids forming `&mut
                    // RustSchedulerState` and ends before `_q` drops.
                    let (pivot_after, slope_after, count_after, weight_after) = unsafe {
                        let affine = &(*(*sched_ptr).state.get()).fair_affine_transform;
                        (
                            affine.monotonic_reference_time,
                            affine.slope,
                            (*sched_ptr).runnable_task_count(),
                            (*sched_ptr).weight_total(),
                        )
                    };
                    post_state =
                        Some((observed_done, pivot_after, slope_after, count_after, weight_after));
                }
                args.state.store(STATE_ABORT, Ordering::Release);
                drop(preempt);

                let waker = DropGuard::dismiss(waker_guard);
                // SAFETY: `waker` was resumed above, is distinct from `current`, non-detached,
                // non-forgotten, not previously joined, has no concurrent join/detach/forget, and
                // is not used after return; `preempt` and all queue-lock guards have been dropped,
                // leaving normal thread context with no locks, `Thread::get_list_lock()`,
                // `ChainLockTransaction`, or live `&Thread` held.
                let waker_ret = unsafe { join_waker(waker) };

                let wakee = DropGuard::dismiss(wakee_guard);
                if !args.calling.load(Ordering::Acquire) {
                    // SAFETY: `waker` was joined above; `wakee` is a valid, non-idle, unstarted,
                    // non-detached `Thread` with `num_spinlocks_held() == 0` and no locks or
                    // `ChainLockTransaction` held.
                    unsafe { wakee.resume() };
                }
                // SAFETY: `waker` was joined above and `wakee` was resumed or unblocked; it is
                // distinct from `current`, non-detached, non-forgotten, not previously joined, has
                // no concurrent join/detach/forget, and is not used after `Ok`. Blocking is
                // permitted with no locks, `Thread::get_list_lock()`, `ChainLockTransaction`, or
                // live `&Thread` held.
                let wakee_ret = unsafe { wakee.join(InstantMono::INFINITE) };
                unittest::expect_true!(wakee_ret == Ok(0));

                if let (
                    Some(sample),
                    Some((observed_done, pivot_after, slope_after, count_after, weight_after)),
                ) = (sample, post_state)
                    && observed_done
                    && count_after == sample.count_before + 1
                    && weight_after == sample.weight_before + wakee_weight
                {
                    unittest::expect_eq!(waker_ret, 0);
                    unittest::expect_ne!(
                        slope_after.raw_value(),
                        sample.slope_before.raw_value(),
                        "expected fair slope change when inserting highest-priority thread"
                    );
                    unittest::expect_ge!(
                        pivot_after.raw_value(),
                        sample.pivot_before.raw_value(),
                        "unblock moved fair_affine_transform.monotonic_reference_time backward"
                    );
                    completed = true;
                    break;
                }

                if attempt + 1 < MAX_ATTEMPTS {
                    unittest::expect_ok!(
                        sleep_relative(RETRY_BACKOFF),
                        "retry backoff sleep failed"
                    );
                }
            }
            unittest::expect_true!(
                completed,
                "failed to capture an unperturbed contended unblock sample"
            );
        }
    }

    /// Verifies reschedule migration samples monotonic time under the target queue lock.
    #[test]
    fn test_reschedule_migration_samples_time_under_queue_lock() {
        // Holds the target CPU's `queue_lock_` while a peer CPU migrates its running thread onto
        // this CPU via `set_cpu_affinity` -> `reschedule_common` (`current_is_migrating`),
        // confirming a stalled migration cannot move
        // `fair_affine_transform.monotonic_reference_time` backward.
        const MAX_ATTEMPTS: usize = 16;
        const READY_TIMEOUT: DurationBoot = DurationBoot(5_000_000_000);
        const MIGRATOR_READY_SLICE: DurationBoot = DurationBoot(20_000_000);
        const CALLING_TIMEOUT: DurationBoot = DurationBoot(100_000_000);
        const HOLD_MONO: DurationMono = DurationMono::from_millis(5);
        const HOLD_BOOT_TIMEOUT: DurationBoot = DurationBoot(50_000_000);
        const INSERT_TIMEOUT: DurationBoot = DurationBoot(2_000_000_000);
        const POLL_INTERVAL: DurationBoot = DurationBoot(100_000);
        const RETRY_BACKOFF: DurationMono = DurationMono::from_millis(1);

        const STATE_IDLE: u8 = 0;
        const STATE_READY: u8 = 1;
        const STATE_GO: u8 = 2;
        const STATE_ABORT: u8 = 3;

        /// Handshake state shared between the test thread and `migrator`. `Acquire`/`Release`/
        /// `AcqRel` suffice because each atomic pairs one-way flags or state steps with no
        /// store-buffering dependency across fields.
        struct MigratorArgs {
            target_mask: CpuMask,
            state: AtomicU8,
            calling: AtomicBool,
            exited: AtomicBool,
            migrated_cpu: AtomicU32,
        }

        struct ContendedSample {
            pivot_before: SchedTime,
            slope_before: Slope,
            count_before: i32,
            weight_before: SchedWeight,
        }

        /// Joins `migrator` unconditionally, panicking on `Err` (which aborts under kernel
        /// `panic = "abort"` instead of unwinding) so the caller never drops stack-local
        /// `MigratorArgs` while `migrator` might still be running.
        ///
        /// # Safety
        ///
        /// Same as `ThreadPtr::join(InstantMono::INFINITE)`: `migrator` must be a valid, resumed,
        /// non-detached, non-forgotten thread distinct from the current thread, not previously
        /// joined, and with no concurrent join, detach, or forget; called in normal thread context
        /// where blocking is permitted with no locks, `Thread::get_list_lock()`, or
        /// `ChainLockTransaction` held and no live `&Thread` to it. On return, `migrator` has been
        /// joined and the handle is invalidated (must not be used again).
        unsafe fn join_migrator(migrator: ThreadPtr) -> i32 {
            // SAFETY: Forwarded from this helper's `# Safety` contract.
            match unsafe { migrator.join(InstantMono::INFINITE) } {
                Ok(code) => code,
                Err(status) => panic!("failed to join migrator thread: {status:?}"),
            }
        }

        /// # Safety
        ///
        /// - `void_arg` must be non-null, properly aligned, and point to a live, initialized
        ///   `MigratorArgs` with no conflicting `&mut` aliases until after this thread is joined.
        /// - `MigratorArgs::target_mask` must overlap at least one active CPU.
        /// - The caller starts this thread after `PerCpu::initialize_boot` in normal kernel thread
        ///   context with a valid current `Thread` (with an initialized preemption state),
        ///   interrupts and preemption enabled, no active `ChainLockTransaction`, and no held
        ///   thread lock or `queue_lock_`.
        unsafe extern "C" fn migrator_entry(void_arg: *mut core::ffi::c_void) -> i32 {
            // SAFETY: Caller guarantees `void_arg` is non-null, aligned, and points to a live,
            // initialized `MigratorArgs` with no `&mut` aliases until this thread is joined; its
            // non-atomic field (`target_mask`) is immutable after creation.
            let arg = unsafe { &*void_arg.cast::<MigratorArgs>() };
            let _mark_exited = DropGuard::new((), |()| {
                arg.exited.store(true, Ordering::Release);
            });

            let overall_start = current_boot_time();
            let irqd = loop {
                // Disable interrupts across each bounded `STATE_READY` slice so an IRQ on this
                // CPU cannot acquire the target CPU's `queue_lock_` after `main` commits
                // `STATE_GO` under that lock.
                let irqd = InterruptDisableGuard::new();
                if arg
                    .state
                    .compare_exchange(STATE_IDLE, STATE_READY, Ordering::AcqRel, Ordering::Acquire)
                    .is_err()
                {
                    return 1;
                }

                let slice_start = current_boot_time();
                let mut committed = false;
                while current_boot_time() - slice_start < MIGRATOR_READY_SLICE {
                    match arg.state.load(Ordering::Acquire) {
                        STATE_GO => {
                            committed = true;
                            break;
                        }
                        STATE_ABORT => return 1,
                        _ => libarch::r#yield(),
                    }
                }
                if committed {
                    break irqd;
                }
                match arg.state.compare_exchange(
                    STATE_READY,
                    STATE_IDLE,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => {}
                    Err(STATE_GO) => break irqd,
                    Err(_) => return 1,
                }
                drop(irqd);
                if current_boot_time() - overall_start >= READY_TIMEOUT {
                    return 1;
                }
                libarch::r#yield();
            };

            arg.calling.store(true, Ordering::Release);
            // Re-enable interrupts before migrating so `set_cpu_affinity` runs in normal thread
            // context and triggers `reschedule_common` synchronously on this CPU.
            drop(irqd);

            // SAFETY: Kernel unit tests run after `LK_INIT_LEVEL_THREADING` and
            // `PerCpu::initialize_boot`.
            let current = unsafe { ThreadPtr::current() };
            // SAFETY: `current` is the live executing thread in normal kernel thread context
            // (after `PerCpu::initialize_boot`, `irqd` dropped so interrupts and preemption are
            // enabled, no spinlocks, thread lock, `queue_lock_`, or `ChainLockTransaction` held),
            // and `arg.target_mask` overlaps an active CPU per caller contract.
            let _ = unsafe { current.set_cpu_affinity(arg.target_mask) };
            arg.migrated_cpu.store(curr_cpu_num(), Ordering::Release);
            0
        }

        // SAFETY: Kernel unit tests run after `LK_INIT_LEVEL_THREADING`.
        let current = unsafe { ThreadPtr::current() };
        let this_cpu = BOOT_CPU_ID;
        let this_mask = cpu_num_to_mask(this_cpu);
        let others = peek_active_mask() & mp::get_online_mask() & !this_mask;
        if others == 0 {
            kprint::kprintln!("no second CPU, skipping test");
            return true;
        }
        let other_cpu = others.trailing_zeros() as CpuNum;
        let other_mask = cpu_num_to_mask(other_cpu);
        let migrator_weight = SchedulerState::convert_priority_to_weight(HIGHEST_PRIORITY);

        // SAFETY: `current` is the live executing thread; normal thread context with no spinlocks,
        // thread lock, queue lock, or `ChainLockTransaction` held.
        let previous_affinity = unsafe { current.set_cpu_affinity(this_mask) };
        let _restore_affinity = DropGuard::new((), |()| {
            // SAFETY: Runs after all inner `preempt` and queue-lock guards drop, back in normal
            // thread context on the live `current` thread with no locks or transaction held.
            let _ = unsafe { current.set_cpu_affinity(previous_affinity) };
        });

        // SAFETY: `current` is the live executing thread in normal thread context with no
        // spinlocks, thread lock, or `ChainLockTransaction` held; no `ThreadPtr` wrapper exists
        // for `Thread::snapshot_base_profile`, and the borrow ends at this call.
        let orig_profile = unsafe { current.as_ref() }.snapshot_base_profile();
        // Run at `LOWEST_PRIORITY` (weight 53/1024) while migrating a `HIGHEST_PRIORITY`
        // (1024/1024) thread onto `this_cpu`, ensuring `insert` invokes
        // `Affine::change_slope_at_monotonic_time`.
        let low_profile = SchedulerStateBaseProfile::fair(LOWEST_PRIORITY, true);
        // SAFETY: `current` is the live executing thread in normal thread context with no
        // spinlocks, `current`'s lock, or `ChainLockTransaction` held.
        unsafe { current.set_base_profile(&low_profile) };
        let _restore_profile = DropGuard::new((), |()| {
            // SAFETY: Runs after all inner `preempt` and queue-lock guards drop, back in normal
            // thread context on the live `current` thread with no locks or transaction held.
            unsafe { current.as_ref() }.set_base_profile(&orig_profile);
        });

        let mut completed = false;
        for attempt in 0..MAX_ATTEMPTS {
            let args = MigratorArgs {
                target_mask: this_mask,
                state: AtomicU8::new(STATE_IDLE),
                calling: AtomicBool::new(false),
                exited: AtomicBool::new(false),
                migrated_cpu: AtomicU32::new(INVALID_CPU),
            };
            // SAFETY: Null `t` allocates a new `Thread`, `alt_trampoline` is `None`, blocking is
            // permitted, and no `ChainLockTransaction` is active. `args` is non-null, aligned, and
            // outlives `migrator` (joined via `migrator_guard` before `args` drops) with no `&mut`
            // aliases. `this_mask` targets the active, non-unpluggable `BOOT_CPU_ID`. `create_etc`
            // starts `migrator_entry` after `PerCpu::initialize_boot` in normal kernel thread
            // context with a valid current `Thread` (with an initialized preemption state),
            // interrupts and preemption enabled, no active `ChainLockTransaction`, and no held
            // thread lock or `queue_lock_`.
            let migrator = unittest::unwrap_ok!(unsafe {
                create_etc(
                    core::ptr::null_mut(),
                    b"resched-mig-now",
                    Some(migrator_entry),
                    core::ptr::from_ref(&args).cast_mut().cast(),
                    &BaseProfile::new_fair(HIGHEST_PRIORITY),
                    None,
                )
            });
            // SAFETY: `migrator` is a valid, unstarted `Thread`; normal thread context with no
            // locks or `ChainLockTransaction` held.
            let _ = unsafe { migrator.set_cpu_affinity(other_mask) };
            // SAFETY: `migrator` is a valid, non-idle, unstarted, non-detached `Thread` with
            // `num_spinlocks_held() == 0` and no thread lock, `queue_lock_`, or
            // `ChainLockTransaction` held; `migrator_guard` below joins it once.
            unsafe { migrator.resume() };
            let migrator_guard = DropGuard::new(migrator, |migrator| {
                args.state.store(STATE_ABORT, Ordering::Release);
                // SAFETY: `migrator` was resumed above, is distinct from `current`, non-detached,
                // non-forgotten, not previously joined, has no concurrent join/detach/forget, and
                // is not used after return; `preempt` (declared below) drops first, leaving normal
                // thread context with no locks, `Thread::get_list_lock()`, `ChainLockTransaction`,
                // or live `&Thread` held.
                let _ = unsafe { join_migrator(migrator) };
            });

            // Disable preemption (not interrupts) across the attempt so `this_cpu` cannot switch
            // to `migrator` before reading post-insert state.
            let preempt = AutoPreemptDisabler::new();
            unittest::assert_eq!(curr_cpu_num(), this_cpu);

            let sched_ptr = core::ptr::from_ref(&PerCpu::get_current().scheduler).cast_mut();
            let ready_start = current_boot_time();
            let mut sample: Option<ContendedSample> = None;
            while current_boot_time() - ready_start < READY_TIMEOUT {
                if args.exited.load(Ordering::Acquire) {
                    break;
                }
                if args.state.load(Ordering::Acquire) != STATE_READY {
                    libarch::r#yield();
                    continue;
                }

                // SAFETY: `sched_ptr` points to `this_cpu`'s initialized `'static` `Scheduler` and
                // `queue_lock_` is not currently held.
                let _q = unsafe { QueueLockIrqSaveGuard::acquire(sched_ptr) };
                // SAFETY: `sched_ptr` is non-null, aligned, and points to `this_cpu`'s initialized
                // `'static` `Scheduler`. `_q` holds its `queue_lock_`, so `fair_run_queue()`
                // points to an initialized `RunQueue` with no concurrent `&mut RunQueue` and no
                // `&mut RustSchedulerState`, and the temporary borrow ends at the semicolon before
                // `_q` drops.
                let queue_empty = unsafe { (*(*sched_ptr).fair_run_queue()).is_empty() };
                if !queue_empty {
                    args.state.store(STATE_ABORT, Ordering::Release);
                    break;
                }
                if args
                    .state
                    .compare_exchange(STATE_READY, STATE_GO, Ordering::AcqRel, Ordering::Acquire)
                    .is_err()
                {
                    continue;
                }

                let calling_start = current_boot_time();
                while !args.calling.load(Ordering::Acquire)
                    && !args.exited.load(Ordering::Acquire)
                    && current_boot_time() - calling_start < CALLING_TIMEOUT
                {
                    libarch::r#yield();
                }
                if !args.calling.load(Ordering::Acquire) {
                    args.state.store(STATE_ABORT, Ordering::Release);
                    break;
                }

                let hold_mono_end = current_mono_time() + HOLD_MONO;
                let hold_boot_start = current_boot_time();
                while current_mono_time() < hold_mono_end
                    && current_boot_time() - hold_boot_start < HOLD_BOOT_TIMEOUT
                {
                    libarch::r#yield();
                }
                let pivot_before = SchedTime::from_raw(current_mono_time().into_nanos());
                // SAFETY: `sched_ptr` is valid and `_q` holds its `queue_lock_`, guarding
                // `fair_affine_transform`, `runnable_task_count`, and `weight_total`. Using a raw
                // field projection preserves `Scheduler::state`'s no-`&mut` invariant, and the
                // temporary `&Affine`/`&mut Affine` borrows end before `_q` drops.
                let (slope_before, count_before, weight_before) = unsafe {
                    let affine = &raw mut (*(*sched_ptr).state.get()).fair_affine_transform;
                    let slope = (*affine).slope;
                    let var_before = (*affine).monotonic_to_variable(pivot_before);
                    (*affine).snap(pivot_before, var_before);
                    (slope, (*sched_ptr).runnable_task_count(), (*sched_ptr).weight_total())
                };
                sample = Some(ContendedSample {
                    pivot_before,
                    slope_before,
                    count_before,
                    weight_before,
                });
                break;
            }

            let mut post_state = None;
            if let Some(ref sample) = sample {
                let insert_start = current_boot_time();
                while !args.exited.load(Ordering::Acquire)
                    && current_boot_time() - insert_start < INSERT_TIMEOUT
                {
                    // Yield without `queue_lock_` held so `migrator` on `other_cpu` can acquire
                    // `this_cpu`'s `queue_lock_` and finish `target.insert(...)` uncontended.
                    let poll_start = current_boot_time();
                    while current_boot_time() - poll_start < POLL_INTERVAL {
                        libarch::r#yield();
                    }

                    // SAFETY: `sched_ptr` points to `this_cpu`'s initialized `'static` `Scheduler`
                    // (pinned by `preempt`) and `queue_lock_` is not currently held.
                    let _q = unsafe { QueueLockIrqSaveGuard::acquire(sched_ptr) };
                    // SAFETY: `sched_ptr` is valid and `_q` holds its `queue_lock_`, guarding
                    // `fair_affine_transform`, `runnable_task_count`, and `weight_total`. The
                    // shared borrow of `fair_affine_transform` avoids forming `&mut
                    // RustSchedulerState` and ends before `_q` drops.
                    let (pivot_after, slope_after, count_after, weight_after) = unsafe {
                        let affine = &(*(*sched_ptr).state.get()).fair_affine_transform;
                        (
                            affine.monotonic_reference_time,
                            affine.slope,
                            (*sched_ptr).runnable_task_count(),
                            (*sched_ptr).weight_total(),
                        )
                    };
                    if count_after > sample.count_before {
                        post_state = Some((pivot_after, slope_after, count_after, weight_after));
                        break;
                    }
                }
            }
            args.state.store(STATE_ABORT, Ordering::Release);
            drop(preempt);

            let migrator = DropGuard::dismiss(migrator_guard);
            // SAFETY: `migrator` was resumed above, is distinct from `current`, non-detached,
            // non-forgotten, not previously joined, has no concurrent join/detach/forget, and is
            // not used after return; `preempt` and all queue-lock guards have been dropped,
            // leaving normal thread context with no locks, `Thread::get_list_lock()`,
            // `ChainLockTransaction`, or live `&Thread` held.
            let migrator_ret = unsafe { join_migrator(migrator) };

            if let (Some(sample), Some((pivot_after, slope_after, count_after, weight_after))) =
                (sample, post_state)
                && migrator_ret == 0
                && args.migrated_cpu.load(Ordering::Acquire) == this_cpu
                && count_after == sample.count_before + 1
                && weight_after == sample.weight_before + migrator_weight
            {
                unittest::expect_ne!(
                    slope_after.raw_value(),
                    sample.slope_before.raw_value(),
                    "expected fair slope change when migrating highest-priority thread"
                );
                unittest::expect_ge!(
                    pivot_after.raw_value(),
                    sample.pivot_before.raw_value(),
                    "reschedule migration moved fair_affine_transform.monotonic_reference_time \
                     backward"
                );
                completed = true;
                break;
            }

            if attempt + 1 < MAX_ATTEMPTS {
                unittest::expect_ok!(sleep_relative(RETRY_BACKOFF), "retry backoff sleep failed");
            }
        }
        unittest::expect_true!(
            completed,
            "failed to capture an unperturbed contended reschedule migration sample"
        );
    }

    /// Helper for `test_set_cpu_affinity_blocked_read_lock` covering a single `BrwLock` PI policy.
    fn run_set_cpu_affinity_blocked_read_lock<P: BrwLockEnablePi>() -> bool {
        (unittest::subtest!(|| {
            const WAIT_TIMEOUT: DurationMono = DurationMono::from_millis(5000);
            const POLL_INTERVAL: DurationMono = DurationMono::from_millis(1);
            const CONTEND_TIMEOUT: DurationMono = DurationMono::from_millis(100);
            const MAX_ROUNDS: u32 = 10;
            const GO_ABORT: u32 = u32::MAX;

            struct ReaderCtx<'a, P: BrwLockEnablePi> {
                lock: &'a BrwLock<P>,
                acquired_cpu: AtomicU32,
            }

            /// # Safety
            /// `arg` must point to a valid, live `ReaderCtx<'_, P>` until this thread is joined.
            unsafe extern "C" fn reader_entry<P: BrwLockEnablePi>(
                arg: *mut core::ffi::c_void,
            ) -> i32 {
                // SAFETY: Per caller contract, `arg` points to a live `ReaderCtx<'_, P>`.
                let ctx = unsafe { &*arg.cast::<ReaderCtx<'_, P>>() };
                // SAFETY: Running in kernel thread context; released on this same thread below.
                unsafe { ctx.lock.read_acquire() };
                ctx.acquired_cpu.store(curr_cpu_num(), Ordering::Release);
                // SAFETY: This thread holds `ctx.lock` for read, and `ctx.lock` remains live until
                // this thread is joined.
                unsafe { ctx.lock.read_release() };
                0
            }

            struct SetterCtx {
                reader: ThreadPtr,
                affinity_type: AffinityType,
                target_mask: CpuMask,
                ready: AtomicBool,
                go_round: AtomicU32,
                done_round: AtomicU32,
                previous: AtomicU32,
            }

            /// # Safety
            /// `arg` must point to a valid, live `SetterCtx` whose `reader` stays live until this
            /// thread is joined.
            unsafe extern "C" fn setter_entry(arg: *mut core::ffi::c_void) -> i32 {
                // SAFETY: Per caller contract, `arg` points to a live `SetterCtx`.
                let ctx = unsafe { &*arg.cast::<SetterCtx>() };
                ctx.ready.store(true, Ordering::Release);
                let mut next_round = 1u32;
                loop {
                    let command = ctx.go_round.load(Ordering::Acquire);
                    if command == GO_ABORT {
                        return 0;
                    }
                    if command < next_round {
                        libarch::r#yield();
                        continue;
                    }
                    // SAFETY: `ctx.reader` is live per caller contract, and no
                    // `ChainLockTransaction` or lock is held here.
                    let prev = unsafe {
                        Scheduler::set_cpu_affinity(
                            ctx.reader.as_raw(),
                            ctx.target_mask,
                            ctx.affinity_type,
                        )
                    };
                    ctx.previous.store(prev, Ordering::Release);
                    ctx.done_round.store(next_round, Ordering::Release);
                    next_round += 1;
                }
            }

            // Stay on the boot CPU so `other_cpu` is distinct from the wait-queue lock holder.
            // SAFETY: Kernel unit tests run in normal thread context with no thread lock, scheduler
            // queue lock, or `ChainLockTransaction` held.
            let previous_affinity =
                unsafe { ThreadPtr::current().set_cpu_affinity(cpu_num_to_mask(BOOT_CPU_ID)) };
            let _restore_affinity = zr::defer(move || {
                // SAFETY: As above.
                let _ = unsafe { ThreadPtr::current().set_cpu_affinity(previous_affinity) };
            });
            let this_mask = cpu_num_to_mask(BOOT_CPU_ID);
            unittest::assert_eq!(BOOT_CPU_ID, curr_cpu_num());

            // Declare `lock`, `reader_ctx`, and `join_reader` before `release_write` so early
            // returns release the write lock first, then join `reader`, then drop `lock`.
            pin_init::stack_pin_init!(let lock = BrwLock::<P>::init());
            let lock: &BrwLock<P> = lock.into_ref().get_ref();
            let reader_ctx = ReaderCtx { lock, acquired_cpu: AtomicU32::new(INVALID_CPU) };
            let reader_slot: Cell<Option<ThreadPtr>> = Cell::new(None);
            let mut join_reader = zr::defer(|| {
                if let Some(reader) = reader_slot.get() {
                    // SAFETY: `reader` is a non-detached thread resumed below and not yet joined;
                    // `release_write` already dropped, unblocking it so `join` can return.
                    let _ = unsafe { reader.join(InstantMono::INFINITE) };
                }
            });

            // SAFETY: Kernel unit test runs in normal thread context; released on this same thread
            // by `release_write` or explicitly below.
            unsafe { lock.write_acquire() };
            let mut release_write = zr::defer(|| {
                // SAFETY: This thread holds `lock` for write until this guard runs or is cancelled.
                unsafe { lock.write_release() };
            });

            // SAFETY: A null `t` allocates the `Thread`, `reader_ctx` outlives `reader`, blocking
            // is permitted, and no `ChainLockTransaction` is active.
            let reader = unittest::unwrap_ok!(unsafe {
                create_etc(
                    core::ptr::null_mut(),
                    b"affinity-blocked-reader",
                    Some(reader_entry::<P>),
                    core::ptr::from_ref(&reader_ctx).cast_mut().cast(),
                    &BaseProfile::new_fair(DEFAULT_PRIORITY),
                    None,
                )
            });
            // SAFETY: `reader` was just created and not yet resumed or joined, and no lock or
            // `ChainLockTransaction` is held.
            unsafe { reader.resume() };
            reader_slot.set(Some(reader));

            // Wait for `reader` to block on `lock` and leave its scheduler.
            let block_deadline = current_mono_time() + WAIT_TIMEOUT;
            let mut wq_ptr: *mut WaitQueueBase = core::ptr::null_mut();
            while current_mono_time() < block_deadline {
                {
                    // SAFETY: `reader` stays live until joined below.
                    let reader_lock = unsafe { &*thread_get_lock(reader.as_raw()) };
                    single_chain_lock_guard!(
                        _guard,
                        IRQ_SAVE_OPTION,
                        reader_lock,
                        clt_tag!("test_set_cpu_affinity_blocked_read_lock_poll")
                    );
                    // SAFETY: `reader` is live and `reader_lock` is held exclusively.
                    let state_ptr = unsafe { Thread::scheduler_state_raw(reader.as_raw()) };
                    // SAFETY: `reader_lock` is held exclusively.
                    let (state, curr_cpu) = unsafe { ((*state_ptr).state, (*state_ptr).curr_cpu) };
                    if state == ThreadStateKind::BlockedReadLock && curr_cpu == INVALID_CPU {
                        // SAFETY: `reader` is live, `reader_lock` is held via the raw guard only,
                        // and no `ChainLockProof` or `OwnerGuard` for `reader` is live.
                        wq_ptr = unsafe { thread_blocking_wait_queue(reader.as_raw()) };
                        break;
                    }
                }
                unittest::expect_ok!(sleep_relative(POLL_INTERVAL));
            }
            unittest::assert_true!(
                !wq_ptr.is_null(),
                "reader did not enter BlockedReadLock in a wait queue"
            );

            let others = peek_active_mask() & mp::get_online_mask() & !this_mask;
            let expected_wake_cpu = if others == 0 {
                kprint::kprintln!("no second CPU, skipping wait-queue lock contention check");
                // SAFETY: `reader` is live and no lock or `ChainLockTransaction` is held.
                let (prev_hard, prev_soft, cur_hard, cur_soft) = unsafe {
                    (
                        Scheduler::set_cpu_affinity(reader.as_raw(), this_mask, AffinityType::Hard),
                        Scheduler::set_cpu_affinity(reader.as_raw(), this_mask, AffinityType::Soft),
                        reader.get_cpu_affinity(),
                        reader.get_soft_cpu_affinity(),
                    )
                };
                unittest::expect_eq!(prev_hard, CPU_MASK_ALL);
                unittest::expect_eq!(prev_soft, CPU_MASK_ALL);
                unittest::expect_eq!(cur_hard, this_mask);
                unittest::expect_eq!(cur_soft, this_mask);
                BOOT_CPU_ID
            } else {
                let other_cpu = others.trailing_zeros() as CpuNum;
                let other_mask = cpu_num_to_mask(other_cpu);

                for (affinity_type, final_mask) in
                    [(AffinityType::Hard, other_mask), (AffinityType::Soft, this_mask)]
                {
                    let setter_ctx = SetterCtx {
                        reader,
                        affinity_type,
                        target_mask: final_mask,
                        ready: AtomicBool::new(false),
                        go_round: AtomicU32::new(0),
                        done_round: AtomicU32::new(0),
                        previous: AtomicU32::new(0),
                    };
                    // SAFETY: A null `t` allocates the `Thread`, `setter_ctx` and `reader` outlive
                    // `setter`, blocking is permitted, and no `ChainLockTransaction` is active.
                    let setter = unittest::unwrap_ok!(unsafe {
                        create_etc(
                            core::ptr::null_mut(),
                            b"affinity-blocked-setter",
                            Some(setter_entry),
                            core::ptr::from_ref(&setter_ctx).cast_mut().cast(),
                            &BaseProfile::new_fair(DEFAULT_PRIORITY),
                            None,
                        )
                    });
                    // SAFETY: `setter` is newly created and not yet resumed or joined, `other_cpu`
                    // is active and online, and no lock or `ChainLockTransaction` is held.
                    unsafe {
                        let _ = setter.set_cpu_affinity(other_mask);
                        setter.resume();
                    }
                    let mut join_setter = zr::defer(|| {
                        setter_ctx.go_round.store(GO_ABORT, Ordering::Release);
                        // SAFETY: `setter` was resumed above and is joined once before `setter_ctx`
                        // and `reader` are destroyed.
                        let _ = unsafe { setter.join(InstantMono::INFINITE) };
                    });

                    let ready_deadline = current_mono_time() + WAIT_TIMEOUT;
                    while !setter_ctx.ready.load(Ordering::Acquire) {
                        unittest::assert_true!(current_mono_time() < ready_deadline);
                        thread_yield();
                    }

                    let mut expected_prev = CPU_MASK_ALL;
                    let mut observed_contender = false;
                    let mut completed_while_held = false;
                    for round in 1..=MAX_ROUNDS {
                        // Acquire `wq_ref`'s lock before releasing `setter` for this round so
                        // `setter` receives a younger `ChainLockTransaction` token and must record
                        // `other_cpu` as a backed-off contender if it acquires `wq_ref`'s lock.
                        let (had_before, contended, done_early) = {
                            // SAFETY: `wq_ptr` points to `lock`'s wait queue, which stays live
                            // while `reader` is blocked in it (until `lock.write_release()` below),
                            // and `WaitQueueBase` contains no `Freeze` bytes.
                            let wq_ref: &WaitQueueBase = unsafe { &*wq_ptr };
                            single_chain_lock_guard_owned!(
                                _wq_guard,
                                wq_ref,
                                IRQ_SAVE_OPTION,
                                clt_tag!("test_set_cpu_affinity_blocked_read_lock_wq")
                            );
                            let had_before = wq_ref.get_lock().has_contender(other_cpu);
                            setter_ctx.go_round.store(round, Ordering::Release);
                            let spin_deadline = current_mono_time() + CONTEND_TIMEOUT;
                            while current_mono_time() < spin_deadline {
                                if wq_ref.get_lock().has_contender(other_cpu)
                                    || setter_ctx.done_round.load(Ordering::Acquire) == round
                                {
                                    break;
                                }
                                libarch::r#yield();
                            }
                            (
                                had_before,
                                wq_ref.get_lock().has_contender(other_cpu),
                                setter_ctx.done_round.load(Ordering::Acquire) == round,
                            )
                        };

                        let done_deadline = current_mono_time() + WAIT_TIMEOUT;
                        while setter_ctx.done_round.load(Ordering::Acquire) != round {
                            unittest::assert_true!(current_mono_time() < done_deadline);
                            unittest::expect_ok!(sleep_relative(POLL_INTERVAL));
                        }
                        unittest::expect_false!(had_before);
                        unittest::expect_eq!(
                            setter_ctx.previous.load(Ordering::Acquire),
                            expected_prev
                        );
                        expected_prev = final_mask;
                        completed_while_held = done_early;
                        observed_contender = !had_before && contended;
                        if completed_while_held || observed_contender {
                            break;
                        }
                    }

                    setter_ctx.go_round.store(GO_ABORT, Ordering::Release);
                    join_setter.cancel();
                    // SAFETY: `setter` was resumed above, `join_setter` was cancelled so this is
                    // the sole `join`, and no lock or `ChainLockTransaction` is held.
                    let setter_ret =
                        unittest::unwrap_ok!(unsafe { setter.join(InstantMono::INFINITE) });
                    unittest::expect_eq!(setter_ret, 0);
                    unittest::expect_false!(
                        completed_while_held,
                        "set_cpu_affinity completed while blocking wait queue lock was held"
                    );
                    unittest::expect_true!(
                        observed_contender,
                        "set_cpu_affinity did not contend on blocking wait queue lock"
                    );
                }

                // SAFETY: `reader` is live and no lock or `ChainLockTransaction` is held.
                let (cur_hard, cur_soft) =
                    unsafe { (reader.get_cpu_affinity(), reader.get_soft_cpu_affinity()) };
                unittest::expect_eq!(cur_hard, other_mask);
                unittest::expect_eq!(cur_soft, this_mask);
                other_cpu
            };

            release_write.cancel();
            // SAFETY: This thread holds `lock` for write and `release_write` was just cancelled.
            unsafe { lock.write_release() };
            join_reader.cancel();
            // SAFETY: `reader` was resumed above, `join_reader` was cancelled so this is the sole
            // `join`, and `lock` was just released so `reader` can wake and exit.
            let reader_ret = unittest::unwrap_ok!(unsafe { reader.join(InstantMono::INFINITE) });
            unittest::expect_eq!(reader_ret, 0);
            unittest::expect_eq!(
                reader_ctx.acquired_cpu.load(Ordering::Acquire),
                expected_wake_cpu
            );
        }))()
    }

    /// Verifies `set_cpu_affinity` locks the wait queue when `BlockedReadLock`.
    #[test]
    fn test_set_cpu_affinity_blocked_read_lock() {
        unittest::expect_true!(run_set_cpu_affinity_blocked_read_lock::<enable_pi::No>());
        #[cfg(target_has_atomic = "128")]
        unittest::expect_true!(run_set_cpu_affinity_blocked_read_lock::<enable_pi::Yes>());
    }

    /// Verifies CPU 0's `Scheduler::queue_lock` spin-tracing class name.
    #[test]
    fn test_boot_cpu_queue_lock_spin_tracing_name() {
        // SAFETY: `BOOT_CPU_ID` is the boot CPU (`< PerCpu::processor_count()`).
        let boot_lock = unsafe { PerCpu::get(BOOT_CPU_ID) }.scheduler.queue_lock().raw_mutex();
        if cfg!(scheduler_lock_spin_tracing_enabled) {
            unittest::expect_eq!(
                boot_lock.class_name_ref().id(),
                SCHEDULER_QUEUE_LOCK_STRING_REG.id()
            );
        } else {
            unittest::expect_eq!(boot_lock.class_name_ref().id(), IdStringRef::disabled().id());
        }
    }

    /// Verifies unregistered `LockClassRegistration` pre-populates offset-0 name storage.
    #[test]
    fn test_unregistered_lock_class_registration_name() {
        // Intentionally not placed in `rust_lock_classes`, so `RustLockClassRegistrar` never
        // placement-constructs a C++ `LockClassState` in `state_storage`.
        static UNREGISTERED_NEW: ksync::LockClassRegistration =
            ksync::LockClassRegistration::new(SCHEDULER_QUEUE_LOCK_STRING_REG);
        static UNREGISTERED_WITH_FLAGS: ksync::LockClassRegistration =
            ksync::LockClassRegistration::with_flags(
                SCHEDULER_QUEUE_LOCK_STRING_REG,
                <SchedulerQueueLockClass as ksync::LockClass>::FLAGS,
            );

        for reg in [&UNREGISTERED_NEW, &UNREGISTERED_WITH_FLAGS] {
            let mut storage = LockNameStorage::<LOCK_TYPE_SPINLOCK, true>::new();
            // SAFETY: When `cfg!(with_lock_dep)` is enabled, `reg.get()` returns a properly
            // aligned pointer to `reg`'s `'static` `LockClassStateStorage` whose offset 0 is
            // pre-populated with `SCHEDULER_QUEUE_LOCK_STRING_REG` (a `'static InternedString`
            // in `__fxt_interned_string_table`) and never mutated; otherwise `reg.get()` is null,
            // which `set_lock_class_id` treats as a no-op.
            unsafe { storage.set_lock_class_id(reg.get()) };
            if cfg!(with_lock_dep) {
                unittest::expect_false!(reg.get().is_null());
                unittest::expect_eq!(
                    storage.class_name_ref().id(),
                    SCHEDULER_QUEUE_LOCK_STRING_REG.id()
                );
            } else {
                unittest::expect_true!(reg.get().is_null());
                unittest::expect_eq!(storage.class_name_ref().id(), IdStringRef::invalid().id());
            }
        }
    }
}
