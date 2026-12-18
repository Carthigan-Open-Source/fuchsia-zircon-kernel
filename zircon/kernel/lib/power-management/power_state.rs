// Copyright 2024 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Per-processor CPU power state tracking and transition request generation.

use core::mem::{align_of, size_of};
use core::sync::atomic::Ordering;

use fbl::RefPtr;
use zx_status::Status;

use super::energy_model::{POWER_LEVEL_OPTIONS_DOMAIN_INDEPENDENT, PowerDomain, PowerDomainSet};
pub use super::power_level_controller::PowerLevelUpdateRequest;
use super::{ProcessingRate, Utilization};

/// PowerState encapsulates the current active power level, current idle state index, power domain,
/// and energy model for an individual processor.
///
/// Instances of PowerState are not safe for concurrent use and must be protected by an external
/// lock associated with the owning processor.
#[repr(C)]
#[derive(Default)]
pub struct PowerState {
    /// The power domain set configured for this processor.
    power_domain_set: PowerDomainSet,

    /// The power domain the processor belongs to.
    domain: Option<RefPtr<PowerDomain>>,

    /// The 0-based active power level index (`0..active_levels().len()`) when the processor is
    /// actively running.
    active_power_level: Option<u8>,

    /// The 0-based active power level index that needs to be transitioned to.
    desired_active_power_level: Option<u8>,

    /// The 0-based idle state index (`0..idle_states().len()`) for this processor (`0` = shallowest
    /// idle state, typically WFI).
    idle_state_index: u8,

    /// The current normalized utilization of the processor.
    normalized_utilization: Utilization,
}

zr::static_assert!(size_of::<PowerState>() == 56);
zr::static_assert!(align_of::<PowerState>() == 8);

impl PowerState {
    /// Creates a new default `PowerState`.
    #[inline]
    pub const fn new() -> Self {
        Self {
            power_domain_set: PowerDomainSet::new(),
            domain: None,
            active_power_level: None,
            desired_active_power_level: None,
            idle_state_index: 0,
            normalized_utilization: Utilization::from_raw(0),
        }
    }

    /// Returns true if the power domain is set.
    #[inline]
    pub const fn is_enabled(&self) -> bool {
        self.domain().is_some()
    }

    /// Domain the PowerState is being modeled after. Returns `None` if there is
    /// no power domain configured for processor owning this power state.
    #[inline]
    pub const fn domain(&self) -> &Option<RefPtr<PowerDomain>> {
        &self.domain
    }

    /// Returns the id of the domain this power state belongs to.
    #[inline]
    pub fn domain_id(&self) -> Option<u32> {
        if let Some(domain) = self.domain() {
            return Some(domain.id());
        }
        None
    }

    /// Returns whether the domain's controller is serving requests. Returns false if there is no
    /// domain.
    #[inline]
    pub fn is_serving(&self) -> bool {
        self.domain().as_ref().is_some_and(|domain| domain.controller().is_serving())
    }

    /// Returns whether the kernel scheduler should send power level update requests through the
    /// control interface to handle utilization changes.
    #[inline]
    pub fn scheduler_control_enabled(&self) -> bool {
        self.domain().as_ref().is_some_and(|domain| domain.scheduler_control_enabled())
    }

    /// Returns the 0-based active power level index when the processor is not idle.
    #[inline]
    pub const fn active_power_level(&self) -> Option<u8> {
        self.active_power_level
    }

    /// Returns the 0-based active power level index the processor is in the process of
    /// transitioning to.
    #[inline]
    pub const fn desired_active_power_level(&self) -> Option<u8> {
        self.desired_active_power_level
    }

    /// Returns the current 0-based idle state index (`0` = shallowest idle state).
    #[inline]
    pub const fn idle_state_index(&self) -> u8 {
        self.idle_state_index
    }

    /// Returns the active power of the current active power level in nanowatts. Returns zero if
    /// there is no active power level or no domain is set.
    #[inline]
    pub fn active_power_coefficient_nw(&self) -> u64 {
        if let (Some(domain), Some(active_power_level)) = (self.domain(), self.active_power_level) {
            return domain.model().active_levels()[active_power_level as usize].active_power_nw();
        }
        0
    }

