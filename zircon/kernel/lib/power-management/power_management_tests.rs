// Copyright 2024 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Kernel unit tests for CPU power level control in the scheduler.

/// Isolated unit tests for scheduler CPU power level control.
#[unittest::suite(name = "pm_controller")]
mod tests {
    use kalloc::prelude::*;
    use zx_status::Status;

    use super::super::energy_model::{EnergyModel, PowerDomain, PowerDomainSet};
    use super::super::power_level_controller::ControlInterface;
    use super::super::power_state::PowerState;
    use crate::kernel::relaxed_atomic::RelaxedAtomicI64;
    use crate::kernel::scheduler::{
        PowerLevelControlState, SchedDuration, SchedProcessingRate, SchedTime, SchedUtilization,
        UpdateActivePowerLevelOutcome, apply_active_power_level_update, convert_user_rate_limit,
        dispatch_pending_power_level_request_in, pend_power_level_request_in,
        prepare_flush_power_level_down_hold_in, record_domain_for_limit_update,
        reevaluate_power_level_in, report_starting_power_domains_in,
        take_pending_power_level_request_in, update_power_level_in_set, update_processing_rate_in,
        user_set_processing_rate_limits_in,
    };
    use crate::kernel::types::{SMP_MAX_CPUS, cpu_num_to_mask};
    use crate::ktrace::{
        EventType, KTrace, TEST_KTRACE_GRP_POWER, TestArgumentHeader, TestArgumentType,
        TestEventRecordHeader, TestRecordHeader, TestRecordType,
    };
    use unittest::{
        assert_eq, assert_ok, assert_true, expect_eq, expect_err, expect_false, expect_true,
        unwrap_ok, unwrap_some,
    };

    const IDLE_STATES: usize = 1;
    const ACTIVE_LEVELS: usize = 4;
    const LOW_POWER_LEVEL: u8 = 0;
    const MEDIUM_POWER_LEVEL: u8 = 1;
    const HIGH_POWER_LEVEL: u8 = 2;
    const MAX_POWER_LEVEL: u8 = 3;

    fn make_domain(domain_id: u32, cpu_mask: u64) -> Result<PowerDomain, Status> {
        let energy_model = EnergyModel::create_for_test(IDLE_STATES, ACTIVE_LEVELS);
        PowerDomain::create_for_test(domain_id, cpu_mask, energy_model)
    }

    /// Verifies pending power level requests are queued, elided while in flight, or ignored.
    #[test]
    fn pend_and_elide_power_level_requests() {
        let cpu = 0u32;
        let domain = unwrap_ok!(make_domain(1, u64::from(cpu_num_to_mask(cpu))));
        let mut power_state = PowerState::new();
        power_state.init_domain(&domain);
        let mut plc = PowerLevelControlState::new();

        // Unknown initial active power level suppresses transition requests.
        expect_false!(pend_power_level_request_in(
            &mut power_state,
            &mut plc,
            cpu,
            HIGH_POWER_LEVEL,
        ));
        expect_false!(plc.has_pending_update_request);

        assert_ok!(power_state.update_active_power_level(MAX_POWER_LEVEL));
        expect_eq!(power_state.idle_power_nw(), u64::from(MAX_POWER_LEVEL + 1) * 10);

        // Requesting the already-active power level is ignored.
        expect_false!(pend_power_level_request_in(
            &mut power_state,
            &mut plc,
            cpu,
            MAX_POWER_LEVEL,
        ));
        expect_false!(plc.has_pending_update_request);

        // First transition request arms `has_pending_update_request` and requests a reschedule.
        expect_true!(
            pend_power_level_request_in(&mut power_state, &mut plc, cpu, LOW_POWER_LEVEL,)
        );
        assert_true!(plc.has_pending_update_request);
        expect_eq!(plc.pending_update_request.domain_id, domain.id());
        expect_eq!(plc.pending_update_request.target_id, domain.id());
        expect_eq!(plc.pending_update_request.control, ControlInterface::CpuDriver);
        expect_eq!(plc.pending_update_request.control_argument, u64::from(LOW_POWER_LEVEL));
        expect_eq!(plc.pending_update_request.options, 0u32);

        // Subsequent transitions while a request is already pending update the payload in place
        // and elide redundant reschedules (`returns false`).
        for level in [MEDIUM_POWER_LEVEL, HIGH_POWER_LEVEL] {
            expect_false!(pend_power_level_request_in(&mut power_state, &mut plc, cpu, level));
            expect_true!(plc.has_pending_update_request);
            expect_eq!(plc.pending_update_request.control_argument, u64::from(level));
        }

        // Duplicate request for the already-desired in-flight level leaves state unchanged.
        expect_false!(pend_power_level_request_in(
            &mut power_state,
            &mut plc,
            cpu,
            HIGH_POWER_LEVEL,
        ));
        expect_eq!(plc.pending_update_request.control_argument, u64::from(HIGH_POWER_LEVEL));

        // Completing the transition updates active/desired levels and `idle_power_nw`.
        plc.has_pending_update_request = false;
        assert_ok!(power_state.update_active_power_level(HIGH_POWER_LEVEL));
        expect_eq!(power_state.idle_power_nw(), u64::from(HIGH_POWER_LEVEL + 1) * 10);
        expect_false!(pend_power_level_request_in(
            &mut power_state,
            &mut plc,
            cpu,
            HIGH_POWER_LEVEL,
        ));
    }

