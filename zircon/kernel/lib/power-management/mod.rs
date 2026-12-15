// Copyright 2025 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Kernel power management subsystem.

pub mod energy_model;
mod idle_governor;
#[cfg(not(feature = "userspace"))]
pub mod pdev_power_level_controller;
pub mod power_level_controller;
#[cfg(all(ktest, not(feature = "userspace")))]
mod power_management_tests;
pub mod power_state;

/// The normalized processing rate of a CPU, relative to the fastest CPU in the system.
pub type ProcessingRate = ffl::FastFixed<i64, 31>;

/// The normalized utilization of a CPU by a task or set of tasks.
pub type Utilization = ffl::FastFixed<i64, 31>;

pub use energy_model::{
    ActivePowerLevel, ActivePowerLevelConfig, DownscaleHysteresis, EnergyModel, IdlePowerModel,
    IdlePowerState, IdlePowerStateConfig, IdleStateFlags, POWER_LEVEL_OPTIONS_DOMAIN_INDEPENDENT,
    PowerDomain, PowerDomainConfig, PowerDomainSet, PowerLevelTransition,
    ProcessorPowerLevelTransition, TransitionMatrix,
};
#[cfg(not(feature = "userspace"))]
pub use energy_model::{boot_boost_enabled, register_domains, set_rate_limits};
pub use idle_governor::{
    IdleAttemptOutcome, IdleSelection, IdleWakeupPredictor, IdleWakeupResolution,
    MAX_IDLE_SELECTION_CANDIDATES, SelectedIdleStates, TimerStopSupport, compute_idle_energy_nj,
    coordination_scope_mask, has_selectable_idle_state_where, resolve_idle_wakeup,
    select_idle_state_where, shallow_idle_duration_ns,
};
#[cfg(not(feature = "userspace"))]
pub use pdev_power_level_controller::PDevPowerLevelController;
pub use power_level_controller::{
    ControlInterface, PowerLevelController, PowerLevelControllerBase, PowerLevelControllerHandle,
    PowerLevelUpdateRequest,
};
pub use power_state::PowerState;