    /// Returns the steady-state idle power consumption in nanowatts at the current
    /// `idle_state_index` and `active_power_level`. Returns zero if no domain is set, no idle
    /// state is configured, or the current idle state is `ClockGated` and `active_power_level` is
    /// `None`.
    #[inline]
    pub fn idle_power_nw(&self) -> u64 {
        if let Some(domain) = self.domain() {
            return domain.model().idle_power_nw(
                self.idle_state_index as usize,
                self.active_power_level.map(usize::from),
            );
        }
        0
    }

    /// Returns true if the given 0-based power level index is a valid active power level.
    #[inline]
    pub fn is_valid_active_power_level(&self, power_level: u8) -> bool {
        if let Some(domain) = self.domain() {
            return (power_level as usize) < domain.model().active_levels().len();
        }
        false
    }

    /// Returns the processing rate of the fastest power level in this domain.
    #[inline]
    pub fn max_processing_rate(&self) -> ProcessingRate {
        if let Some(domain) = self.domain() {
            return domain.model().max_processing_rate();
        }
        ProcessingRate::from_raw(0)
    }

    /// Returns the processing rate of the current active power level. Returns zero if there is no
    /// active power level or no domain is set.
    #[inline]
    pub fn active_processing_rate(&self) -> ProcessingRate {
        if let (Some(domain), Some(active_power_level)) = (self.domain(), self.active_power_level) {
            return domain.model().active_levels()[active_power_level as usize].processing_rate();
        }
        ProcessingRate::from_raw(0)
    }

    /// Returns the processing rate of the preceding active power level (i.e. the
    /// lower bound of the current active power level). Returns zero if there is no
    /// preceding active power level, no active power level is set, or no domain
    /// is set.
    #[inline]
    pub fn preceding_active_processing_rate(&self) -> ProcessingRate {
        if let (Some(domain), Some(active_power_level)) = (self.domain(), self.active_power_level) {
            let index = active_power_level as usize;
            if index > 0 {
                return domain.model().active_levels()[index - 1].processing_rate();
            }
        }
        ProcessingRate::from_raw(0)
    }

    /// Returns the targeted active power level (the in-flight desired level if set,
    /// otherwise the current active level).
    #[inline]
    pub fn target_active_power_level(&self) -> Option<u8> {
        self.desired_active_power_level.or(self.active_power_level)
    }

    /// Returns the processing rate of the targeted active power level (the in-flight
    /// desired level if set, otherwise the current active level).
    #[inline]
    pub fn target_processing_rate(&self) -> ProcessingRate {
        if let Some(domain) = self.domain()
            && let Some(level) = self.target_active_power_level()
        {
            return domain.model().active_levels()[level as usize].processing_rate();
        }
        ProcessingRate::from_raw(0)
    }

    /// Returns the processing rate of the active power level immediately preceding
    /// the targeted active power level (i.e. the lower bound of the targeted active
    /// power level).
    #[inline]
    pub fn preceding_target_processing_rate(&self) -> ProcessingRate {
        if let Some(domain) = self.domain()
            && let Some(level) = self.target_active_power_level()
        {
            let index = level as usize;
            if index > 0 {
                return domain.model().active_levels()[index - 1].processing_rate();
            }
        }
        ProcessingRate::from_raw(0)
    }

    /// Returns true if the targeted active power level has an active power level
    /// preceding it (i.e. is not the lowest active power level).
    #[inline]
    pub fn has_preceding_target_power_level(&self) -> bool {
        if self.domain().is_some()
            && let Some(level) = self.target_active_power_level()
        {
            return level > 0;
        }
        false
    }

    /// Returns the current utilization of the processor.
    #[inline]
    pub const fn normalized_utilization(&self) -> Utilization {
        self.normalized_utilization
    }

    /// Returns the total normalized utilization of the domain this processor belongs to.
    #[inline]
    pub fn total_normalized_utilization(&self) -> Utilization {
        if let Some(domain) = self.domain() {
            return domain.total_normalized_utilization();
        }
        Utilization::from_raw(0)
    }