    /// Verifies `update_power_level_in_set` validation errors and reschedule-mask aggregation.
    #[test]
    fn update_power_level_validation_and_mask() {
        let cpu0 = 0u32;
        let cpu1 = 1u32;
        let mask0 = cpu_num_to_mask(cpu0);
        let mask1 = cpu_num_to_mask(cpu1);
        let domain = unwrap_ok!(make_domain(1, u64::from(mask0 | mask1)));
        let domain_id = domain.id();
        let controller_id = domain.controller().id();
        let interface = ControlInterface::CpuDriver;
        let domain_set = unwrap_ok!(PowerDomainSet::create_for_test(domain));

        // Unknown domain ID is rejected.
        expect_err!(
            update_power_level_in_set(
                &domain_set,
                domain_id + 1,
                controller_id,
                interface,
                0,
                |_, _| Ok(UpdateActivePowerLevelOutcome {
                    level_changed: true,
                    needs_reschedule: true,
                }),
            ),
            Status::NOT_FOUND
        );

        // Mismatched controller ID is rejected.
        expect_err!(
            update_power_level_in_set(
                &domain_set,
                domain_id,
                controller_id + 1,
                interface,
                0,
                |_, _| Ok(UpdateActivePowerLevelOutcome {
                    level_changed: true,
                    needs_reschedule: true,
                }),
            ),
            Status::NOT_FOUND
        );

        // Mismatched control interface is rejected.
        expect_err!(
            update_power_level_in_set(
                &domain_set,
                domain_id,
                controller_id,
                ControlInterface::ArmWfi,
                0,
                |_, _| Ok(UpdateActivePowerLevelOutcome {
                    level_changed: true,
                    needs_reschedule: true,
                }),
            ),
            Status::NOT_FOUND
        );

        // Unknown control argument is rejected.
        expect_err!(
            update_power_level_in_set(
                &domain_set,
                domain_id,
                controller_id,
                interface,
                99,
                |_, _| Ok(UpdateActivePowerLevelOutcome {
                    level_changed: true,
                    needs_reschedule: true,
                }),
            ),
            Status::NOT_FOUND
        );

        // Valid update visits both CPUs and includes only busy CPUs (`needs_reschedule`) in the mask.
        let mut visited_mask = 0u32;
        let mut all_matched_level = true;
        let reschedule_mask = unwrap_ok!(update_power_level_in_set(
            &domain_set,
            domain_id,
            controller_id,
            interface,
            u64::from(HIGH_POWER_LEVEL),
            |cpu, level| {
                all_matched_level &= level == HIGH_POWER_LEVEL;
                visited_mask |= cpu_num_to_mask(cpu);
                Ok(UpdateActivePowerLevelOutcome {
                    level_changed: true,
                    needs_reschedule: cpu == cpu0,
                })
            },
        ));
        expect_true!(all_matched_level);
        expect_eq!(visited_mask, mask0 | mask1);
        expect_eq!(reschedule_mask, mask0);
    }

    /// Verifies `apply_active_power_level_update` distinguishes busy, idle, and no-op updates.
    #[test]
    fn active_power_level_update_omits_idle_sibling_cpu() {
        let domain = unwrap_ok!(make_domain(1, 0b11));
        let expected_high_rate =
            domain.model().active_levels()[HIGH_POWER_LEVEL as usize].processing_rate();
        let expected_med_rate =
            domain.model().active_levels()[MEDIUM_POWER_LEVEL as usize].processing_rate();

        let mut busy_state = PowerState::new();
        busy_state.init_domain(&domain);
        let mut busy_plc = PowerLevelControlState::new();
        let busy_exported = RelaxedAtomicI64::new(0);

        let mut idle_state = PowerState::new();
        idle_state.init_domain(&domain);
        let mut idle_plc = PowerLevelControlState::new();
        let idle_exported = RelaxedAtomicI64::new(0);

        // Busy CPU change returns `needs_reschedule = true` and defers `exported_rate` update
        // until the reschedule latches the new rate.
        let (busy_outcome, busy_idle_rate) = unwrap_ok!(apply_active_power_level_update(
            &mut busy_state,
            &mut busy_plc,
            &busy_exported,
            None,
            HIGH_POWER_LEVEL,
            true,
        ));
        expect_true!(busy_outcome.level_changed);
        expect_true!(busy_outcome.needs_reschedule);
        expect_true!(busy_idle_rate.is_none());
        expect_eq!(unwrap_some!(busy_state.active_power_level()), HIGH_POWER_LEVEL);
        expect_eq!(busy_plc.updated_processing_rate.raw_value(), expected_high_rate.raw_value());
        expect_true!(busy_plc.has_pending_power_coefficient_update);
        expect_eq!(busy_exported.load(), 0i64);

        // No-op update to the already-active level requires no reschedule.
        let (noop_outcome, noop_idle_rate) = unwrap_ok!(apply_active_power_level_update(
            &mut busy_state,
            &mut busy_plc,
            &busy_exported,
            None,
            HIGH_POWER_LEVEL,
            true,
        ));
        expect_false!(noop_outcome.level_changed);
        expect_false!(noop_outcome.needs_reschedule);
        expect_true!(noop_idle_rate.is_none());

        // Idle sibling CPU omits the reschedule IPI (`false`) while immediately publishing
        // `exported_rate` and marking coefficients pending for wakeup.
        let (idle_outcome, idle_rate) = unwrap_ok!(apply_active_power_level_update(
            &mut idle_state,
            &mut idle_plc,
            &idle_exported,
            None,
            MEDIUM_POWER_LEVEL,
            false,
        ));
        expect_true!(idle_outcome.level_changed);
        expect_false!(idle_outcome.needs_reschedule);
        expect_eq!(unwrap_some!(idle_rate).raw_value(), expected_med_rate.raw_value());
        expect_eq!(unwrap_some!(idle_state.active_power_level()), MEDIUM_POWER_LEVEL);
        expect_eq!(idle_plc.updated_processing_rate.raw_value(), expected_med_rate.raw_value());
        expect_true!(idle_plc.has_pending_power_coefficient_update);
        expect_eq!(idle_exported.load(), expected_med_rate.raw_value());

        // Out-of-range level is rejected.
        expect_err!(
            apply_active_power_level_update(
                &mut idle_state,
                &mut idle_plc,
                &idle_exported,
                None,
                ACTIVE_LEVELS as u8,
                false,
            ),
            Status::OUT_OF_RANGE
        );
    }