    /// Updates the power domain set and associates this power state with the domain in the set
    /// matching the given CPU number, swapping `power_domain_set` with the previous power domain
    /// set in place.
    pub fn update_power_domain_set(&mut self, power_domain_set: &mut PowerDomainSet, cpu_num: u32) {
        let domain = power_domain_set.find_by_cpu_num(cpu_num).cloned();

        if let Some(current_domain) = &self.domain {
            // Relaxed suffices: domain utilization sum is a standalone heuristic metric that does
            // not synchronize other memory accesses.
            current_domain
                .total_normalized_utilization_atomic()
                .fetch_sub(self.normalized_utilization.raw_value(), Ordering::Relaxed);
        }

        self.active_power_level = None;
        self.desired_active_power_level = None;
        self.idle_state_index = 0;
        self.domain = domain;

        if let Some(domain) = &self.domain {
            let control_argument_result = domain.controller().get_current_power_level(domain.id());
            if let Ok(control_argument) = control_argument_result {
                let level = domain.model().find_active_power_level(
                    domain.controller().control_interface(),
                    control_argument,
                );
                self.active_power_level = level;
                self.desired_active_power_level = level;
            }

            // Relaxed suffices: domain utilization sum is a standalone heuristic metric that does
            // not synchronize other memory accesses.
            domain
                .total_normalized_utilization_atomic()
                .fetch_add(self.normalized_utilization.raw_value(), Ordering::Relaxed);
        }

        core::mem::swap(power_domain_set, &mut self.power_domain_set);
    }

    /// Returns the power domain set configured for this processor.
    #[inline]
    pub const fn power_domain_set(&self) -> &PowerDomainSet {
        &self.power_domain_set
    }

    /// Posts a request to transition the power domain associated with this power state to a given
    /// 0-based active power level from the current energy model.
    ///
    /// Ignored when no domain is set. Asserts that `active_power_level` is in bounds of
    /// `domain.model().active_levels()`.
    ///
    /// `cpu_num` is the CPU associated with this power state.
    /// `active_power_level` is the desired 0-based active power level index.
    pub fn request_transition(
        &mut self,
        cpu_num: u32,
        active_power_level: u8,
    ) -> Option<PowerLevelUpdateRequest> {
        let Some(domain) = &self.domain else {
            return None;
        };

        self.active_power_level?;

        let model = domain.model();
        assert!((active_power_level as usize) < model.active_levels().len(), "ASSERT FAILED");

        if self.desired_active_power_level == Some(active_power_level) {
            return None;
        }

        self.desired_active_power_level = Some(active_power_level);

        let level = &model.active_levels()[active_power_level as usize];

        let mut transition = PowerLevelUpdateRequest {
            domain_id: domain.id(),
            target_id: domain.id(),
            control: level.control(),
            control_argument: level.control_argument(),
            options: 0,
        };

        if level.targets_cpus() {
            transition.target_id = cpu_num;
            transition.options |= POWER_LEVEL_OPTIONS_DOMAIN_INDEPENDENT as u32;
        }

        Some(transition)
    }

    /// Updates the 0-based active power level of this power state. Typically called in response to
    /// the power level controller completing a power level transition request.
    pub fn update_active_power_level(&mut self, level: u8) -> Result<(), Status> {
        let Some(domain) = &self.domain else {
            return Err(Status::BAD_STATE);
        };

        if (level as usize) >= domain.model().active_levels().len() {
            return Err(Status::OUT_OF_RANGE);
        }

        let was_at_desired = self.desired_active_power_level == self.active_power_level;
        self.active_power_level = Some(level);
        if was_at_desired || self.desired_active_power_level == Some(level) {
            self.desired_active_power_level = Some(level);
        }
        Ok(())
    }

    /// Update the utilization of this processor and the total utilization of its domain.
    #[inline]
    pub fn update_utilization(&mut self, utilization_delta: Utilization) -> Utilization {
        if let Some(domain) = self.domain() {
            // Relaxed suffices: domain utilization sum is a standalone heuristic metric that does
            // not synchronize other memory accesses.
            domain
                .total_normalized_utilization_atomic()
                .fetch_add(utilization_delta.raw_value(), Ordering::Relaxed);
        }
        self.normalized_utilization += utilization_delta;
        self.normalized_utilization
    }
}

/// Unit tests for per-processor power state tracking.
#[cfg(all(test, feature = "userspace"))]
mod tests {
    use fbl::RefPtr;
    use zx_status::Status;

    use super::super::energy_model::{
        ActivePowerLevelConfig, EnergyModel, IdlePowerModel, IdlePowerStateConfig, IdleStateFlags,
        POWER_LEVEL_OPTIONS_DOMAIN_INDEPENDENT, PowerDomain, PowerDomainConfig, PowerDomainSet,
    };
    use super::super::power_level_controller::TestPowerLevelController;
    use super::super::{ControlInterface, ProcessingRate, Utilization};
    use super::PowerState;

    const MODEL_ID: u32 = 123;
    const ACTIVE_LEVELS: u8 = 5;
    const DEFAULT_ACTIVE_POWER_LEVELS: usize = 7;
    const DEFAULT_IDLE_STATES: usize = 3;

    const ZERO_UTILIZATION: Utilization = Utilization::from_raw(0);

    const fn active_power_nw_for_level(i: usize) -> u64 {
        ((i + 1) as u64) * 100
    }

    const fn static_power_nw_for_level(i: usize) -> u64 {
        ((i + 1) as u64) * 10
    }

    fn make_cpu_mask(cpus: &[u32]) -> u64 {
        let mut mask = 0u64;
        for &cpu in cpus {
            mask |= 1u64 << cpu;
        }
        mask
    }

    fn make_power_domain_helper(id: u32, cpus: &[u32]) -> RefPtr<PowerDomain> {
        let model = EnergyModel::create_for_test(DEFAULT_IDLE_STATES, DEFAULT_ACTIVE_POWER_LEVELS);
        make_power_domain_with_model(id, model, cpus)
    }

    fn make_power_domain_with_model(
        id: u32,
        model: EnergyModel,
        cpus: &[u32],
    ) -> RefPtr<PowerDomain> {
        PowerDomain::create_for_test(id, make_cpu_mask(cpus), model).expect("valid power domain")
    }

    fn test_controller(domain: &PowerDomain) -> &TestPowerLevelController {
        domain.controller().as_test()
    }

    /// Creates a [`PowerState`] attached to the standard transition-test domain, optionally
    /// initializing its active power level.
    fn make_transition_state(initial_active_level: Option<u8>) -> PowerState {
        let energy_model =
            EnergyModel::create_for_test(DEFAULT_IDLE_STATES, ACTIVE_LEVELS as usize);
        let domain = make_power_domain_with_model(MODEL_ID, energy_model, &[0, 1, 2, 3, 4, 5]);

        let mut state = PowerState::new();
        state.update_power_domain_set(&mut PowerDomainSet::create_for_test(Some(&domain)), 0);
        assert!(state.domain().as_ref().is_some_and(|d| RefPtr::ptr_eq(d, &domain)));
        if let Some(level) = initial_active_level {
            assert_eq!(state.update_active_power_level(level), Ok(()));
        }
        state
    }

    /// Verifies the default state of a newly constructed `PowerState`.
    #[test]
    fn default() {
        let mut state = PowerState::new();
        assert!(state.domain().is_none());
        assert!(!state.is_enabled());
        assert!(state.domain_id().is_none());
        assert!(!state.is_serving());
        assert!(state.active_power_level().is_none());
        assert!(state.desired_active_power_level().is_none());
        assert_eq!(state.active_power_coefficient_nw(), 0);
        assert_eq!(state.idle_power_nw(), 0);
        assert_eq!(state.update_active_power_level(0), Err(Status::BAD_STATE));
        assert_eq!(state.normalized_utilization(), ZERO_UTILIZATION);
    }

    /// Verifies that updating the power domain set installs the domain and clears power levels.
    #[test]
    fn update_domain_sets_model() {
        let domain = make_power_domain_helper(MODEL_ID, &[0, 1, 2, 3, 4, 5]);

        let mut state = PowerState::new();
        state.update_power_domain_set(&mut PowerDomainSet::create_for_test(Some(&domain)), 0);

        assert!(state.domain().as_ref().is_some_and(|d| RefPtr::ptr_eq(d, &domain)));
        assert_eq!(state.domain_id(), Some(MODEL_ID));
        assert!(state.active_power_level().is_none());
        assert!(state.desired_active_power_level().is_none());
        assert_eq!(state.active_power_coefficient_nw(), 0);
        // Clock-gated WFI without a known active OPP reports 0 nW.
        assert_eq!(state.idle_power_nw(), 0);
    }