    /// Verifies down-scale hysteresis deferral, expiration, bypass, and upward-demand clearing.
    #[test]
    fn downscale_hysteresis_and_limit_bypass() {
        let cpu = 0u32;
        let target_mask = cpu_num_to_mask(cpu);
        let domain = unwrap_ok!(make_domain(1, u64::from(target_mask)));
        let mut power_state = PowerState::new();
        power_state.init_domain(&domain);
        let mut plc = PowerLevelControlState::new();

        let hysteresis_ns = 500_000i64;
        let t0 = 10_000_000i64;
        let expected_deadline = (t0 + hysteresis_ns + 63) & !63;
        let zero = SchedUtilization::from_raw(0);
        let full = domain.model().max_processing_rate();

        // Start at `MAX_POWER_LEVEL` with zero demand.
        assert_ok!(power_state.update_active_power_level(MAX_POWER_LEVEL));

        // First re-evaluation with hysteresis arms the down-hold and defers the transition.
        let deadline = reevaluate_power_level_in(
            &mut power_state,
            &mut plc,
            cpu,
            || target_mask,
            Some((SchedTime::from_raw(t0), SchedDuration::from_raw(hysteresis_ns))),
            |_| zero,
        );
        expect_eq!(unwrap_some!(deadline).raw_value(), expected_deadline);
        expect_false!(plc.has_pending_update_request);
        expect_eq!(unwrap_some!(domain.down_hold_deadline_ns_for_testing()), expected_deadline);
        expect_true!(domain.is_down_hold_owner(cpu));

        // Before expiration, re-evaluation continues deferring to the same deadline.
        let deadline = reevaluate_power_level_in(
            &mut power_state,
            &mut plc,
            cpu,
            || target_mask,
            Some((SchedTime::from_raw(t0 + 250_000), SchedDuration::from_raw(hysteresis_ns))),
            |_| zero,
        );
        expect_eq!(unwrap_some!(deadline).raw_value(), expected_deadline);
        expect_false!(plc.has_pending_update_request);

        // Once `now >= deadline`, re-evaluation consumes the hold and pends the down-scale.
        let deadline = reevaluate_power_level_in(
            &mut power_state,
            &mut plc,
            cpu,
            || target_mask,
            Some((SchedTime::from_raw(expected_deadline), SchedDuration::from_raw(hysteresis_ns))),
            |_| zero,
        );
        expect_true!(deadline.is_none());
        expect_true!(plc.has_pending_update_request);
        expect_eq!(plc.pending_update_request.control_argument, u64::from(LOW_POWER_LEVEL));
        expect_true!(domain.down_hold_deadline_ns_for_testing().is_none());

        // Bypass (`down_hysteresis = None`, used by rate-limit updates and
        // `flush_power_level_down_hold`) clears an active hold and pends the down-scale
        // immediately.
        plc.has_pending_update_request = false;
        assert_ok!(power_state.update_active_power_level(LOW_POWER_LEVEL));
        assert_ok!(power_state.update_active_power_level(MAX_POWER_LEVEL));
        let _ = reevaluate_power_level_in(
            &mut power_state,
            &mut plc,
            cpu,
            || target_mask,
            Some((SchedTime::from_raw(t0), SchedDuration::from_raw(hysteresis_ns))),
            |_| zero,
        );
        expect_true!(domain.down_hold_deadline_ns_for_testing().is_some());
        let deadline = reevaluate_power_level_in(
            &mut power_state,
            &mut plc,
            cpu,
            || target_mask,
            None,
            |_| zero,
        );
        expect_true!(deadline.is_none());
        expect_true!(plc.has_pending_update_request);
        expect_eq!(plc.pending_update_request.control_argument, u64::from(LOW_POWER_LEVEL));
        expect_true!(domain.down_hold_deadline_ns_for_testing().is_none());

        // Upward demand bypasses any active down-scale hold and clears it immediately.
        plc.has_pending_update_request = false;
        assert_ok!(power_state.update_active_power_level(LOW_POWER_LEVEL));
        let _ = domain.check_or_arm_down_hold(t0, hysteresis_ns, cpu, u64::from(target_mask));
        expect_eq!(unwrap_some!(domain.down_hold_deadline_ns_for_testing()), expected_deadline);
        let deadline = reevaluate_power_level_in(
            &mut power_state,
            &mut plc,
            cpu,
            || target_mask,
            Some((SchedTime::from_raw(t0 + 1_000), SchedDuration::from_raw(hysteresis_ns))),
            |_| full,
        );
        expect_true!(deadline.is_none());
        expect_true!(plc.has_pending_update_request);
        expect_eq!(plc.pending_update_request.control_argument, u64::from(MAX_POWER_LEVEL));
        expect_true!(domain.down_hold_deadline_ns_for_testing().is_none());

        // Demand remaining within the current OPP band cancels an active down-scale hold without
        // pending a transition.
        plc.has_pending_update_request = false;
        assert_ok!(power_state.update_active_power_level(MAX_POWER_LEVEL));
        let _ = domain.check_or_arm_down_hold(t0, hysteresis_ns, cpu, u64::from(target_mask));
        let deadline = reevaluate_power_level_in(
            &mut power_state,
            &mut plc,
            cpu,
            || target_mask,
            Some((SchedTime::from_raw(t0 + 1_000), SchedDuration::from_raw(hysteresis_ns))),
            |_| full,
        );
        expect_true!(deadline.is_none());
        expect_false!(plc.has_pending_update_request);
        expect_true!(domain.down_hold_deadline_ns_for_testing().is_none());
    }