    /// Verifies that idle power tracks active static power and reports 0 nW with no idle states.
    #[test]
    fn idle_power_tracks_active_static_power_and_empty_idle_states() {
        let energy_model = EnergyModel::create_for_test(3, ACTIVE_LEVELS as usize);
        let domain = make_power_domain_with_model(MODEL_ID, energy_model, &[0, 1]);

        let mut state = PowerState::new();
        state.update_power_domain_set(&mut PowerDomainSet::create_for_test(Some(&domain)), 0);

        // State 0 is ClockGated WFI: `idle_power_nw()` tracks the active OPP's `static_power_nw`.
        assert_eq!(state.update_active_power_level(0), Ok(()));
        assert_eq!(state.active_power_coefficient_nw(), active_power_nw_for_level(0));
        assert_eq!(state.idle_power_nw(), static_power_nw_for_level(0));

        assert_eq!(state.update_active_power_level(3), Ok(()));
        assert_eq!(state.active_power_coefficient_nw(), active_power_nw_for_level(3));
        assert_eq!(state.idle_power_nw(), static_power_nw_for_level(3));

        // Domains with no configured idle states report 0 nW.
        let empty_idle_model = EnergyModel::create_for_test(0, ACTIVE_LEVELS as usize);
        let empty_idle_domain =
            make_power_domain_with_model(MODEL_ID + 1, empty_idle_model, &[0, 1]);
        state.update_power_domain_set(
            &mut PowerDomainSet::create_for_test(Some(&empty_idle_domain)),
            0,
        );
        assert_eq!(state.update_active_power_level(3), Ok(()));
        assert_eq!(state.idle_power_nw(), 0);
    }

    /// Verifies replacing a domain with the same model ID queries the new controller's level.
    #[test]
    fn update_domain_keeps_power_level_when_same_model_id() {
        let domain = make_power_domain_helper(MODEL_ID, &[0, 1, 2, 3, 4, 5]);
        let domain2 = make_power_domain_helper(MODEL_ID, &[0, 1, 2, 3, 4]);

        let mut state = PowerState::new();
        state.update_power_domain_set(&mut PowerDomainSet::create_for_test(Some(&domain)), 0);
        assert!(state.domain().as_ref().is_some_and(|d| RefPtr::ptr_eq(d, &domain)));
        assert_eq!(state.update_active_power_level(1), Ok(()));

        test_controller(&domain2).set_current_power_level(Some(0));

        state.update_power_domain_set(&mut PowerDomainSet::create_for_test(Some(&domain2)), 0);
        assert!(state.domain().as_ref().is_some_and(|d| RefPtr::ptr_eq(d, &domain2)));
        assert_eq!(state.active_power_level(), Some(0));
        assert_eq!(state.desired_active_power_level(), Some(0));
    }

    /// Verifies replacing a domain with a different model ID queries the new controller's level.
    #[test]
    fn update_domain_clears_power_level_when_different_model_id() {
        let domain = make_power_domain_helper(MODEL_ID, &[0, 1, 2, 3, 4, 5]);
        let domain2 = make_power_domain_helper(MODEL_ID + 1, &[0, 1, 2, 3, 4, 5]);

        let mut state = PowerState::new();
        state.update_power_domain_set(&mut PowerDomainSet::create_for_test(Some(&domain)), 0);
        assert!(state.domain().as_ref().is_some_and(|d| RefPtr::ptr_eq(d, &domain)));
        assert_eq!(state.update_active_power_level(2), Ok(()));

        test_controller(&domain2).set_current_power_level(Some(1));

        state.update_power_domain_set(&mut PowerDomainSet::create_for_test(Some(&domain2)), 0);
        assert!(state.domain().as_ref().is_some_and(|d| RefPtr::ptr_eq(d, &domain2)));
        assert_eq!(state.active_power_level(), Some(1));
        assert_eq!(state.desired_active_power_level(), Some(1));
    }

    /// Verifies transition requests are ignored when no domain is configured.
    #[test]
    fn transition_when_model_is_unknown() {
        let mut state = PowerState::new();
        assert!(state.request_transition(1, 0).is_none());
    }

    /// Verifies transition requests are ignored when the active power level is unknown.
    #[test]
    fn transition_when_power_level_is_unknown() {
        let mut state = make_transition_state(None);
        assert!(state.request_transition(1, 1).is_none());
    }

    /// Verifies transition requests matching the desired power level are ignored.
    #[test]
    fn transition_when_power_level_is_desired_power_level() {
        let mut state = make_transition_state(Some(0));
        assert!(state.request_transition(1, 0).is_none());
    }

    /// Verifies duplicate in-flight requests are suppressed while newer desired levels proceed.
    #[test]
    fn transition_when_power_level_is_already_in_flight() {
        let mut state = make_transition_state(Some(0));

        // First request for a higher level succeeds and enters in-flight state.
        assert!(state.request_transition(1, 1).is_some());
        assert_eq!(state.desired_active_power_level(), Some(1));

        // Subsequent request for the same level is suppressed.
        assert!(state.request_transition(1, 1).is_none());

        // Request for an even higher level updates the desired level and succeeds.
        assert!(state.request_transition(1, 2).is_some());
        assert_eq!(state.desired_active_power_level(), Some(2));

        // Acknowledging the transition updates active and desired levels.
        assert_eq!(state.update_active_power_level(2), Ok(()));
        assert_eq!(state.active_power_level(), Some(2));
        assert_eq!(state.desired_active_power_level(), Some(2));
        assert!(state.request_transition(1, 2).is_none());
    }

    /// Verifies active power level bounds checks on validation and update.
    #[test]
    fn transition_and_update_out_of_range() {
        let mut state = make_transition_state(Some(0));

        assert!(state.is_valid_active_power_level(0));
        assert!(state.is_valid_active_power_level(ACTIVE_LEVELS - 1));
        assert!(!state.is_valid_active_power_level(ACTIVE_LEVELS));
        assert_eq!(state.update_active_power_level(ACTIVE_LEVELS), Err(Status::OUT_OF_RANGE));
    }