    /// Decoded `kernel:power` FXT event for kernel unit tests.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum CapturedPowerEvent {
        CpuMask { cpus_mask: u64, rate: u64, freq_khz: u64, opp: u64 },
        Rate { cpu: u64, rate: u64 },
    }

    /// Decodes `kernel:power` `CpuMask` and `Rate` events from captured FXT words.
    fn visit_power_events(words: &[u64], mut visitor: impl FnMut(CapturedPowerEvent)) {
        let mut cursor = words;
        while let Some(&raw) = cursor.first() {
            let rec_hdr = TestRecordHeader::from(raw);
            let len = usize::from(rec_hdr.record_size());
            if len == 0 || len > cursor.len() {
                break;
            }
            let (rec, rest) = cursor.split_at(len);
            cursor = rest;
            if rec_hdr.record_type() != TestRecordType::Event || rec.len() < 4 {
                continue;
            }
            let ev_hdr = TestEventRecordHeader::from(raw);
            if KTrace::resolve_interned_string_for_test(ev_hdr.category_ref())
                != Some("kernel:power")
            {
                continue;
            }
            let Some(name) = KTrace::resolve_interned_string_for_test(ev_hdr.name_ref()) else {
                continue;
            };
            let mut arg_cursor = &rec[4..];
            let mut rate_arg = None;
            let mut freq_arg = None;
            let mut opp_arg = None;
            let mut cpu_rate_arg = None;
            for _ in 0..ev_hdr.arg_count() {
                let Some(&arg_raw) = arg_cursor.first() else {
                    break;
                };
                let arg_hdr = TestArgumentHeader::from(arg_raw);
                let arg_len = usize::from(arg_hdr.size_words());
                if arg_len == 0 || arg_len > arg_cursor.len() {
                    break;
                }
                let (arg_words, next_args) = arg_cursor.split_at(arg_len);
                arg_cursor = next_args;
                let value = match arg_hdr.arg_type() {
                    TestArgumentType::Uint32 => Some(u64::from(arg_hdr.value_bits())),
                    TestArgumentType::Uint64 if arg_words.len() >= 2 => Some(arg_words[1]),
                    _ => None,
                };
                if let (Some(arg_name), Some(val)) =
                    (KTrace::resolve_interned_string_for_test(arg_hdr.name_ref()), value)
                {
                    match arg_name {
                        "Rate" => rate_arg = Some(val),
                        "Freq" => freq_arg = Some(val),
                        "OPP" => opp_arg = Some(val),
                        "CPU" => cpu_rate_arg = Some(val),
                        _ => {}
                    }
                }
            }

            let decoded = match (ev_hdr.event_type(), name) {
                (EventType::Counter, "CpuMask") => {
                    if let (Some(&counter_id), Some(rate), Some(freq_khz), Some(opp)) =
                        (arg_cursor.first(), rate_arg, freq_arg, opp_arg)
                    {
                        Some(CapturedPowerEvent::CpuMask {
                            cpus_mask: counter_id,
                            rate,
                            freq_khz,
                            opp,
                        })
                    } else {
                        None
                    }
                }
                (EventType::Counter, "Rate") => {
                    if let (Some(&counter_id), Some(rate)) = (arg_cursor.first(), cpu_rate_arg) {
                        Some(CapturedPowerEvent::Rate { cpu: counter_id, rate })
                    } else {
                        None
                    }
                }
                _ => None,
            };
            if let Some(ev) = decoded {
                visitor(ev);
            }
        }
    }

    /// Verifies per-domain `CpuMask` starting and transition trace events.
    #[test]
    fn scheduler_domain_power_tracing() {
        // Use the highest valid CPU bit (`SMP_MAX_CPUS - 1`) so `cpu_num_to_mask` is non-zero
        // across all architectures (arm64 has `SMP_MAX_CPUS = 16`, x64 has `32`) while avoiding
        // live hardware domain `CpuMask` events.
        let cpu = (SMP_MAX_CPUS - 1) as u32;
        let domain_mask = u64::from(cpu_num_to_mask(cpu));
        assert_true!(domain_mask != 0);
        let domain = unwrap_ok!(make_domain(1, domain_mask));
        let domain_id = domain.id();
        let controller_id = domain.controller().id();
        let domain_set = unwrap_ok!(PowerDomainSet::create_for_test(domain));
        let domain_ref = unwrap_some!(domain_set.find_by_domain_id(domain_id));

        let mut power_state = PowerState::new();
        power_state.init_domain(domain_ref);
        let mut plc = PowerLevelControlState::new();
        let exported = RelaxedAtomicI64::new(0);

        // Start from `LOW_POWER_LEVEL` (rate=250, freq=100_000 kHz, opp=0).
        assert_ok!(power_state.update_active_power_level(LOW_POWER_LEVEL));

        let mut words = unwrap_some!(kalloc::Box::<[u64]>::try_new_zeroed_init_slice(512).ok());
        let mut res_high = Err(Status::INTERNAL);
        let mut res_noop = Err(Status::INTERNAL);
        let mut res_max = Err(Status::INTERNAL);
        // SAFETY: Kernel unit tests run after SMP bringup in a live kernel thread with interrupts
        // enabled, blocking permitted, and no spinlocks held; the closure returns normally without
        // terminating the thread.
        let word_count = unwrap_ok!(unsafe {
            KTrace::capture_for_test(TEST_KTRACE_GRP_POWER, &mut words, || {
                report_starting_power_domains_in(&domain_set, |_| {
                    power_state.active_power_level().map(|lvl| (KTrace::timestamp(), lvl))
                });

                // Transition to `HIGH_POWER_LEVEL` (rate=750, freq=300_000 kHz, opp=2).
                res_high = update_power_level_in_set(
                    &domain_set,
                    domain_id,
                    controller_id,
                    ControlInterface::CpuDriver,
                    u64::from(HIGH_POWER_LEVEL),
                    |_, level| {
                        apply_active_power_level_update(
                            &mut power_state,
                            &mut plc,
                            &exported,
                            None,
                            level,
                            true,
                        )
                        .map(|(outcome, _)| outcome)
                    },
                );
                // No-op transition to the same level must not emit a duplicate `CpuMask` event.
                res_noop = update_power_level_in_set(
                    &domain_set,
                    domain_id,
                    controller_id,
                    ControlInterface::CpuDriver,
                    u64::from(HIGH_POWER_LEVEL),
                    |_, level| {
                        apply_active_power_level_update(
                            &mut power_state,
                            &mut plc,
                            &exported,
                            None,
                            level,
                            true,
                        )
                        .map(|(outcome, _)| outcome)
                    },
                );
                // Transition to `MAX_POWER_LEVEL` (rate=1000, freq=400_000 kHz, opp=3).
                res_max = update_power_level_in_set(
                    &domain_set,
                    domain_id,
                    controller_id,
                    ControlInterface::CpuDriver,
                    u64::from(MAX_POWER_LEVEL),
                    |_, level| {
                        apply_active_power_level_update(
                            &mut power_state,
                            &mut plc,
                            &exported,
                            None,
                            level,
                            true,
                        )
                        .map(|(outcome, _)| outcome)
                    },
                );
            })
        });
        expect_eq!(unwrap_ok!(res_high), cpu_num_to_mask(cpu));
        expect_eq!(unwrap_ok!(res_noop), 0u32);
        expect_eq!(unwrap_ok!(res_max), cpu_num_to_mask(cpu));

        let mut cpu_mask_counters = [None; 4];
        let mut cpu_mask_counter_count = 0usize;
        visit_power_events(&words[..word_count], |ev| match ev {
            CapturedPowerEvent::CpuMask { cpus_mask, .. } if cpus_mask == domain_mask => {
                if cpu_mask_counter_count < cpu_mask_counters.len() {
                    cpu_mask_counters[cpu_mask_counter_count] = Some(ev);
                }
                cpu_mask_counter_count += 1;
            }
            CapturedPowerEvent::CpuMask { .. } | CapturedPowerEvent::Rate { .. } => {}
        });

        // Expect starting level 0, transition to level 2, and transition to level 3 (no duplicate
        // for the no-op transition to level 2).
        assert_eq!(cpu_mask_counter_count, 3usize);
        expect_true!(
            cpu_mask_counters[0]
                == Some(CapturedPowerEvent::CpuMask {
                    cpus_mask: domain_mask,
                    rate: 250,
                    freq_khz: 100_000,
                    opp: u64::from(LOW_POWER_LEVEL),
                })
        );
        expect_true!(
            cpu_mask_counters[1]
                == Some(CapturedPowerEvent::CpuMask {
                    cpus_mask: domain_mask,
                    rate: 750,
                    freq_khz: 300_000,
                    opp: u64::from(HIGH_POWER_LEVEL),
                })
        );
        expect_true!(
            cpu_mask_counters[2]
                == Some(CapturedPowerEvent::CpuMask {
                    cpus_mask: domain_mask,
                    rate: 1000,
                    freq_khz: 400_000,
                    opp: u64::from(MAX_POWER_LEVEL),
                })
        );
    }

    /// Verifies update_processing_rate avoids duplicate Rate events and reconciles stale exports.
    #[test]
    fn scheduler_rate_trace_deduplication_and_reconciliation() {
        // Use a high synthetic CPU ID so live background CPU `Rate` events cannot collide with
        // events emitted by this isolated test.
        let cpu = 63u32;
        let domain = unwrap_ok!(make_domain(1, 0b1));
        let mut power_state = PowerState::new();
        power_state.init_domain(&domain);
        let mut plc = PowerLevelControlState::new();
        let exported = RelaxedAtomicI64::new(0);
        let exported_max = RelaxedAtomicI64::new(0);

        let rate_medium =
            domain.model().active_levels()[MEDIUM_POWER_LEVEL as usize].processing_rate();
        let rate_high = domain.model().active_levels()[HIGH_POWER_LEVEL as usize].processing_rate();

        // Synchronize `processing_rate`, `updated_processing_rate`, and `exported_processing_rate`
        // to `HIGH_POWER_LEVEL` (750).
        let _ = unwrap_ok!(apply_active_power_level_update(
            &mut power_state,
            &mut plc,
            &exported,
            None,
            HIGH_POWER_LEVEL,
            true,
        ));
        let _ = update_processing_rate_in(cpu, &power_state, &mut plc, &exported, &exported_max);
        expect_eq!(exported.load(), rate_high.raw_value());

        let mut words = unwrap_some!(kalloc::Box::<[u64]>::try_new_zeroed_init_slice(512).ok());
        let mut s1_set = Err(Status::INTERNAL);
        let mut s1_first = false;
        let mut s1_second = true;
        let mut s2_set = Err(Status::INTERNAL);
        let mut s2_updated = false;
        let mut s3_set_med = Err(Status::INTERNAL);
        let mut s3_set_high = Err(Status::INTERNAL);
        let mut s3_updated = true;
        // SAFETY: Kernel unit tests run after SMP bringup in a live kernel thread with interrupts
        // enabled, blocking permitted, and no spinlocks held; the closure returns normally without
        // terminating the thread.
        let word_count = unwrap_ok!(unsafe {
            KTrace::capture_for_test(TEST_KTRACE_GRP_POWER, &mut words, || {
                // Scenario 1 (busy transition): `HIGH` -> `MEDIUM` updates `exported` and
                // emits exactly one `Rate` event (`500`).
                s1_set = apply_active_power_level_update(
                    &mut power_state,
                    &mut plc,
                    &exported,
                    None,
                    MEDIUM_POWER_LEVEL,
                    true,
                )
                .map(|_| ());
                s1_first = update_processing_rate_in(
                    cpu,
                    &power_state,
                    &mut plc,
                    &exported,
                    &exported_max,
                );
                s1_second = update_processing_rate_in(
                    cpu,
                    &power_state,
                    &mut plc,
                    &exported,
                    &exported_max,
                );

                // Scenario 2 (pre-exported idle wake): simulate `update_active_power_level_inner`
                // having already published `exported = HIGH` while idle. `update_processing_rate`
                // must latch `processing_rate = HIGH` without emitting a duplicate `Rate` event.
                s2_set = apply_active_power_level_update(
                    &mut power_state,
                    &mut plc,
                    &exported,
                    None,
                    HIGH_POWER_LEVEL,
                    true,
                )
                .map(|_| ());
                exported.store(rate_high.raw_value());
                s2_updated = update_processing_rate_in(
                    cpu,
                    &power_state,
                    &mut plc,
                    &exported,
                    &exported_max,
                );

                // Scenario 3 (idle `HIGH` -> `MEDIUM`, then busy wake `MEDIUM` -> `HIGH`):
                // `processing_rate` is still `HIGH`, `exported` was left at `MEDIUM`, and
                // `has_pending_power_coefficient_update` is true. `update_processing_rate`
                // must return `false` (`processing_rate` unchanged) yet reconcile `exported`
                // back to `HIGH` and emit one `Rate` event (`750`).
                s3_set_med = apply_active_power_level_update(
                    &mut power_state,
                    &mut plc,
                    &exported,
                    None,
                    MEDIUM_POWER_LEVEL,
                    true,
                )
                .map(|_| ());
                exported.store(rate_medium.raw_value());
                s3_set_high = apply_active_power_level_update(
                    &mut power_state,
                    &mut plc,
                    &exported,
                    None,
                    HIGH_POWER_LEVEL,
                    true,
                )
                .map(|_| ());
                s3_updated = update_processing_rate_in(
                    cpu,
                    &power_state,
                    &mut plc,
                    &exported,
                    &exported_max,
                );
            })
        });
        assert_ok!(s1_set);
        expect_true!(s1_first);
        expect_false!(s1_second);
        assert_ok!(s2_set);
        expect_true!(s2_updated);
        assert_ok!(s3_set_med);
        assert_ok!(s3_set_high);
        expect_false!(s3_updated);

        expect_eq!(exported.load(), rate_high.raw_value());

        let mut rates = [None; 4];
        let mut rate_count = 0usize;
        visit_power_events(&words[..word_count], |ev| {
            if let CapturedPowerEvent::Rate { cpu: ev_cpu, .. } = ev
                && ev_cpu == u64::from(cpu)
            {
                if rate_count < rates.len() {
                    rates[rate_count] = Some(ev);
                }
                rate_count += 1;
            }
        });

        // Expect exactly 2 `Rate` events on `cpu`: 500 (Scenario 1) and 750 (Scenario 3), with
        // zero duplicate in Scenario 2.
        assert_eq!(rate_count, 2usize);
        expect_true!(rates[0] == Some(CapturedPowerEvent::Rate { cpu: u64::from(cpu), rate: 500 }));
        expect_true!(rates[1] == Some(CapturedPowerEvent::Rate { cpu: u64::from(cpu), rate: 750 }));
    }

    /// Verifies pending request dispatch clears state before unlock and relocks on Ok and Err.
    #[test]
    fn send_pending_power_level_request_unlock_order_and_errors() {
        let cpu = 0u32;
        let domain = unwrap_ok!(make_domain(7, u64::from(cpu_num_to_mask(cpu))));
        let mut power_state = PowerState::new();
        let mut plc = PowerLevelControlState::new();

        // Without an attached domain, taking a pending request returns `None` and dispatch is a
        // no-op (never unlocking or posting).
        plc.has_pending_update_request = true;
        expect_true!(take_pending_power_level_request_in(&power_state, &mut plc).is_none());
        let mut unlocked = false;
        expect_eq!(
            dispatch_pending_power_level_request_in(
                None,
                || unlocked = true,
                || {},
                |_, _| Ok(0x3),
                |_, _| {},
            ),
            0u32
        );
        expect_false!(unlocked);

        // Attach domain, pend a transition, and verify exact unlock -> post -> relock ordering.
        plc.has_pending_update_request = false;
        power_state.init_domain(&domain);
        assert_ok!(power_state.update_active_power_level(LOW_POWER_LEVEL));
        expect_true!(pend_power_level_request_in(
            &mut power_state,
            &mut plc,
            cpu,
            HIGH_POWER_LEVEL
        ));

        let pending = take_pending_power_level_request_in(&power_state, &mut plc);
        expect_true!(pending.is_some());
        // Pending flag must be cleared before releasing `queue_lock_`.
        expect_false!(plc.has_pending_update_request);

        let lock_held = core::cell::Cell::new(true);
        let mut unlock_saw_held = false;
        let mut relock_saw_unlocked = false;
        let mut saw_unlocked_in_post = false;
        let mut posted_arg = u64::MAX;
        let mask = dispatch_pending_power_level_request_in(
            pending,
            || {
                unlock_saw_held = lock_held.get();
                lock_held.set(false);
            },
            || {
                relock_saw_unlocked = !lock_held.get();
                lock_held.set(true);
            },
            |_, req| {
                saw_unlocked_in_post = !lock_held.get();
                posted_arg = req.control_argument;
                Ok(0b101)
            },
            |_, _| {},
        );
        expect_true!(unlock_saw_held);
        expect_true!(relock_saw_unlocked);
        expect_true!(lock_held.get());
        expect_true!(saw_unlocked_in_post);
        expect_eq!(posted_arg, u64::from(HIGH_POWER_LEVEL));
        expect_eq!(mask, 0b101u32);

        // Controller post errors still re-acquire `queue_lock_`, report the error, and return 0.
        assert_ok!(power_state.update_active_power_level(HIGH_POWER_LEVEL));
        expect_true!(pend_power_level_request_in(&mut power_state, &mut plc, cpu, MAX_POWER_LEVEL));
        let pending_err = take_pending_power_level_request_in(&power_state, &mut plc);
        let mut err_seen: Option<(u32, u64, Status)> = None;
        let mask_err = dispatch_pending_power_level_request_in(
            pending_err,
            || lock_held.set(false),
            || lock_held.set(true),
            |_, _| Err(Status::IO),
            |req, status| err_seen = Some((req.domain_id, req.control_argument, status)),
        );
        expect_true!(lock_held.get());
        expect_eq!(mask_err, 0u32);
        expect_true!(err_seen == Some((7, u64::from(MAX_POWER_LEVEL), Status::IO)));
    }

    /// Verifies `prepare_flush_power_level_down_hold_in` flushes owned holds and stranded requests.
    #[test]
    fn flush_power_level_down_hold_owner_and_stranded_request() {
        let owner_cpu = 0u32;
        let sibling_cpu = 1u32;
        let domain_mask = cpu_num_to_mask(owner_cpu) | cpu_num_to_mask(sibling_cpu);
        let domain = unwrap_ok!(make_domain(3, u64::from(domain_mask)));
        let mut power_state = PowerState::new();
        let mut plc = PowerLevelControlState::new();
        let zero = SchedUtilization::from_raw(0);

        // Domain-disabled CPU returns `None`.
        expect_true!(
            prepare_flush_power_level_down_hold_in(
                &mut power_state,
                &mut plc,
                owner_cpu,
                true,
                |_| zero,
            )
            .is_none()
        );

        // Armed down-hold owned by `owner_cpu` bypasses hysteresis, clears the hold, and extracts
        // the down-scale request.
        power_state.init_domain(&domain);
        assert_ok!(power_state.update_active_power_level(MAX_POWER_LEVEL));
        let deferred = reevaluate_power_level_in(
            &mut power_state,
            &mut plc,
            owner_cpu,
            || domain_mask,
            Some((SchedTime::from_raw(1_000_000), SchedDuration::from_raw(500_000))),
            |_| zero,
        );
        expect_true!(deferred.is_some());
        expect_true!(domain.is_down_hold_owner(owner_cpu));
        expect_false!(plc.has_pending_update_request);

        let flushed = prepare_flush_power_level_down_hold_in(
            &mut power_state,
            &mut plc,
            owner_cpu,
            true,
            |_| zero,
        );
        let (_, req) = unwrap_some!(flushed);
        expect_eq!(req.control_argument, u64::from(LOW_POWER_LEVEL));
        expect_true!(domain.down_hold_deadline_ns_for_testing().is_none());
        expect_false!(plc.has_pending_update_request);

        // A non-owner CPU with a pre-existing externally pended request must still extract and
        // flush that request without disturbing the owner's down-hold.
        assert_ok!(power_state.update_active_power_level(LOW_POWER_LEVEL));
        assert_ok!(power_state.update_active_power_level(MAX_POWER_LEVEL));
        expect_true!(pend_power_level_request_in(
            &mut power_state,
            &mut plc,
            sibling_cpu,
            MEDIUM_POWER_LEVEL,
        ));
        let _ =
            domain.check_or_arm_down_hold(2_000_000, 500_000, owner_cpu, u64::from(domain_mask));
        expect_true!(domain.is_down_hold_owner(owner_cpu));
        let stranded = prepare_flush_power_level_down_hold_in(
            &mut power_state,
            &mut plc,
            sibling_cpu,
            true,
            |_| zero,
        );
        let (_, stranded_req) = unwrap_some!(stranded);
        expect_eq!(stranded_req.control_argument, u64::from(MEDIUM_POWER_LEVEL));
        expect_false!(plc.has_pending_update_request);
        expect_true!(domain.is_down_hold_owner(owner_cpu));
    }

    /// Verifies rate-limit conversion, clamping, domain deduplication, and hysteresis-free apply.
    #[test]
    fn update_processing_limits_clamping_and_domain_dedup() {
        let cpu0 = 0u32;
        let cpu1 = 1u32;
        let cpu2 = 2u32;
        let domain0_mask = cpu_num_to_mask(cpu0) | cpu_num_to_mask(cpu1);
        let domain0 = unwrap_ok!(make_domain(1, u64::from(domain0_mask)));
        let domain2 = unwrap_ok!(make_domain(2, u64::from(cpu_num_to_mask(cpu2))));

        let mut ps0 = PowerState::new();
        ps0.init_domain(&domain0);
        let mut ps1 = PowerState::new();
        ps1.init_domain(&domain0);
        let mut ps2 = PowerState::new();
        ps2.init_domain(&domain2);
        let ps_none = PowerState::new();

        // Limit conversion maps 0..=1000 into [0.0, 1.0] and clamps out-of-range inputs to 1.0.
        let one = SchedProcessingRate::from_raw(1 << 31);
        let half = convert_user_rate_limit(500);
        let over = convert_user_rate_limit(2000);
        let mut plc = PowerLevelControlState::new();
        plc.max_processing_rate = one;
        let exported_max = RelaxedAtomicI64::new(0);
        let clamped_dl = RelaxedAtomicI64::new(0);
        let clamped_fair = RelaxedAtomicI64::new(0);
        let clamped_total = RelaxedAtomicI64::new(0);

        user_set_processing_rate_limits_in(
            &mut plc,
            &exported_max,
            &clamped_dl,
            &clamped_fair,
            &clamped_total,
            (convert_user_rate_limit(250), half),
            (SchedUtilization::from_raw(1 << 30), SchedUtilization::from_raw(1 << 30)),
        );
        expect_eq!(plc.processing_rate_limit_max.raw_value(), half.raw_value());
        expect_eq!(exported_max.load(), half.raw_value());
        expect_eq!(clamped_total.load(), half.raw_value());

        // Values above 1000 clamp to 1.0 (`1 << 31`), and `min > max` gives `max` precedence.
        user_set_processing_rate_limits_in(
            &mut plc,
            &exported_max,
            &clamped_dl,
            &clamped_fair,
            &clamped_total,
            (over, half),
            (SchedUtilization::from_raw(0), SchedUtilization::from_raw(0)),
        );
        expect_eq!(plc.processing_rate_limit_min.raw_value(), one.raw_value());
        expect_eq!(plc.processing_rate_limit_max.raw_value(), half.raw_value());
        expect_eq!(clamped_total.load(), half.raw_value());

        // Domain deduplication schedules at most one active CPU per governed domain and skips
        // inactive or domain-less CPUs.
        let mut handled = 0u32;
        let mut to_eval = 0u32;
        record_domain_for_limit_update(cpu0, false, &ps0, &mut handled, &mut to_eval);
        expect_eq!(to_eval, 0u32);
        record_domain_for_limit_update(cpu0, true, &ps_none, &mut handled, &mut to_eval);
        expect_eq!(to_eval, 0u32);
        record_domain_for_limit_update(cpu0, true, &ps0, &mut handled, &mut to_eval);
        record_domain_for_limit_update(cpu1, true, &ps1, &mut handled, &mut to_eval);
        record_domain_for_limit_update(cpu2, true, &ps2, &mut handled, &mut to_eval);
        expect_eq!(to_eval, cpu_num_to_mask(cpu0) | cpu_num_to_mask(cpu2));

        // Re-evaluating with `down_hysteresis = None` applies the capped demand immediately.
        assert_ok!(ps0.update_active_power_level(MAX_POWER_LEVEL));
        let capped = SchedUtilization::from_raw(clamped_total.load());
        let deadline =
            reevaluate_power_level_in(&mut ps0, &mut plc, cpu0, || domain0_mask, None, |_| capped);
        expect_true!(deadline.is_none());
        expect_true!(plc.has_pending_update_request);
        expect_eq!(plc.pending_update_request.control_argument, u64::from(MEDIUM_POWER_LEVEL));
    }
}