    /// Verifies that requesting a transition to an out-of-range active level panics.
    #[test]
    #[should_panic(expected = "ASSERT FAILED")]
    #[cfg_attr(
        all(panic = "abort", any(feature = "variant_asan", feature = "variant_hwasan")),
        ignore
    )]
    fn transition_out_of_range_panics() {
        let mut state = make_transition_state(Some(0));
        let _ = state.request_transition(1, ACTIVE_LEVELS);
    }

    /// Verifies utilization updates reflect on the currently associated domain and migrate on
    /// domain changes.
    #[test]
    fn update_utilization_reflects_on_domain() {
        let one_half_utilization = Utilization::from(ffl::Fixed::<i64, 31>::from_ratio(1, 2));
        let one_quarter_utilization = Utilization::from(ffl::Fixed::<i64, 31>::from_ratio(1, 4));

        let energy_model =
            EnergyModel::create_for_test(DEFAULT_IDLE_STATES, ACTIVE_LEVELS as usize);
        let energy_model2 =
            EnergyModel::create_for_test(DEFAULT_IDLE_STATES, ACTIVE_LEVELS as usize);
        let domain = make_power_domain_with_model(MODEL_ID, energy_model, &[0, 1, 2, 3, 4, 5]);
        let domain2 =
            make_power_domain_with_model(MODEL_ID + 1, energy_model2, &[0, 1, 2, 3, 4, 5]);

        let mut state = PowerState::new();

        assert_eq!(state.normalized_utilization(), ZERO_UTILIZATION);
        assert_eq!(domain.total_normalized_utilization(), ZERO_UTILIZATION);
        assert_eq!(domain2.total_normalized_utilization(), ZERO_UTILIZATION);

        // Update utilization before associating with a domain.
        state.update_utilization(one_half_utilization);

        assert_eq!(state.normalized_utilization(), one_half_utilization);
        assert_eq!(domain.total_normalized_utilization(), ZERO_UTILIZATION);
        assert_eq!(domain2.total_normalized_utilization(), ZERO_UTILIZATION);

        // Associating with a domain should update the domain total.
        state.update_power_domain_set(&mut PowerDomainSet::create_for_test(Some(&domain)), 0);
        assert!(state.domain().as_ref().is_some_and(|d| RefPtr::ptr_eq(d, &domain)));

        assert_eq!(domain.total_normalized_utilization(), one_half_utilization);
        assert_eq!(domain2.total_normalized_utilization(), ZERO_UTILIZATION);

        // Update utilization while associated with a domain.
        state.update_utilization(-one_quarter_utilization);

        assert_eq!(state.normalized_utilization(), one_quarter_utilization);
        assert_eq!(domain.total_normalized_utilization(), one_quarter_utilization);
        assert_eq!(domain2.total_normalized_utilization(), ZERO_UTILIZATION);

        // Changing to a different domain should move the utilization from the
        // previous domain to the new domain.
        state.update_power_domain_set(&mut PowerDomainSet::create_for_test(Some(&domain2)), 0);

        assert_eq!(state.normalized_utilization(), one_quarter_utilization);
        assert_eq!(domain.total_normalized_utilization(), ZERO_UTILIZATION);
        assert_eq!(domain2.total_normalized_utilization(), one_quarter_utilization);
    }

    /// Verifies preceding active and target processing rates across level changes and in-flight
    /// transitions.
    #[test]
    fn preceding_target_and_active_power_level() {
        let mut state = make_transition_state(Some(0));

        // At active index 0, there is no preceding active level.
        let level0_rate = state.active_processing_rate();
        assert!(level0_rate > ProcessingRate::from_raw(0));
        assert!(!state.has_preceding_target_power_level());
        assert_eq!(state.preceding_target_processing_rate(), ProcessingRate::from_raw(0));
        assert_eq!(state.preceding_active_processing_rate(), ProcessingRate::from_raw(0));

        // At active index 1, the preceding active level is index 0.
        assert_eq!(state.update_active_power_level(1), Ok(()));
        assert!(state.has_preceding_target_power_level());
        assert_eq!(state.preceding_target_processing_rate(), level0_rate);
        assert_eq!(state.preceding_active_processing_rate(), level0_rate);

        // While a transition from index 1 to index 3 is in flight, target precedes index 3
        // (level 2) whereas active still precedes index 1 (level 0).
        assert_eq!(state.update_active_power_level(2), Ok(()));
        let level2_rate = state.active_processing_rate();
        assert_eq!(state.update_active_power_level(1), Ok(()));
        assert!(state.request_transition(1, 3).is_some());
        assert!(state.has_preceding_target_power_level());
        assert_eq!(state.preceding_target_processing_rate(), level2_rate);
        assert_eq!(state.preceding_active_processing_rate(), level0_rate);
    }

    /// Verifies `PowerState::scheduler_control_enabled` tracks the domain's flag.
    #[test]
    fn scheduler_control_enabled() {
        let domain = make_power_domain_helper(MODEL_ID, &[0, 1, 2, 3, 4, 5]);

        let mut state = PowerState::new();
        assert!(!state.scheduler_control_enabled());

        state.update_power_domain_set(&mut PowerDomainSet::create_for_test(Some(&domain)), 0);
        assert!(!state.scheduler_control_enabled());

        domain.set_scheduler_control_enabled(true);
        assert!(state.scheduler_control_enabled());

        domain.set_scheduler_control_enabled(false);
        assert!(!state.scheduler_control_enabled());
    }

    /// Verifies that an unknown control argument reported by the controller leaves power levels
    /// unset.
    #[test]
    fn update_domain_with_unknown_control_argument_leaves_level_unset() {
        let domain = make_power_domain_helper(MODEL_ID, &[0, 1]);
        test_controller(&domain).set_current_power_level(Some(99));

        let mut state = PowerState::new();
        state.update_power_domain_set(&mut PowerDomainSet::create_for_test(Some(&domain)), 0);
        assert!(state.active_power_level().is_none());
        assert!(state.desired_active_power_level().is_none());
        assert_eq!(state.idle_power_nw(), 0);
        assert!(state.request_transition(0, 0).is_none());
    }

    /// Verifies that domain-independent active levels target `cpu_num`.
    #[test]
    fn domain_independent_active_transition_targets_cpu() {
        let active_levels = [
            ActivePowerLevelConfig {
                options: POWER_LEVEL_OPTIONS_DOMAIN_INDEPENDENT,
                processing_rate: 100,
                frequency_khz: 0,
                active_power_nw: 1_000_000,
                static_power_nw: 100_000,
                control_interface: ControlInterface::CpuDriver,
                control_argument: 10,
                diagnostic_name: "opp0",
            },
            ActivePowerLevelConfig {
                options: POWER_LEVEL_OPTIONS_DOMAIN_INDEPENDENT,
                processing_rate: 200,
                frequency_khz: 0,
                active_power_nw: 2_000_000,
                static_power_nw: 200_000,
                control_interface: ControlInterface::CpuDriver,
                control_argument: 20,
                diagnostic_name: "opp1",
            },
        ];
        let config = PowerDomainConfig {
            domain_id: 123,
            cpu_mask: 0x0f,
            active_levels: &active_levels,
            idle_states: &[],
            active_transitions: &[],
        };
        let model = EnergyModel::create_from_config(&config, 0).expect("valid model");
        let domain = PowerDomain::create_for_test(123, 0x0f, model).expect("valid domain");
        let mut domain_set = PowerDomainSet::create_for_test(Some(&domain));

        let mut state = PowerState::new();
        state.update_power_domain_set(&mut domain_set, 2);
        assert!(state.update_active_power_level(0).is_ok());

        let req = state.request_transition(2, 1).expect("expected transition request");
        assert_eq!(req.domain_id, 123);
        assert_eq!(req.target_id, 2);
        assert_eq!(req.control_argument, 20);
        assert_eq!(req.options, POWER_LEVEL_OPTIONS_DOMAIN_INDEPENDENT as u32);
    }

    /// Verifies `PowerState::idle_power_nw` across `ClockGated` and `PowerGated` states.
    #[test]
    fn idle_power_nw_tracks_opp_and_power_gated_residual() {
        let active_levels = [
            ActivePowerLevelConfig {
                options: 0,
                processing_rate: 100,
                frequency_khz: 0,
                active_power_nw: 1_000_000,
                static_power_nw: 150_000,
                control_interface: ControlInterface::CpuDriver,
                control_argument: 0,
                diagnostic_name: "opp0",
            },
            ActivePowerLevelConfig {
                options: 0,
                processing_rate: 200,
                frequency_khz: 0,
                active_power_nw: 2_500_000,
                static_power_nw: 400_000,
                control_interface: ControlInterface::CpuDriver,
                control_argument: 1,
                diagnostic_name: "opp1",
            },
        ];
        let clock_gated_idle = [IdlePowerStateConfig::ARM_WFI];
        let power_gated_idle = [
            IdlePowerStateConfig::ARM_WFI,
            IdlePowerStateConfig {
                power_model: IdlePowerModel::PowerGated { residual_power_nw: 25_000 },
                entry_latency_ns: 1_000,
                exit_latency_ns: 2_000,
                min_residency_ns: 10_000,
                scope_cpu_mask: 0x03,
                flags: IdleStateFlags::LOCAL_TIMER_STOPS,
                control_interface: ControlInterface::ArmPsci,
                control_argument: 0x0100_0001,
                diagnostic_name: "c2",
            },
        ];

        let mut state = PowerState::new();
        let set_domain_idle_states =
            |state: &mut PowerState, domain_id: u32, idle_states: &[IdlePowerStateConfig<'_>]| {
                let model = EnergyModel::create_from_config(
                    &PowerDomainConfig {
                        domain_id,
                        cpu_mask: 0x03,
                        active_levels: &active_levels,
                        idle_states,
                        active_transitions: &[],
                    },
                    0,
                )
                .expect("valid energy model");
                let domain =
                    PowerDomain::create_for_test(domain_id, 0x03, model).expect("valid domain");
                let mut domain_set = PowerDomainSet::create_for_test(Some(&domain));
                state.update_power_domain_set(&mut domain_set, 0);
            };

        // ClockGated idle state tracks the active OPP's static_power_nw.
        set_domain_idle_states(&mut state, 1, &clock_gated_idle);
        assert_eq!(state.idle_state_index(), 0);
        assert_eq!(state.idle_power_nw(), 0);

        assert!(state.update_active_power_level(0).is_ok());
        assert_eq!(state.idle_power_nw(), 150_000);
        assert!(state.update_active_power_level(1).is_ok());
        assert_eq!(state.idle_power_nw(), 400_000);

        // PowerGated idle state (index 1) reports residual_power_nw regardless of active OPP,
        // while baseline ClockGated WFI (index 0) continues tracking OPP static power.
        set_domain_idle_states(&mut state, 2, &power_gated_idle);
        state.idle_state_index = 1;
        assert_eq!(state.idle_power_nw(), 25_000);
        assert!(state.update_active_power_level(0).is_ok());
        assert_eq!(state.idle_power_nw(), 25_000);
        assert!(state.update_active_power_level(1).is_ok());
        assert_eq!(state.idle_power_nw(), 25_000);
        state.idle_state_index = 0;
        assert_eq!(state.idle_power_nw(), 400_000);

        // Empty idle_states slice reports 0 nW.
        set_domain_idle_states(&mut state, 3, &[]);
        assert!(state.update_active_power_level(1).is_ok());
        assert_eq!(state.idle_power_nw(), 0);
    }
}
