// Copyright 2024 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! CPU energy model, active power levels, idle power states, transition costs, and power domains.

use bitflags::bitflags;
use core::ops;
use core::sync::atomic::{AtomicI64, AtomicU64, Ordering};

use fbl::{NameArray, Vector};
use kalloc::Box;
use kalloc::prelude::*;
use zx_status::Status;
use zx_types::{
    ZX_MAX_NAME_LEN, ZX_PROCESSOR_POWER_CONTROL_ARM_PSCI, ZX_PROCESSOR_POWER_CONTROL_ARM_WFI,
    ZX_PROCESSOR_POWER_CONTROL_CPU_DRIVER, ZX_PROCESSOR_POWER_CONTROL_RISCV_SBI,
    ZX_PROCESSOR_POWER_CONTROL_RISCV_WFI, ZX_PROCESSOR_POWER_LEVEL_OPTIONS_DOMAIN_INDEPENDENT,
    ZX_TIME_INFINITE, zx_duration_mono_t, zx_instant_mono_t,
};

use super::power_level_controller::PowerLevelControllerHandle;
#[cfg(any(all(test, feature = "userspace"), all(ktest, not(feature = "userspace"))))]
use super::power_level_controller::TestPowerLevelController;
use super::{ControlInterface, ProcessingRate, Utilization};
#[cfg(not(feature = "userspace"))]
use {
    super::pdev_power_level_controller::PDevPowerLevelController,
    super::power_level_controller::to_string as control_interface_to_string,
    crate::arch_rs::{CpuAlignMarker, MAX_CACHE_LINE},
    crate::kernel::mp::SMP_MAX_CPUS,
    crate::kernel::percpu::PerCpu,
    crate::kernel::scheduler::Scheduler,
    crate::kernel::types::{INVALID_CPU, cpu_mask_t, cpu_num_to_mask, remove_cpu_from_mask},
    debug::dprintf,
    kprint::kprintln,
    zr::AtomicConstPtr,
    zx_types::{ZX_CPU_PERF_LIMIT_TYPE_RATE, zx_cpu_perf_limit_t},
};

/// Power level option bit indicating that an active power level may be transitioned on a per-CPU
/// basis without affecting other CPUs in the same power domain.
pub const POWER_LEVEL_OPTIONS_DOMAIN_INDEPENDENT: u64 =
    ZX_PROCESSOR_POWER_LEVEL_OPTIONS_DOMAIN_INDEPENDENT;

/// Maximum number of power domains supported in a [`PowerDomainSet`].
const MAX_POWER_DOMAINS: usize = 4;

/// Sentinel for [`PowerDomain::down_hold`] indicating no down-scale hysteresis hold is active.
const DOWN_HOLD_NONE: u64 = 0;

/// Number of low bits reserved in [`PowerDomain::down_hold`] for the owning CPU number (`0..64`),
/// matching [`PowerDomain::cpus`] (`u64`).
const DOWN_HOLD_CPU_BITS: u32 = 6;

/// Bit mask extracting the owning CPU number from [`PowerDomain::down_hold`].
const DOWN_HOLD_CPU_MASK: u64 = (1u64 << DOWN_HOLD_CPU_BITS) - 1;

/// Quantum (64 ns) to which packed down-hold deadlines are rounded up.
const DOWN_HOLD_QUANTUM_NS: u64 = 1u64 << DOWN_HOLD_CPU_BITS;

/// Bit mask extracting the 64 ns-quantized monotonic deadline from [`PowerDomain::down_hold`].
const DOWN_HOLD_DEADLINE_MASK: u64 = !DOWN_HOLD_CPU_MASK;

/// Largest monotonic deadline representable in [`PowerDomain::down_hold`] (`i64::MAX` rounded down
/// to a 64 ns boundary).
const DOWN_HOLD_MAX_DEADLINE_NS: zx_instant_mono_t =
    ((i64::MAX as u64) & DOWN_HOLD_DEADLINE_MASK) as zx_instant_mono_t;

/// Packs a positive monotonic deadline (rounded up to a 64 ns boundary) and owning CPU number
/// (`< 64`) into a single non-zero `u64` for atomic updates to [`PowerDomain::down_hold`].
#[inline]
fn pack_down_hold(deadline_ns: zx_instant_mono_t, owner_cpu: u32) -> u64 {
    debug_assert!(owner_cpu < u64::BITS);
    // Clamp to at least 1 ns so rounding up to 64 ns always yields a non-zero upper 58-bit
    // deadline, keeping `DOWN_HOLD_NONE == 0` unambiguous while covering `0..=i64::MAX`.
    let clamped = deadline_ns.max(1) as u64;
    let rounded =
        clamped.saturating_add(DOWN_HOLD_QUANTUM_NS - 1).min(DOWN_HOLD_MAX_DEADLINE_NS as u64)
            & DOWN_HOLD_DEADLINE_MASK;
    debug_assert_ne!(rounded, 0);
    rounded | (u64::from(owner_cpu) & DOWN_HOLD_CPU_MASK)
}

/// Unpacks a non-zero [`PowerDomain::down_hold`] word into `(deadline_ns, owner_cpu)`.
#[inline]
fn unpack_down_hold(packed: u64) -> (zx_instant_mono_t, u32) {
    debug_assert_ne!(packed, DOWN_HOLD_NONE);
    ((packed & DOWN_HOLD_DEADLINE_MASK) as zx_instant_mono_t, (packed & DOWN_HOLD_CPU_MASK) as u32)
}

/// Result of checking a [`PowerDomain`]'s down-scale hysteresis window at a given timestamp.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum DownscaleHysteresis {
    /// No down-scale hold is active (or the hold has expired); the caller may down-scale now.
    Proceed,
    /// Down-scaling is deferred until `deadline_ns`. When `arm_timer` is `true`, the calling CPU
    /// owns the hold wakeup and should clamp its preemption timer to `deadline_ns`.
    Defer {
        /// Monotonic timestamp (ns) when the down-scale hold expires.
        deadline_ns: zx_instant_mono_t,
        /// True if the calling CPU should clamp its preemption timer to `deadline_ns`.
        arm_timer: bool,
    },
    /// Another CPU concurrently consumed or cleared the expired hold; the caller should neither
    /// down-scale nor arm a new hold.
    Skip,
}

impl TryFrom<u64> for ControlInterface {
    type Error = Status;

    #[inline]
    fn try_from(value: u64) -> Result<Self, Self::Error> {
        match value {
            ZX_PROCESSOR_POWER_CONTROL_CPU_DRIVER => Ok(Self::CpuDriver),
            ZX_PROCESSOR_POWER_CONTROL_ARM_PSCI => Ok(Self::ArmPsci),
            ZX_PROCESSOR_POWER_CONTROL_ARM_WFI => Ok(Self::ArmWfi),
            ZX_PROCESSOR_POWER_CONTROL_RISCV_SBI => Ok(Self::RiscvSbi),
            ZX_PROCESSOR_POWER_CONTROL_RISCV_WFI => Ok(Self::RiscvWfi),
            _ => Err(Status::INVALID_ARGS),
        }
    }
}

/// Steady-state power model for a processor idle state.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum IdlePowerModel {
    /// Core clock is gated while the domain rail stays at the current active OPP.
    ClockGated,
    /// Core or cluster power switch opens; steady-state power is independent of active OPP.
    PowerGated {
        /// Steady-state residual power in nanowatts consumed while power-gated (`0` when fully
        /// gated or uncharacterized). The idle governor only compares `residual_power_nw` across
        /// `PowerGated` states with the same normalized coordination scope, so core-only `0 nW`
        /// per-CPU states do not suppress characterized cluster or system states.
        residual_power_nw: u64,
    },
}

bitflags! {
    /// Flags describing architectural properties of an [`IdlePowerState`].
    #[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
    pub struct IdleStateFlags: u32 {
        /// The per-CPU architectural timer stops while the core is in this idle state.
        const LOCAL_TIMER_STOPS = 1 << 0;
    }
}

/// Input descriptor for constructing an active-to-active [`PowerLevelTransition`].
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct ProcessorPowerLevelTransition {
    /// Time required for the transition to take effect.
    pub latency: zx_duration_mono_t,
    /// Energy consumed in nanojoules to perform the transition.
    pub energy_nj: u64,
    /// Source active power level index.
    pub from: u8,
    /// Target active power level index.
    pub to: u8,
}

/// Configuration descriptor for an active processor OPP when registering a [`PowerDomain`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct ActivePowerLevelConfig<'a> {
    /// Power level options (e.g. [`POWER_LEVEL_OPTIONS_DOMAIN_INDEPENDENT`]).
    pub options: u64,
    /// Non-zero processing rate associated with this active OPP.
    pub processing_rate: u64,
    /// Nominal clock frequency in kilohertz (kHz), or `0` if unspecified.
    pub frequency_khz: u32,
    /// Active power consumption in nanowatts while executing at this OPP.
    pub active_power_nw: u64,
    /// Steady-state static leakage power in nanowatts while clock-gated at this OPP's rail voltage.
    pub static_power_nw: u64,
    /// Control interface handling transitions to this active OPP.
    pub control_interface: ControlInterface,
    /// Control argument passed to the control interface.
    pub control_argument: u64,
    /// Diagnostic name string for debugging/inspect (truncated to `ZX_MAX_NAME_LEN - 1` bytes).
    pub diagnostic_name: &'a str,
}

/// Configuration descriptor for a processor idle state when registering a [`PowerDomain`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct IdlePowerStateConfig<'a> {
    /// Steady-state idle power model (`ClockGated` vs. `PowerGated`).
    pub power_model: IdlePowerModel,
    /// Worst-case latency in nanoseconds to enter the idle state.
    pub entry_latency_ns: zx_duration_mono_t,
    /// Worst-case latency in nanoseconds to exit the idle state back to execution.
    pub exit_latency_ns: zx_duration_mono_t,
    /// Minimum idle duration in nanoseconds required to break even on entry and exit energy.
    pub min_residency_ns: zx_duration_mono_t,
    /// Bitmask of CPUs coordinated by this idle state (`0` when scoped solely to the calling CPU).
    pub scope_cpu_mask: u64,
    /// Architectural flags for this idle state.
    pub flags: IdleStateFlags,
    /// Control interface handling entry into this idle state.
    pub control_interface: ControlInterface,
    /// Control argument passed to the control interface.
    pub control_argument: u64,
    /// Diagnostic name string for debugging/inspect (truncated to `ZX_MAX_NAME_LEN - 1` bytes).
    pub diagnostic_name: &'a str,
}

impl IdlePowerStateConfig<'static> {
    /// Standard clock-gated ARM WFI idle state descriptor.
    pub const ARM_WFI: Self = Self {
        power_model: IdlePowerModel::ClockGated,
        entry_latency_ns: 0,
        exit_latency_ns: 0,
        min_residency_ns: 0,
        scope_cpu_mask: 0,
        flags: IdleStateFlags::empty(),
        control_interface: ControlInterface::ArmWfi,
        control_argument: 0,
        diagnostic_name: "WFI",
    };
}

/// Configuration descriptor for registering a processor [`PowerDomain`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct PowerDomainConfig<'a> {
    /// Domain identifier.
    pub domain_id: u32,
    /// Bitmask of CPU core IDs belonging to this power domain.
    pub cpu_mask: u64,
    /// Supported active OPPs for this domain (must be non-empty).
    pub active_levels: &'a [ActivePowerLevelConfig<'a>],
    /// Supported idle states for this domain (may be empty). When non-empty, must include at
    /// least one baseline `ClockGated` architectural WFI (`ControlInterface::ArmWfi` or
    /// `ControlInterface::RiscvWfi`) entry, which [`EnergyModel::create_from_config`] sorts to
    /// index `0` (`CpuIdleState::Idle(0)`); non-empty slices lacking one fail with
    /// `Status::INVALID_ARGS`.
    pub idle_states: &'a [IdlePowerStateConfig<'a>],
    /// Active-to-active power level transitions for this domain, indexed by positions in
    /// `active_levels`. When empty, all active transitions default to zero cost. When non-empty,
    /// any `(from, to)` pair not listed is treated as an invalid transition.
    pub active_transitions: &'a [ProcessorPowerLevelTransition],
}

/// Kernel representation of an active processor Operating Performance Point (OPP).
#[derive(Copy, Clone, Debug)]
pub struct ActivePowerLevel {
    /// Options (e.g. [`POWER_LEVEL_OPTIONS_DOMAIN_INDEPENDENT`]).
    options: u64,
    /// Control interface used to transition to this active level.
    control: ControlInterface,
    /// Argument to be provided to the control interface.
    control_argument: u64,
    /// Normalized processing rate when operating at this active level.
    processing_rate: ProcessingRate,
    /// Active power consumption in nanowatts while executing at this OPP.
    active_power_nw: u64,
    /// Steady-state static leakage power in nanowatts while clock-gated at this OPP's rail voltage.
    static_power_nw: u64,
    /// Memoized energy efficiency cost `active_power_nw / processing_rate`.
    power_cost_nw_per_rate: u64,
    /// Diagnostic name.
    name: NameArray<ZX_MAX_NAME_LEN>,
    /// Nominal clock frequency in kilohertz (kHz), or `0` if unspecified.
    frequency_khz: u32,
    /// Sorted 0-based index of this level in its owning [`EnergyModel::active_levels`] slice.
    level: u8,
}

impl ActivePowerLevel {
    /// Scale for processing rates communicated to/from the userspace limits interface.
    pub const USER_PROCESSING_RATE_SCALE: u64 = 1000;

    /// Normalizes an integer processing rate relative to the maximum rate.
    #[inline]
    pub fn to_processing_rate(processing_rate: u64, max_processing_rate: u64) -> ProcessingRate {
        if max_processing_rate == 0 {
            core::hint::cold_path();
            return ProcessingRate::from_raw(0);
        }
        let quotient = ffl::FastFixed::<u64, 31>::from(
            ffl::FastFixed::<u64, 0>::from_raw(processing_rate)
                / ffl::FastFixed::<u64, 0>::from_raw(max_processing_rate),
        );
        ProcessingRate::from_raw(quotient.raw_value().min(i64::MAX as u64) as i64)
    }

    /// Converts a normalized `ProcessingRate` back to an integer rate relative to the maximum rate.
    #[inline]
    pub fn from_processing_rate(processing_rate: ProcessingRate, max_processing_rate: u64) -> u64 {
        let rate = ffl::FastFixed::<u64, 31>::from_raw(processing_rate.raw_value().max(0) as u64);
        ffl::FastFixed::<u64, 0>::from(
            rate * ffl::FastFixed::<u64, 0>::from_raw(max_processing_rate),
        )
        .raw_value()
    }

    /// Constructs an `ActivePowerLevel` from an [`ActivePowerLevelConfig`] descriptor.
    pub fn new(
        level_index: u8,
        config: &ActivePowerLevelConfig<'_>,
        max_processing_rate: u64,
    ) -> Self {
        let rate_scale =
            if max_processing_rate > 0 { max_processing_rate } else { config.processing_rate };
        let processing_rate = if config.processing_rate > 0 {
            Self::to_processing_rate(config.processing_rate, rate_scale)
                .max(ProcessingRate::from_raw(1))
        } else {
            ProcessingRate::from_raw(0)
        };
        let power_cost_nw_per_rate = config
            .active_power_nw
            .saturating_mul(rate_scale)
            .checked_div(config.processing_rate)
            .unwrap_or(0);
        let name = NameArray::from_bytes(config.diagnostic_name.as_bytes());
        Self {
            options: config.options,
            control: config.control_interface,
            control_argument: config.control_argument,
            processing_rate,
            active_power_nw: config.active_power_nw,
            static_power_nw: config.static_power_nw,
            power_cost_nw_per_rate,
            name,
            frequency_khz: config.frequency_khz,
            level: level_index,
        }
    }

    /// Processing rate when this active power level is selected.
    #[inline]
    pub const fn processing_rate(&self) -> ProcessingRate {
        self.processing_rate
    }

    /// Nominal clock frequency in kilohertz (kHz), or `0` if unspecified.
    #[inline]
    pub const fn frequency_khz(&self) -> u32 {
        self.frequency_khz
    }

    /// Active power consumption in nanowatts while executing at this level.
    #[inline]
    pub const fn active_power_nw(&self) -> u64 {
        self.active_power_nw
    }

    /// Steady-state static leakage power in nanowatts while clock-gated at this level's rail
    /// voltage.
    #[inline]
    pub const fn static_power_nw(&self) -> u64 {
        self.static_power_nw
    }

    /// Active power cost of this level, normalized by its processing rate.
    #[inline]
    pub const fn power_cost_nw_per_rate(&self) -> u64 {
        self.power_cost_nw_per_rate
    }

    /// ID of the interface handling transitions to this active level.
    #[inline]
    pub const fn control(&self) -> ControlInterface {
        self.control
    }

    /// Argument interpreted by the control interface to transition to this active level.
    #[inline]
    pub const fn control_argument(&self) -> u64 {
        self.control_argument
    }

    /// Returns true if this level may be transitioned on a per-CPU basis without affecting other
    /// CPUs in the same power domain.
    #[inline]
    pub const fn targets_cpus(&self) -> bool {
        (self.options & POWER_LEVEL_OPTIONS_DOMAIN_INDEPENDENT) != 0
    }

    /// Returns true if transitioning to this level transitions all CPUs in the power domain
    /// together.
    #[inline]
    pub const fn targets_power_domain(&self) -> bool {
        (self.options & POWER_LEVEL_OPTIONS_DOMAIN_INDEPENDENT) == 0
    }

    /// Diagnostic name identifying this active power level.
    #[inline]
    pub fn name(&self) -> &[u8] {
        self.name.as_bytes()
    }

    /// Sorted 0-based index of this level in [`EnergyModel::active_levels`].
    #[inline]
    pub const fn level(&self) -> u8 {
        self.level
    }
}

impl Default for ActivePowerLevel {
    #[inline]
    fn default() -> Self {
        Self {
            options: 0,
            control: ControlInterface::CpuDriver,
            control_argument: 0,
            processing_rate: ProcessingRate::from_raw(0),
            active_power_nw: 0,
            static_power_nw: 0,
            power_cost_nw_per_rate: 0,
            name: NameArray::EMPTY,
            frequency_khz: 0,
            level: 0,
        }
    }
}

/// Kernel representation of a processor idle state (`WFI`, core retention/power-down, cluster
/// retention/power-down, or system idle).
#[derive(Copy, Clone, Debug)]
pub struct IdlePowerState {
    /// Steady-state idle power model (`ClockGated` vs. `PowerGated`).
    power_model: IdlePowerModel,
    /// Control interface used to enter this idle state.
    control: ControlInterface,
    /// Argument provided to the control interface (e.g. PSCI `power_state` parameter).
    control_argument: u64,
    /// Worst-case latency in nanoseconds to enter this idle state.
    entry_latency_ns: zx_duration_mono_t,
    /// Worst-case latency in nanoseconds to exit this idle state back to execution.
    exit_latency_ns: zx_duration_mono_t,
    /// Minimum idle duration in nanoseconds required to break even on entry and exit energy.
    min_residency_ns: zx_duration_mono_t,
    /// Bitmask of CPUs coordinated by this idle state (`0` when scoped solely to the calling CPU).
    scope_cpu_mask: u64,
    /// Diagnostic name.
    name: NameArray<ZX_MAX_NAME_LEN>,
    /// Architectural flags for this idle state.
    flags: IdleStateFlags,
    /// Sorted 0-based index of this state in [`EnergyModel::idle_states`].
    state_index: u8,
}

impl IdlePowerState {
    /// Constructs an `IdlePowerState` from an [`IdlePowerStateConfig`] descriptor.
    pub fn new(state_index: u8, config: &IdlePowerStateConfig<'_>) -> Self {
        let name = NameArray::from_bytes(config.diagnostic_name.as_bytes());
        Self {
            power_model: config.power_model,
            control: config.control_interface,
            control_argument: config.control_argument,
            entry_latency_ns: config.entry_latency_ns,
            exit_latency_ns: config.exit_latency_ns,
            min_residency_ns: config.min_residency_ns,
            scope_cpu_mask: config.scope_cpu_mask,
            name,
            flags: config.flags,
            state_index,
        }
    }

    /// Steady-state idle power model of this idle state.
    #[inline]
    pub const fn power_model(&self) -> IdlePowerModel {
        self.power_model
    }

    /// Worst-case latency in nanoseconds to enter this idle state.
    #[inline]
    pub const fn entry_latency_ns(&self) -> zx_duration_mono_t {
        self.entry_latency_ns
    }

    /// Worst-case latency in nanoseconds to exit this idle state back to execution.
    #[inline]
    pub const fn exit_latency_ns(&self) -> zx_duration_mono_t {
        self.exit_latency_ns
    }

    /// Minimum idle duration in nanoseconds required to break even on entry and exit energy.
    #[inline]
    pub const fn min_residency_ns(&self) -> zx_duration_mono_t {
        self.min_residency_ns
    }

    /// Bitmask of CPUs coordinated by this idle state (`0` when scoped solely to the calling CPU).
    #[inline]
    pub const fn scope_cpu_mask(&self) -> u64 {
        self.scope_cpu_mask
    }

    /// Architectural flags for this idle state.
    #[cfg(test)]
    #[inline]
    const fn flags(&self) -> IdleStateFlags {
        self.flags
    }

    /// Returns true if the per-CPU architectural timer stops while in this idle state.
    #[inline]
    pub const fn local_timer_stops(&self) -> bool {
        self.flags.contains(IdleStateFlags::LOCAL_TIMER_STOPS)
    }

    /// ID of the interface handling entry into this idle state.
    #[inline]
    pub const fn control(&self) -> ControlInterface {
        self.control
    }

    /// Argument interpreted by the control interface to enter this idle state.
    #[inline]
    pub const fn control_argument(&self) -> u64 {
        self.control_argument
    }

    /// Diagnostic name identifying this idle state.
    #[inline]
    pub fn name(&self) -> &[u8] {
        self.name.as_bytes()
    }

    /// Sorted 0-based index of this state in [`EnergyModel::idle_states`].
    #[inline]
    pub const fn state_index(&self) -> u8 {
        self.state_index
    }

    /// Minimum expected sleep duration (in nanoseconds) required to enter this idle state: at
    /// least [`Self::min_residency_ns`] and strictly greater than
    /// `entry_latency_ns + exit_latency_ns`. Returns `None` if `entry_latency_ns +
    /// exit_latency_ns + 1` overflows `zx_duration_mono_t`.
    #[inline]
    pub const fn min_effective_sleep_ns(&self) -> Option<zx_duration_mono_t> {
        let Some(transition_ns) = self.entry_latency_ns.checked_add(self.exit_latency_ns) else {
            return None;
        };
        let Some(transition_plus_one) = transition_ns.checked_add(1) else {
            return None;
        };
        if self.min_residency_ns >= transition_plus_one {
            Some(self.min_residency_ns)
        } else {
            Some(transition_plus_one)
        }
    }
}

impl Default for IdlePowerState {
    #[inline]
    fn default() -> Self {
        Self {
            power_model: IdlePowerModel::ClockGated,
            control: ControlInterface::ArmWfi,
            control_argument: 0,
            entry_latency_ns: 0,
            exit_latency_ns: 0,
            min_residency_ns: 0,
            scope_cpu_mask: 0,
            name: NameArray::EMPTY,
            flags: IdleStateFlags::empty(),
            state_index: 0,
        }
    }
}

/// Represents an entry in an active-to-active transition matrix, where the position in the matrix
/// denotes the source and target [`ActivePowerLevel`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct PowerLevelTransition {
    /// Time required for the transition to take effect. In some cases it may mean for the actual
    /// voltage to stabilize.
    latency: zx_duration_mono_t,
    /// Amount of energy consumed to perform the transition.
    energy_cost_nj: u64,
}

impl PowerLevelTransition {
    /// Returns an invalid transition.
    #[inline]
    pub const fn invalid() -> Self {
        Self { latency: ZX_TIME_INFINITE, energy_cost_nj: u64::MAX }
    }

    /// Returns a zero-cost transition.
    #[inline]
    pub const fn zero() -> Self {
        Self { latency: 0, energy_cost_nj: 0 }
    }

    /// Constructs a `PowerLevelTransition` from a `ProcessorPowerLevelTransition`.
    #[inline]
    pub const fn new(transition: &ProcessorPowerLevelTransition) -> Self {
        Self { latency: transition.latency, energy_cost_nj: transition.energy_nj }
    }

    /// Latency for transitioning from a given active level to another.
    #[inline]
    pub const fn latency(&self) -> zx_duration_mono_t {
        self.latency
    }

    /// Energy cost in nanojoules (nJ) for transitioning from a given active level to another.
    #[inline]
    pub const fn energy_cost_nj(&self) -> u64 {
        self.energy_cost_nj
    }

    /// Whether the transition is valid or not.
    #[inline]
    pub const fn is_valid(&self) -> bool {
        let invalid = Self::invalid();
        self.latency != invalid.latency && self.energy_cost_nj != invalid.energy_cost_nj
    }
}

impl Default for PowerLevelTransition {
    #[inline]
    fn default() -> Self {
        Self::invalid()
    }
}

/// Square matrix view over an [`EnergyModel`]'s active-to-active [`PowerLevelTransition`] table.
#[derive(Copy, Clone, Debug)]
pub struct TransitionMatrix<'a> {
    /// Slice of active transitions flattened in row-major order.
    transitions: &'a [PowerLevelTransition],
    /// Number of rows (and columns) in the square matrix.
    num_rows: usize,
}

impl<'a> TransitionMatrix<'a> {
    /// Creates a `TransitionMatrix` over `transitions` with `num_rows` active levels.
    #[inline]
    fn new(transitions: &'a [PowerLevelTransition], num_rows: usize) -> Self {
        debug_assert!(transitions.len() == num_rows * num_rows);
        Self { transitions, num_rows }
    }

    /// Returns the number of rows (and columns) in the matrix.
    #[cfg(test)]
    #[inline]
    const fn num_rows(&self) -> usize {
        self.num_rows
    }

    /// Returns row `index` without an `Option` wrapper (`index < self.num_rows`).
    #[inline]
    const fn row(&self, index: usize) -> &'a [PowerLevelTransition] {
        assert!(index < self.num_rows);
        let start = index * self.num_rows;
        let (_, rest) = self.transitions.split_at(start);
        let (row, _) = rest.split_at(self.num_rows);
        row
    }

    /// Returns the transition row for active level `index`, or `None` if `index >= self.num_rows`.
    #[inline]
    pub const fn get(&self, index: usize) -> Option<&'a [PowerLevelTransition]> {
        if index < self.num_rows { Some(self.row(index)) } else { None }
    }
}

impl<'a> ops::Index<usize> for TransitionMatrix<'a> {
    type Output = [PowerLevelTransition];

    #[inline]
    fn index(&self, index: usize) -> &Self::Output {
        self.row(index)
    }
}

/// `EnergyModel` describes the orthogonal active OPPs (`ActivePowerLevel`) and idle states
/// (`IdlePowerState`) a processor power domain may enter, along with active-to-active transition
/// costs.
///
/// An energy model is immutable once initialized. Updating the active energy model requires
/// replacing it with a new instance on a newly registered [`PowerDomain`].
// `#[repr(C)]` keeps hot `active_levels` at offset 0 (sharing CL0 inside `PowerDomain`) and
// cold `max_processing_rate_scale` at the tail.
#[repr(C)]
pub struct EnergyModel {
    /// Active OPPs sorted by ascending `(processing_rate, active_power_nw)`.
    active_levels: Vector<ActivePowerLevel>,
    /// Idle states sorted shallowest to deepest (baseline `ClockGated` architectural `WFI` at
    /// index `0` whenever non-empty, then other `ClockGated` states, then `PowerGated`, ordered by
    /// ascending `(min_residency_ns, exit_latency_ns, entry_latency_ns, control,
    /// control_argument)`).
    idle_states: Vector<IdlePowerState>,
    /// Flattened `active_levels.len()^2` matrix of active-to-active transition costs.
    active_transitions: Vector<PowerLevelTransition>,
    /// Active level indices sorted by `(control, control_argument)`.
    active_control_lookup: Vector<usize>,
    /// Scale used to normalize raw integer processing rates.
    max_processing_rate_scale: u64,
}

impl EnergyModel {
    /// Creates an empty default `EnergyModel`.
    #[inline]
    pub fn new() -> Self {
        Self {
            active_levels: Vector::new(),
            idle_states: Vector::new(),
            active_transitions: Vector::new(),
            active_control_lookup: Vector::new(),
            max_processing_rate_scale: 1,
        }
    }

    /// Creates an [`EnergyModel`] from the active levels, idle states, and active transitions in a
    /// [`PowerDomainConfig`].
    ///
    /// Returns `Err(Status::INVALID_ARGS)` if `active_levels` is empty or exceeds 256 entries, if
    /// any active level has a zero processing rate, if `idle_states` exceeds 256 entries, if any
    /// idle state has negative latencies/residency or unknown flags, if a non-empty `idle_states`
    /// table does not include a baseline `ClockGated` architectural `WFI` (`ArmWfi` or `RiscvWfi`)
    /// entry to place at index `0`, or if `active_transitions` has out-of-range indices.
    pub fn create_from_config(
        config: &PowerDomainConfig<'_>,
        mut max_processing_rate: u64,
    ) -> Result<Self, Status> {
        let active_descs = config.active_levels;
        let idle_descs = config.idle_states;
        let transitions = config.active_transitions;

        if active_descs.is_empty()
            || active_descs.len() > (u8::MAX as usize) + 1
            || idle_descs.len() > (u8::MAX as usize) + 1
        {
            return Err(Status::INVALID_ARGS);
        }

        let mut local_max_rate = 0u64;
        for level in active_descs {
            if level.processing_rate == 0 {
                return Err(Status::INVALID_ARGS);
            }
            local_max_rate = local_max_rate.max(level.processing_rate);
        }

        if transitions.len() > active_descs.len() * active_descs.len() {
            return Err(Status::INVALID_ARGS);
        }

        for transition in transitions {
            if (transition.from as usize) >= active_descs.len()
                || (transition.to as usize) >= active_descs.len()
            {
                return Err(Status::INVALID_ARGS);
            }
        }

        let mut idle_states = Vector::new();
        if !idle_descs.is_empty() {
            idle_states.reserve(idle_descs.len()).map_err(|_| Status::NO_MEMORY)?;
            for (i, state_desc) in idle_descs.iter().enumerate() {
                if state_desc.entry_latency_ns < 0
                    || state_desc.exit_latency_ns < 0
                    || state_desc.min_residency_ns < 0
                    || IdleStateFlags::from_bits(state_desc.flags.bits()).is_none()
                {
                    return Err(Status::INVALID_ARGS);
                }
                let res = idle_states.push_back(IdlePowerState::new(i as u8, state_desc));
                assert!(res.is_ok());
            }

            let is_baseline_wfi = |s: &IdlePowerState| {
                matches!(s.power_model(), IdlePowerModel::ClockGated)
                    && matches!(s.control(), ControlInterface::ArmWfi | ControlInterface::RiscvWfi)
            };

            // Order idle states from shallowest (baseline `ClockGated` `WFI`, then any deeper
            // `ClockGated` retention states, then `PowerGated` states with ascending residency and
            // wake/entry latencies), breaking ties by `(control, control_argument)` so
            // `state_index` ordering is deterministic.
            idle_states.sort_unstable_by(|a, b| {
                let key = |s: &IdlePowerState| {
                    (
                        !is_baseline_wfi(s),
                        matches!(s.power_model(), IdlePowerModel::PowerGated { .. }),
                        s.min_residency_ns(),
                        s.exit_latency_ns(),
                        s.entry_latency_ns(),
                        s.control() as u64,
                        s.control_argument(),
                        s.state_index(),
                    )
                };
                key(a).cmp(&key(b))
            });

            // Non-empty idle-state tables must include a leading baseline architectural `WFI`
            // (`ClockGated` + `ArmWfi`/`RiscvWfi`) at index `0` because `CpuIdleState::Idle(0)`
            // and the idle governor reserve index `0` for shallow architectural idle.
            if !is_baseline_wfi(&idle_states[0]) {
                return Err(Status::INVALID_ARGS);
            }

            for (sorted_idx, idle_state) in idle_states.iter_mut().enumerate() {
                idle_state.state_index = sorted_idx as u8;
            }
        }

        if max_processing_rate == 0 {
            max_processing_rate = local_max_rate;
        }

        let mut active_levels = Vector::new();
        active_levels.reserve(active_descs.len()).map_err(|_| Status::NO_MEMORY)?;

        let mut active_control_lookup = Vector::new();
        active_control_lookup.reserve(active_descs.len()).map_err(|_| Status::NO_MEMORY)?;

        let mut active_transitions = Vector::new();
        let default_transition = if transitions.is_empty() {
            PowerLevelTransition::zero()
        } else {
            PowerLevelTransition::invalid()
        };
        active_transitions
            .resize(active_descs.len() * active_descs.len(), default_transition)
            .map_err(|_| Status::NO_MEMORY)?;

        for (i, level_desc) in active_descs.iter().enumerate() {
            let res = active_levels.push_back(ActivePowerLevel::new(
                i as u8,
                level_desc,
                max_processing_rate,
            ));
            assert!(res.is_ok());
            let res = active_control_lookup.push_back(i);
            assert!(res.is_ok());
        }

        // Sort active OPPs by `(processing_rate, active_power_nw, input_index)` without requiring
        // `static_power_nw` itself to be monotonic across adjacent low-voltage OPPs.
        active_levels.sort_unstable_by(|a, b| {
            (a.processing_rate(), a.active_power_nw(), a.level()).cmp(&(
                b.processing_rate(),
                b.active_power_nw(),
                b.level(),
            ))
        });

        // Map each original active index (temporarily held in `level`) to its sorted index, remap
        // the active transition matrix, and then update `level` to hold the sorted 0-based index.
        for sorted_idx in 0..active_levels.len() {
            active_control_lookup[active_levels[sorted_idx].level() as usize] = sorted_idx;
        }

        for transition in transitions {
            let i = active_control_lookup[transition.from as usize];
            let j = active_control_lookup[transition.to as usize];
            assert!(active_levels[i].level() == transition.from);
            assert!(active_levels[j].level() == transition.to);
            let offset = (i * active_levels.len()) + j;
            active_transitions[offset] = PowerLevelTransition::new(transition);
        }

        for (sorted_idx, active_level) in active_levels.iter_mut().enumerate() {
            active_level.level = sorted_idx as u8;
        }

        for (i, slot) in active_control_lookup.iter_mut().enumerate() {
            *slot = i;
        }
        active_control_lookup.sort_unstable_by(|&a, &b| {
            (active_levels[a].control() as u64, active_levels[a].control_argument())
                .cmp(&(active_levels[b].control() as u64, active_levels[b].control_argument()))
        });

        Ok(Self {
            active_levels,
            idle_states,
            active_transitions,
            active_control_lookup,
            max_processing_rate_scale: max_processing_rate,
        })
    }

    /// Creates a synthetic `EnergyModel` with `idle_states` idle states (shallowest `ClockGated`
    /// WFI followed by `PowerGated` PSCI states) and `active_levels` `CpuDriver` operating points
    /// (`control_argument == index`, `active_power_nw == (index + 1) * 100`,
    /// `static_power_nw == (index + 1) * 10`).
    #[cfg(any(test, ktest))]
    pub fn create_for_test(idle_states: usize, active_levels: usize) -> Self {
        assert!(active_levels > 0 && active_levels <= (u8::MAX as usize) + 1);
        assert!(idle_states <= (u8::MAX as usize) + 1);

        let mut active_configs = Vector::new();
        active_configs.reserve(active_levels).expect("failed to reserve test active level configs");
        for i in 0..active_levels {
            let step = (i + 1) as u64;
            let res = active_configs.push_back(ActivePowerLevelConfig {
                options: 0,
                processing_rate: step * 10,
                frequency_khz: (step as u32) * 100_000,
                active_power_nw: step * 100,
                static_power_nw: step * 10,
                control_interface: ControlInterface::CpuDriver,
                control_argument: i as u64,
                diagnostic_name: "opp",
            });
            assert!(res.is_ok());
        }

        let mut idle_configs = Vector::new();
        if idle_states > 0 {
            idle_configs.reserve(idle_states).expect("failed to reserve test idle state configs");
            for i in 0..idle_states {
                let cfg = if i == 0 {
                    IdlePowerStateConfig {
                        diagnostic_name: "idle",
                        ..IdlePowerStateConfig::ARM_WFI
                    }
                } else {
                    IdlePowerStateConfig {
                        power_model: IdlePowerModel::PowerGated { residual_power_nw: 0 },
                        entry_latency_ns: (i as i64) * 1_000,
                        exit_latency_ns: (i as i64) * 2_000,
                        min_residency_ns: (i as i64) * 10_000,
                        scope_cpu_mask: 0,
                        flags: IdleStateFlags::LOCAL_TIMER_STOPS,
                        control_interface: ControlInterface::ArmPsci,
                        control_argument: i as u64,
                        diagnostic_name: "idle",
                    }
                };
                let res = idle_configs.push_back(cfg);
                assert!(res.is_ok());
            }
        }

        let domain_config = PowerDomainConfig {
            domain_id: 0,
            cpu_mask: 1,
            active_levels: &active_configs,
            idle_states: &idle_configs,
            active_transitions: &[],
        };
        Self::create_from_config(&domain_config, 0).expect("failed to create test EnergyModel")
    }

    /// Scale used to normalize raw integer rates into fixed-point `ProcessingRate`.
    #[inline]
    pub const fn max_processing_rate_scale(&self) -> u64 {
        self.max_processing_rate_scale
    }

    /// Normalizes `processing_rate` using `max_processing_rate_scale`.
    #[inline]
    pub fn to_processing_rate(&self, processing_rate: u64) -> ProcessingRate {
        ActivePowerLevel::to_processing_rate(processing_rate, self.max_processing_rate_scale)
    }

    /// Converts `processing_rate` back to a raw integer rate using `max_processing_rate_scale`.
    #[inline]
    pub fn from_processing_rate(&self, processing_rate: ProcessingRate) -> u64 {
        ActivePowerLevel::from_processing_rate(processing_rate, self.max_processing_rate_scale)
    }

    /// Active OPPs sorted by ascending `(processing_rate, active_power_nw)`.
    #[inline]
    pub fn active_levels(&self) -> &[ActivePowerLevel] {
        &self.active_levels
    }

    /// Idle states sorted shallowest to deepest (baseline `ClockGated` architectural `WFI` at
    /// index `0` whenever non-empty, then other `ClockGated` states, then `PowerGated`, ordered by
    /// ascending `(min_residency_ns, exit_latency_ns, entry_latency_ns, control,
    /// control_argument)`).
    #[inline]
    pub fn idle_states(&self) -> &[IdlePowerState] {
        &self.idle_states
    }

    /// Returns the processing rate of the fastest active power level.
    #[inline]
    pub fn max_processing_rate(&self) -> ProcessingRate {
        self.active_levels
            .last()
            .map_or(ProcessingRate::from_raw(0), ActivePowerLevel::processing_rate)
    }

    /// Returns the `active_levels.len() x active_levels.len()` transition matrix.
    #[inline]
    pub fn transitions(&self) -> TransitionMatrix<'_> {
        TransitionMatrix::new(&self.active_transitions, self.active_levels.len())
    }

    /// Looks up the 0-based active power level index matching `(interface_id, control_argument)`.
    pub fn find_active_power_level(
        &self,
        interface_id: ControlInterface,
        control_argument: u64,
    ) -> Option<u8> {
        let idx = self.active_control_lookup.partition_point(|&i| {
            let a = &self.active_levels[i];
            (a.control() as u64, a.control_argument()) < (interface_id as u64, control_argument)
        });
        if let Some(&level_idx) = self.active_control_lookup.get(idx) {
            let level = &self.active_levels[level_idx];
            if level.control() == interface_id && level.control_argument() == control_argument {
                return Some(level_idx as u8);
            }
        }
        None
    }

    /// Returns the lowest active power level whose processing rate is greater than or equal to
    /// `processing_rate`, clamping rates above [`Self::max_processing_rate`] to the fastest active
    /// level.
    pub fn find_active_power_level_for_rate(
        &self,
        mut processing_rate: ProcessingRate,
    ) -> Option<&ActivePowerLevel> {
        processing_rate = processing_rate.min(self.max_processing_rate());
        let levels = self.active_levels();
        let idx =
            levels.partition_point(|power_level| power_level.processing_rate() < processing_rate);
        levels.get(idx)
    }

    /// Returns the steady-state power consumption in nanowatts while residing in
    /// `idle_states[idle_state_index]` with the domain rail at `active_level_index`.
    ///
    /// - For [`IdlePowerModel::ClockGated`], returns `active_levels[active_idx].static_power_nw()`
    ///   (or `0` if `active_level_index` is `None` or out of bounds).
    /// - For [`IdlePowerModel::PowerGated`], returns `residual_power_nw` independent of
    ///   `active_level_index`.
    #[inline]
    pub fn idle_power_nw(&self, idle_state_index: usize, active_level_index: Option<usize>) -> u64 {
        let Some(idle_state) = self.idle_states.get(idle_state_index) else {
            return 0;
        };
        match idle_state.power_model() {
            IdlePowerModel::ClockGated => active_level_index
                .and_then(|idx| self.active_levels.get(idx))
                .map_or(0, ActivePowerLevel::static_power_nw),
            IdlePowerModel::PowerGated { residual_power_nw } => residual_power_nw,
        }
    }
}

impl Default for EnergyModel {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

/// PowerDomain establishes the relationship between a set of CPUs, the energy model that
/// describes their characteristics, and the power level controller responsible for changing
/// the active power levels for the set of CPUs.
///
/// Instances of PowerDomain are safe for concurrent use.
#[repr(C)]
pub struct PowerDomain {
    /// Aligns each `PowerDomain` element in a contiguous `&[PowerDomain]` slice to
    /// `MAX_CACHE_LINE` so the mutable atomic tail of `domains[i]` cannot false-share a cache
    /// line with the read-mostly header of `domains[i + 1]`.
    #[cfg(not(feature = "userspace"))]
    _align: CpuAlignMarker,
    /// ID representing the relationship between a set of CPUs and a power model.
    id: u32,
    /// Set of CPUs associated with `energy_model`.
    cpus: u64,
    /// Handler for transitions where the target level's control interface is not kernel handled.
    controller: PowerLevelControllerHandle,
    /// Model describing the behavior of the power domain.
    energy_model: EnergyModel,
    /// Isolates cross-CPU mutable atomics onto their own `MAX_CACHE_LINE`-aligned cache line.
    #[cfg(not(feature = "userspace"))]
    _align_atomics: CpuAlignMarker,
    /// Total normalized utilization of the set of processors associated with this power domain.
    ///
    /// Although this value is exposed publicly with the [`Utilization`] type, it needs to be
    /// atomically updated via `fetch_add`, which is only supported for fundamental types.
    total_normalized_utilization: AtomicI64,
    /// Packed down-scale hysteresis state: `DOWN_HOLD_NONE` (`0`) when no hold is active;
    /// otherwise the upper 58 bits hold the monotonic deadline rounded up to a 64 ns boundary and
    /// the lower 6 bits hold the logical CPU (`0..64`) responsible for arming its preemption timer
    /// to re-evaluate the domain when the deadline expires.
    ///
    /// Packing deadline and owner into a single atomic word eliminates cross-CPU stale-owner races
    /// between arming, clearing, expiring, and offline-owner handoff.
    down_hold: AtomicU64,
}

#[cfg(not(feature = "userspace"))]
zr::static_assert!(core::mem::align_of::<PowerDomain>() == MAX_CACHE_LINE);
#[cfg(not(feature = "userspace"))]
zr::static_assert!(
    core::mem::offset_of!(PowerDomain, total_normalized_utilization).is_multiple_of(MAX_CACHE_LINE)
);
#[cfg(not(feature = "userspace"))]
zr::static_assert!(core::mem::size_of::<PowerDomain>().is_multiple_of(MAX_CACHE_LINE));

impl PowerDomain {
    /// Creates a `PowerDomain` with the given `id`, `cpus`, `energy_model`, and `controller`.
    #[inline]
    pub fn create(
        id: u32,
        cpus: u64,
        energy_model: EnergyModel,
        controller: PowerLevelControllerHandle,
    ) -> Result<Self, Status> {
        #[cfg(not(feature = "userspace"))]
        if cpus > u64::from(cpu_mask_t::MAX) {
            return Err(Status::INVALID_ARGS);
        }
        Ok(Self {
            #[cfg(not(feature = "userspace"))]
            _align: CpuAlignMarker,
            id,
            cpus,
            controller,
            energy_model,
            #[cfg(not(feature = "userspace"))]
            _align_atomics: CpuAlignMarker,
            total_normalized_utilization: AtomicI64::new(0),
            down_hold: AtomicU64::new(DOWN_HOLD_NONE),
        })
    }

    /// Creates a new `PowerDomain` with a test power level controller.
    #[cfg(any(all(test, feature = "userspace"), all(ktest, not(feature = "userspace"))))]
    #[inline]
    pub fn create_for_test(
        domain_id: u32,
        cpu_mask: u64,
        model: EnergyModel,
    ) -> Result<Self, Status> {
        let handle = PowerLevelControllerHandle::from_test(TestPowerLevelController::new());
        Self::create(domain_id, cpu_mask, model, handle)
    }

    /// ID representing the relationship between a set of CPUs and a power model.
    #[inline]
    pub const fn id(&self) -> u32 {
        self.id
    }

    /// Set of CPUs associated with `model()`.
    #[inline]
    pub const fn cpus(&self) -> u64 {
        self.cpus
    }

    /// Model describing the behavior of the power domain.
    #[inline]
    pub const fn model(&self) -> &EnergyModel {
        &self.energy_model
    }

    /// The total normalized utilization of the set of processors associated with this power domain.
    ///
    /// Uses relaxed semantics, since the value does not need to synchronize with other memory
    /// accesses and inaccuracy is acceptable.
    #[inline]
    pub fn total_normalized_utilization(&self) -> Utilization {
        // Relaxed suffices: the value does not need to synchronize with other memory accesses and
        // inaccuracy is acceptable.
        Utilization::from_raw(self.total_normalized_utilization.load(Ordering::Relaxed))
    }

    /// Handler for transitions where the target level's control interface is not kernel handled.
    #[inline]
    pub const fn controller(&self) -> &PowerLevelControllerHandle {
        &self.controller
    }

    /// Returns a reference to the atomic `total_normalized_utilization` counter of `self`.
    ///
    /// Callers may use `Ordering::Relaxed` for loads and read-modify-write operations (`fetch_add`
    /// and `fetch_sub`) because the domain utilization sum is a standalone heuristic metric that
    /// does not synchronize other memory accesses.
    #[inline]
    pub(super) const fn total_normalized_utilization_atomic(&self) -> &AtomicI64 {
        &self.total_normalized_utilization
    }

    /// Cancels any active down-scale hysteresis hold on this domain.
    #[inline]
    pub fn clear_down_hold(&self) {
        // Acquire pairs with Release/AcqRel updates to `down_hold`. Using `compare_exchange` on
        // the exact observed word prevents a delayed clear from wiping a fresh hold armed by a
        // peer between the load and the clear.
        let observed = self.down_hold.load(Ordering::Acquire);
        if observed != DOWN_HOLD_NONE {
            core::hint::cold_path();
            let _ = self.down_hold.compare_exchange(
                observed,
                DOWN_HOLD_NONE,
                Ordering::AcqRel,
                Ordering::Relaxed,
            );
        }
    }

    /// Returns `true` if a down-scale hysteresis hold is currently active and owned by `cpu`.
    #[inline]
    pub fn is_down_hold_owner(&self, cpu: u32) -> bool {
        // Acquire pairs with Release/AcqRel updates to `down_hold`.
        let state = self.down_hold.load(Ordering::Acquire);
        state != DOWN_HOLD_NONE && unpack_down_hold(state).1 == cpu
    }

    /// Evaluates or arms the per-domain down-scale hysteresis hold at `now_ns`.
    ///
    /// When `hysteresis_ns <= 0` (or `this_cpu >= 64`), returns [`DownscaleHysteresis::Proceed`]
    /// immediately. Otherwise, the first call after demand drops atomically establishes a hold
    /// expiring at `now_ns + hysteresis_ns` (rounded up to a 64 ns boundary) owned by `this_cpu`.
    /// Subsequent calls before the deadline return [`DownscaleHysteresis::Defer`], requesting a
    /// preemption timer only on the owning CPU (or atomically transferring ownership if the
    /// previous owner is no longer in `active_cpu_mask`). Once `now_ns` reaches the deadline, one
    /// caller consumes the hold and receives [`DownscaleHysteresis::Proceed`].
    pub fn check_or_arm_down_hold(
        &self,
        now_ns: zx_instant_mono_t,
        hysteresis_ns: zx_duration_mono_t,
        this_cpu: u32,
        active_cpu_mask: u64,
    ) -> DownscaleHysteresis {
        if hysteresis_ns <= 0 || this_cpu >= u64::BITS {
            return DownscaleHysteresis::Proceed;
        }

        // Acquire pairs with Release/AcqRel updates to `down_hold`.
        let mut state = self.down_hold.load(Ordering::Acquire);
        loop {
            if state == DOWN_HOLD_NONE {
                if now_ns >= DOWN_HOLD_MAX_DEADLINE_NS {
                    return DownscaleHysteresis::Proceed;
                }
                let new_deadline = now_ns.saturating_add(hysteresis_ns);
                let packed = pack_down_hold(new_deadline, this_cpu);
                let (quantized_deadline, _) = unpack_down_hold(packed);
                // AcqRel publishes both the quantized deadline and `this_cpu` ownership atomically
                // and synchronizes with prior Release clears; Acquire on failure observes the
                // competing hold state.
                match self.down_hold.compare_exchange(
                    DOWN_HOLD_NONE,
                    packed,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => {
                        return DownscaleHysteresis::Defer {
                            deadline_ns: quantized_deadline,
                            arm_timer: true,
                        };
                    }
                    Err(observed) => {
                        state = observed;
                        continue;
                    }
                }
            }

            let (deadline, owner) = unpack_down_hold(state);
            if now_ns >= deadline {
                // AcqRel consumes the expired hold so at most one racing CPU down-scales; Acquire
                // on failure observes the competing state.
                match self.down_hold.compare_exchange(
                    state,
                    DOWN_HOLD_NONE,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => return DownscaleHysteresis::Proceed,
                    Err(DOWN_HOLD_NONE) => return DownscaleHysteresis::Skip,
                    Err(observed) => {
                        state = observed;
                        continue;
                    }
                }
            }

            // Hold is active (`now_ns < deadline`). Arm our preemption timer if we already own
            // the hold wakeup, or atomically claim ownership if the previous owner is no longer
            // active.
            if owner == this_cpu {
                return DownscaleHysteresis::Defer { deadline_ns: deadline, arm_timer: true };
            }
            let owner_active = (active_cpu_mask & (1u64 << owner)) != 0;
            if !owner_active {
                let claimed = pack_down_hold(deadline, this_cpu);
                // AcqRel transfers ownership only if the exact same `(deadline, owner)` hold is
                // still active; Acquire on failure re-evaluates against the competing state.
                match self.down_hold.compare_exchange(
                    state,
                    claimed,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => {
                        return DownscaleHysteresis::Defer {
                            deadline_ns: deadline,
                            arm_timer: true,
                        };
                    }
                    Err(observed) => {
                        state = observed;
                        continue;
                    }
                }
            }
            return DownscaleHysteresis::Defer { deadline_ns: deadline, arm_timer: false };
        }
    }

    /// Returns the currently armed down-scale hold deadline, if any (for testing).
    #[cfg(any(test, ktest))]
    #[inline]
    pub fn down_hold_deadline_ns_for_testing(&self) -> Option<zx_instant_mono_t> {
        // Acquire pairs with Release/AcqRel writes to `down_hold`.
        let state = self.down_hold.load(Ordering::Acquire);
        (state != DOWN_HOLD_NONE).then(|| unpack_down_hold(state).0)
    }
}

/// Maintains the immutable set of processor power domains registered in the system.
///
/// In production the kernel publishes a single `'static` `PowerDomainSet` at most once during boot
/// via [`register_domains`], allowing all CPUs to inspect energy models and idle state tables
/// lock-free via [`power_domain_set`] without reference counting or per-CPU copies.
#[derive(Default)]
pub struct PowerDomainSet {
    /// Contiguous slice of owned power domains in the set (`None` when empty).
    domains: Option<Box<[PowerDomain]>>,
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<PowerDomain>();
    assert_send_sync::<PowerDomainSet>();
};

impl PowerDomainSet {
    /// Maximum number of power domains supported in a [`PowerDomainSet`].
    pub const MAX_POWER_DOMAINS: usize = MAX_POWER_DOMAINS;

    /// Creates an empty `PowerDomainSet`.
    #[inline]
    pub const fn new() -> Self {
        Self { domains: None }
    }

    /// Returns the slice of power domains contained in this set.
    #[inline]
    pub fn as_slice(&self) -> &[PowerDomain] {
        self.domains.as_deref().unwrap_or(&[])
    }

    /// Creates a `PowerDomainSet` from a mutable slice of optional owned [`PowerDomain`] entries.
    ///
    /// Validates that `domains.len() <= MAX_POWER_DOMAINS`, all entries are `Some`, each domain
    /// has a non-zero CPU mask, and no two domains share a domain ID or have intersecting CPU
    /// masks.
    pub fn create(domains: &mut [Option<PowerDomain>]) -> Result<Self, Status> {
        if domains.is_empty() {
            return Ok(Self::new());
        }
        if domains.len() > MAX_POWER_DOMAINS {
            return Err(Status::OUT_OF_RANGE);
        }

        for (i, domain) in domains.iter().enumerate() {
            let Some(domain) = domain.as_ref().filter(|d| d.cpus() != 0) else {
                return Err(Status::INVALID_ARGS);
            };
            for prev in domains[..i].iter().flatten() {
                if prev.id() == domain.id() || (prev.cpus() & domain.cpus()) != 0 {
                    return Err(Status::INVALID_ARGS);
                }
            }
        }

        let boxed = Box::<[PowerDomain]>::try_from_fn(domains.len(), |i| {
            domains[i].take().ok_or(Status::INVALID_ARGS)
        })?;
        Ok(Self { domains: Some(boxed) })
    }

    /// Creates a `PowerDomainSet` from a slice of domain configurations.
    ///
    /// Validates domain configs (including requiring any non-empty `idle_states` table to contain
    /// a baseline `ClockGated` `ArmWfi`/`RiscvWfi` entry for index `0`), determines system-wide
    /// peak rate normalization, creates an `EnergyModel` for each domain, binds to the
    /// corresponding `PDevPowerLevelController`, and constructs the `PowerDomain` instances.
    #[cfg(not(feature = "userspace"))]
    pub fn create_from_configs(domain_configs: &[PowerDomainConfig<'_>]) -> Result<Self, Status> {
        if domain_configs.is_empty() {
            return Ok(Self::new());
        }
        if domain_configs.len() > MAX_POWER_DOMAINS {
            return Err(Status::OUT_OF_RANGE);
        }

        // Validate configs against initialized CPUs and find system-wide max processing rate.
        zr::static_assert!(SMP_MAX_CPUS <= cpu_mask_t::BITS as usize);
        let processor_count = PerCpu::processor_count().min(SMP_MAX_CPUS);
        let max_cpu_mask =
            if processor_count >= 64 { u64::MAX } else { (1u64 << processor_count) - 1 };
        let mut max_system_processing_rate = 0u64;
        for config in domain_configs {
            if config.cpu_mask == 0 || config.cpu_mask > max_cpu_mask {
                return Err(Status::INVALID_ARGS);
            }
            for level in config.active_levels {
                max_system_processing_rate = max_system_processing_rate.max(level.processing_rate);
            }
        }

        let mut domain_array: [Option<PowerDomain>; MAX_POWER_DOMAINS] =
            [const { None }; MAX_POWER_DOMAINS];

        for (i, config) in domain_configs.iter().enumerate() {
            let energy_model =
                match EnergyModel::create_from_config(config, max_system_processing_rate) {
                    Ok(model) => model,
                    Err(status) => {
                        dprintf!(
                            CRITICAL,
                            "POWER: Failed to create energy model for domain {}: {}\n",
                            config.domain_id,
                            status.into_raw()
                        );
                        return Err(status);
                    }
                };

            let controller = match PDevPowerLevelController::get(config.domain_id) {
                Ok(controller) => controller,
                Err(err) => {
                    dprintf!(
                        CRITICAL,
                        "POWER: Failed to get PDevPowerLevelController for domain {}: {}\n",
                        config.domain_id,
                        err.into_raw()
                    );
                    return Err(err);
                }
            };

            let domain = PowerDomain::create(
                config.domain_id,
                config.cpu_mask,
                energy_model,
                PowerLevelControllerHandle::from_pdev(controller),
            )?;

            domain_array[i] = Some(domain);
        }

        Self::create(&mut domain_array[..domain_configs.len()])
    }

    /// Creates a `PowerDomainSet` with the given `PowerDomain` as its only entry for testing.
    #[cfg(any(test, ktest))]
    #[inline]
    pub fn create_for_test(domain: PowerDomain) -> Result<Self, Status> {
        Self::create(&mut [Some(domain)])
    }

    /// Returns a borrowed reference to the power domain with the given id, or `None` if there
    /// isn't one.
    #[inline]
    pub fn find_by_domain_id(&self, domain_id: u32) -> Option<&PowerDomain> {
        self.as_slice().iter().find(|domain| domain.id() == domain_id)
    }

    /// Returns a borrowed reference to the power domain for the given CPU id, or `None` if there
    /// isn't one.
    #[inline]
    pub fn find_by_cpu_num(&self, cpu_num: u32) -> Option<&PowerDomain> {
        #[cfg(not(feature = "userspace"))]
        let cpu_mask = {
            debug_assert!(cpu_num < cpu_mask_t::BITS);
            cpu_num_to_mask(cpu_num) as u64
        };
        #[cfg(feature = "userspace")]
        let cpu_mask = {
            debug_assert!(cpu_num < u64::BITS);
            1u64.checked_shl(cpu_num).unwrap_or(0)
        };
        self.as_slice().iter().find(|domain| (domain.cpus() & cpu_mask) != 0)
    }

    /// Looks up the power cost for the given CPU operating at the given processing rate.
    #[inline]
    pub fn lookup_power_cost(&self, cpu_num: u32, processing_rate: ProcessingRate) -> u64 {
        #[expect(clippy::collapsible_if)]
        if let Some(power_domain) = self.find_by_cpu_num(cpu_num) {
            if let Some(power_level) =
                power_domain.model().find_active_power_level_for_rate(processing_rate)
            {
                return power_level.power_cost_nw_per_rate();
            }
        }
        0
    }

    /// Looks up the total normalized utilization for the power domain containing `cpu_num`.
    #[inline]
    pub fn lookup_total_normalized_utilization(&self, cpu_num: u32) -> Utilization {
        if let Some(power_domain) = self.find_by_cpu_num(cpu_num) {
            return power_domain.total_normalized_utilization();
        }
        Utilization::from_raw(0)
    }

    /// Visits each power domain in the set with the given callable.
    #[inline]
    pub fn visit(&self, mut visitor: impl FnMut(&PowerDomain)) {
        for element in self.as_slice() {
            visitor(element);
        }
    }

    /// Dumps all power domains, active OPPs, and idle states to the kernel console.
    #[cfg(not(feature = "userspace"))]
    pub fn dump(&self) {
        self.visit(|domain| {
            kprintln!("Power domain {:u} (cpus={:#x}):", domain.id(), domain.cpus());
            kprintln!("  Active levels:");
            for (index, active_level) in domain.model().active_levels().iter().enumerate() {
                let rate =
                    ffl::String::new(active_level.processing_rate(), ffl::Mode::Dec, Some(6));
                let name = core::str::from_utf8(active_level.name()).unwrap_or("<invalid>");
                kprintln!(
                    concat!(
                        "    {:3u}. rate={:<8s} freq={:u} khz active={:10u} nw static={:10u} nw",
                        " cost={:10u} nw/rate control={:s}({:#x}) name={:s}",
                    ),
                    index,
                    rate.as_str(),
                    active_level.frequency_khz(),
                    active_level.active_power_nw(),
                    active_level.static_power_nw(),
                    active_level.power_cost_nw_per_rate(),
                    control_interface_to_string(active_level.control()),
                    active_level.control_argument(),
                    name,
                );
            }
            kprintln!("  Idle states:");
            for (index, idle_state) in domain.model().idle_states().iter().enumerate() {
                let (model_str, residual_nw) = match idle_state.power_model() {
                    IdlePowerModel::ClockGated => ("ClockGated", 0),
                    IdlePowerModel::PowerGated { residual_power_nw } => {
                        ("PowerGated", residual_power_nw)
                    }
                };
                let name = core::str::from_utf8(idle_state.name()).unwrap_or("<invalid>");
                kprintln!(
                    concat!(
                        "    {:3u}. model={:<10s} residual={:10u} nw min_res={:d} ns",
                        " entry_lat={:d} ns exit_lat={:d} ns scope={:#x}",
                        " local_timer_stops={:u} control={:s}({:#x}) name={:s}",
                    ),
                    index,
                    model_str,
                    residual_nw,
                    idle_state.min_residency_ns(),
                    idle_state.entry_latency_ns(),
                    idle_state.exit_latency_ns(),
                    idle_state.scope_cpu_mask(),
                    u8::from(idle_state.local_timer_stops()),
                    control_interface_to_string(idle_state.control()),
                    idle_state.control_argument(),
                    name,
                );
            }
        });
    }

    /// Returns the number of power domains in the set.
    #[inline]
    pub fn count(&self) -> usize {
        self.as_slice().len()
    }

    /// Returns true if the set contains no power domains.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.as_slice().is_empty()
    }
}

/// Empty fallback [`PowerDomainSet`] referenced by [`GLOBAL_POWER_DOMAIN_SET`] before boot-time
/// registration (and permanently on platforms without an energy model).
#[cfg(not(feature = "userspace"))]
static EMPTY_POWER_DOMAIN_SET: PowerDomainSet = PowerDomainSet::new();

/// Write-once global pointer to the active immortal [`PowerDomainSet`].
///
/// Initialized to [`EMPTY_POWER_DOMAIN_SET`] and transitioned at most once during boot in
/// [`register_domains`] via `compare_exchange(..., Ordering::AcqRel, Ordering::Acquire)` to a
/// leaked [`Box<PowerDomainSet>`] that is never mutated or freed.
#[cfg(not(feature = "userspace"))]
static GLOBAL_POWER_DOMAIN_SET: AtomicConstPtr<PowerDomainSet> =
    AtomicConstPtr::new(&raw const EMPTY_POWER_DOMAIN_SET);

/// Returns a lock-free shared reference to the global [`PowerDomainSet`].
///
/// Returns an empty set before boot-time domain registration or on platforms without an energy
/// model. Once registered via [`register_domains`], the returned reference remains valid for the
/// lifetime of the kernel without requiring locks or reference counting.
#[cfg(not(feature = "userspace"))]
#[inline]
pub fn power_domain_set() -> &'static PowerDomainSet {
    // Acquire pairs with the AcqRel publication in `register_domains`, ensuring all `PowerDomain`
    // and `EnergyModel` allocations are visible before being read.
    let ptr = GLOBAL_POWER_DOMAIN_SET.load(Ordering::Acquire);
    // SAFETY: `GLOBAL_POWER_DOMAIN_SET` always points either to `EMPTY_POWER_DOMAIN_SET` or to a
    // fully initialized, leaked `'static` `Box<PowerDomainSet>` that is never freed and whose
    // non-atomic fields are never mutated after publication.
    unsafe { &*ptr }
}

/// Publishes `domain_set` once into `slot`, replacing `empty`. Returns a pointer to the
/// published allocation on success, or `Err(Status::ALREADY_EXISTS)` after freeing the duplicate
/// allocation if `slot` was already populated.
#[cfg(not(feature = "userspace"))]
fn publish_power_domain_set_in(
    slot: &AtomicConstPtr<PowerDomainSet>,
    empty: *const PowerDomainSet,
    domain_set: PowerDomainSet,
) -> Result<*const PowerDomainSet, Status> {
    let boxed = Box::try_new(domain_set).map_err(|_| Status::NO_MEMORY)?;
    let raw_mut = Box::into_raw(boxed);

    if slot
        .compare_exchange(empty, raw_mut.cast_const(), Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        // SAFETY: `raw_mut` was just allocated by `Box::into_raw` and the failed CAS never
        // exposed it to any other CPU.
        drop(unsafe { Box::from_raw(raw_mut) });
        return Err(Status::ALREADY_EXISTS);
    }

    Ok(raw_mut.cast_const())
}

/// Registers the provided power domain configurations and energy models with the kernel scheduler.
///
/// May be called at most once with a non-empty `domains` slice during boot; an empty slice is a
/// no-op, and a second non-empty registration returns `Err(Status::ALREADY_EXISTS)`.
#[cfg(not(feature = "userspace"))]
pub fn register_domains(domains: &[PowerDomainConfig<'_>]) -> Result<(), Status> {
    if domains.is_empty() {
        return Ok(());
    }

    let domain_set = match PowerDomainSet::create_from_configs(domains) {
        Ok(set) => set,
        Err(status) => {
            dprintf!(CRITICAL, "POWER: Failed to create PowerDomainSet: {}\n", status.into_raw());
            return Err(status);
        }
    };

    // Publish globally before attaching per-CPU `PowerState`s so early OPP callbacks on already
    // running secondary CPUs immediately resolve the registered domains via `power_domain_set()`.
    let raw_const = publish_power_domain_set_in(
        &GLOBAL_POWER_DOMAIN_SET,
        &raw const EMPTY_POWER_DOMAIN_SET,
        domain_set,
    )?;

    // SAFETY: `raw_const` was just published once into `GLOBAL_POWER_DOMAIN_SET` from a fully
    // initialized `Box<PowerDomainSet>` that is never freed or mutably aliased thereafter.
    let static_set: &'static PowerDomainSet = unsafe { &*raw_const };
    Scheduler::init_power_domain_set(static_set);
    dprintf!(INFO, "POWER: Registered power domains in scheduler\n");
    Ok(())
}

/// Sets processing rate limits (`min_rate` and `max_rate`) for the CPU cores identified by
/// `cpu_mask_in`.
#[cfg(not(feature = "userspace"))]
pub fn set_rate_limits(cpu_mask_in: u64, min_rate: u64, max_rate: u64) -> Result<(), Status> {
    zr::static_assert!(SMP_MAX_CPUS <= cpu_mask_t::BITS as usize);
    let processor_count = PerCpu::processor_count().min(SMP_MAX_CPUS);
    let max_cpu_mask = if processor_count >= 64 { u64::MAX } else { (1u64 << processor_count) - 1 };
    if cpu_mask_in > max_cpu_mask {
        return Err(Status::INVALID_ARGS);
    }

    let mut cpu_mask = cpu_mask_in as cpu_mask_t;
    let cpu_count = cpu_mask.count_ones() as usize;
    if cpu_count == 0 {
        return Ok(());
    }

    let mut limits = Box::<[zx_cpu_perf_limit_t]>::try_new_zeroed_init_slice(cpu_count)
        .map_err(|_| Status::NO_MEMORY)?;

    for i in 0..cpu_count {
        let cpu = remove_cpu_from_mask(&mut cpu_mask);
        debug_assert!(cpu != INVALID_CPU);
        limits[i] = zx_cpu_perf_limit_t {
            logical_cpu_number: cpu,
            limit_type: ZX_CPU_PERF_LIMIT_TYPE_RATE,
            min: min_rate,
            max: max_rate,
        };
    }
    debug_assert!(cpu_mask == 0);

    // SAFETY: `limits` contains distinct valid logical CPU numbers extracted from `cpu_mask`,
    // and no scheduler `queue_lock_` is held by the caller.
    unsafe {
        Scheduler::update_processing_limits(&limits);
    }
    Ok(())
}

/// Returns whether early boot performance boosting is enabled via kernel boot options.
#[cfg(not(feature = "userspace"))]
#[inline]
pub fn boot_boost_enabled() -> bool {
    boot_options::BootOptions::get().power_boot_boost
}

/// Unit tests for the processor energy model.
#[cfg(all(test, feature = "userspace"))]
mod tests {
    use fbl::Vector;

    use super::{
        ActivePowerLevel, ActivePowerLevelConfig, ControlInterface, DownscaleHysteresis,
        EnergyModel, IdlePowerModel, IdlePowerState, IdlePowerStateConfig, IdleStateFlags,
        POWER_LEVEL_OPTIONS_DOMAIN_INDEPENDENT, PowerDomain, PowerDomainConfig, PowerDomainSet,
        PowerLevelTransition, ProcessingRate, ProcessorPowerLevelTransition, Status,
        ZX_MAX_NAME_LEN, ZX_TIME_INFINITE,
    };

    /// Creates a test `PowerDomain` with 3 idle states, 7 active OPPs, and the given CPU mask.
    fn make_domain(id: u32, cpus: &[u32]) -> PowerDomain {
        let model = EnergyModel::create_for_test(3, 7);
        let mut mask = 0u64;
        for &cpu in cpus {
            mask |= 1u64 << cpu;
        }
        PowerDomain::create_for_test(id, mask, model).expect("Failed to create PowerDomain")
    }

    /// Verifies `ActivePowerLevel::to_processing_rate` and `from_processing_rate`.
    #[test]
    fn to_from_rate() {
        let min_rate = ProcessingRate::from_raw(0);
        let max_rate = ProcessingRate::from(ffl::Fixed::<i64, 31>::from_integer(1));
        let min_raw_rate = 0u64;
        let max_raw_rate = 1024u64;

        assert_eq!(
            min_rate.raw_value(),
            ActivePowerLevel::to_processing_rate(min_raw_rate, max_raw_rate).raw_value()
        );
        assert_eq!(
            max_rate.raw_value(),
            ActivePowerLevel::to_processing_rate(max_raw_rate, max_raw_rate).raw_value()
        );
        assert_eq!(min_raw_rate, ActivePowerLevel::from_processing_rate(min_rate, max_raw_rate));
        assert_eq!(max_raw_rate, ActivePowerLevel::from_processing_rate(max_rate, max_raw_rate));
        assert_eq!(ActivePowerLevel::to_processing_rate(100, 0).raw_value(), 0);
    }

    /// Verifies `ActivePowerLevel::new` and `Default` with domain-wide and per-CPU options.
    #[test]
    fn active_power_level_ctor() {
        let default_level = ActivePowerLevel::default();
        assert_eq!(default_level.level(), 0);
        assert_eq!(default_level.processing_rate().raw_value(), 0);
        assert_eq!(default_level.frequency_khz(), 0);
        assert_eq!(default_level.active_power_nw(), 0);
        assert_eq!(default_level.static_power_nw(), 0);
        assert_eq!(default_level.power_cost_nw_per_rate(), 0);
        assert_eq!(default_level.control(), ControlInterface::CpuDriver);
        assert_eq!(default_level.control_argument(), 0);
        assert!(default_level.name().is_empty());
        assert!(default_level.targets_power_domain());
        assert!(!default_level.targets_cpus());

        let desc = ActivePowerLevelConfig {
            options: 0,
            processing_rate: 456,
            frequency_khz: 1_500_000,
            active_power_nw: 789_000,
            static_power_nw: 12_300,
            control_interface: ControlInterface::CpuDriver,
            control_argument: 12345,
            diagnostic_name: "foobar one two three",
        };

        let level = ActivePowerLevel::new(0, &desc, ActivePowerLevel::USER_PROCESSING_RATE_SCALE);

        assert_eq!(level.level(), 0);
        assert_eq!(level.frequency_khz(), desc.frequency_khz);
        assert_eq!(
            level.processing_rate().raw_value(),
            ActivePowerLevel::to_processing_rate(
                desc.processing_rate,
                ActivePowerLevel::USER_PROCESSING_RATE_SCALE
            )
            .raw_value()
        );
        assert_eq!(level.active_power_nw(), desc.active_power_nw);
        assert_eq!(level.static_power_nw(), desc.static_power_nw);
        assert_eq!(level.power_cost_nw_per_rate(), 1_730_263);
        assert_eq!(level.control(), desc.control_interface);
        assert_eq!(level.control_argument(), desc.control_argument);
        assert!(level.name() == b"foobar one two three");
        assert!(level.targets_power_domain());
        assert!(!level.targets_cpus());

        let self_scaled = ActivePowerLevel::new(0, &desc, 0);
        assert_eq!(self_scaled.processing_rate().raw_value(), 1 << 31);
        assert_eq!(self_scaled.power_cost_nw_per_rate(), desc.active_power_nw);

        let tiny_rate = ActivePowerLevel::new(
            0,
            &ActivePowerLevelConfig { processing_rate: 1, ..desc },
            3_000_000_000,
        );
        assert_eq!(tiny_rate.processing_rate().raw_value(), 1);

        let zero_rate = ActivePowerLevel::new(
            0,
            &ActivePowerLevelConfig { processing_rate: 0, ..desc },
            ActivePowerLevel::USER_PROCESSING_RATE_SCALE,
        );
        assert_eq!(zero_rate.processing_rate().raw_value(), 0);
        assert_eq!(zero_rate.power_cost_nw_per_rate(), 0);

        let per_cpu_desc =
            ActivePowerLevelConfig { options: POWER_LEVEL_OPTIONS_DOMAIN_INDEPENDENT, ..desc };
        let per_cpu =
            ActivePowerLevel::new(7, &per_cpu_desc, ActivePowerLevel::USER_PROCESSING_RATE_SCALE);
        assert_eq!(per_cpu.level(), 7);
        assert!(!per_cpu.targets_power_domain());
        assert!(per_cpu.targets_cpus());
    }

    /// Verifies `IdlePowerState::new` and `Default` for `ClockGated` and `PowerGated` states.
    #[test]
    fn idle_power_state_ctor() {
        let default_state = IdlePowerState::default();
        assert_eq!(default_state.state_index(), 0);
        assert!(default_state.power_model() == IdlePowerModel::ClockGated);
        assert_eq!(default_state.entry_latency_ns(), 0);
        assert_eq!(default_state.exit_latency_ns(), 0);
        assert_eq!(default_state.min_residency_ns(), 0);
        assert_eq!(default_state.scope_cpu_mask(), 0);
        assert_eq!(default_state.control(), ControlInterface::ArmWfi);
        assert_eq!(default_state.control_argument(), 0);
        assert!(!default_state.local_timer_stops());
        assert!(default_state.name().is_empty());

        let psci_desc = IdlePowerStateConfig {
            power_model: IdlePowerModel::PowerGated { residual_power_nw: 25_000 },
            entry_latency_ns: 110_000,
            exit_latency_ns: 450_000,
            min_residency_ns: 1_900_000,
            scope_cpu_mask: 0xe0,
            flags: IdleStateFlags::LOCAL_TIMER_STOPS,
            control_interface: ControlInterface::ArmPsci,
            control_argument: 0x4100_0043,
            diagnostic_name: "PSCI_DOMAIN",
        };
        let psci = IdlePowerState::new(2, &psci_desc);
        assert_eq!(psci.state_index(), 2);
        assert!(psci.power_model() == IdlePowerModel::PowerGated { residual_power_nw: 25_000 });
        assert_eq!(psci.entry_latency_ns(), 110_000);
        assert_eq!(psci.exit_latency_ns(), 450_000);
        assert_eq!(psci.min_residency_ns(), 1_900_000);
        assert_eq!(psci.scope_cpu_mask(), 0xe0);
        assert_eq!(psci.flags().bits(), IdleStateFlags::LOCAL_TIMER_STOPS.bits());
        assert!(psci.local_timer_stops());
        assert_eq!(psci.control(), ControlInterface::ArmPsci);
        assert_eq!(psci.control_argument(), 0x4100_0043);
        assert!(psci.name() == b"PSCI_DOMAIN");
    }

    /// Verifies `PowerLevelTransition::new` and `PowerLevelTransition::default`.
    #[test]
    fn power_level_transition_ctor() {
        let default_desc = ProcessorPowerLevelTransition::default();
        assert_eq!(default_desc.latency, 0);
        assert_eq!(default_desc.energy_nj, 0);
        assert_eq!(default_desc.from, 0);
        assert_eq!(default_desc.to, 0);

        let default_transition = PowerLevelTransition::default();
        assert!(!default_transition.is_valid());
        assert!(default_transition == PowerLevelTransition::invalid());
        assert!(PowerLevelTransition::zero().is_valid());

        let desc = ProcessorPowerLevelTransition { latency: 456, energy_nj: 1234, from: 0, to: 1 };

        let transition = PowerLevelTransition::new(&desc);
        assert_eq!(transition.latency(), desc.latency);
        assert_eq!(transition.energy_cost_nj(), desc.energy_nj);
        assert!(transition.is_valid());
    }

    /// Verifies `EnergyModel::create_from_config` sorting, transition remapping, and
    /// `idle_power_nw`.
    #[test]
    fn energy_model_create() {
        let empty_model = EnergyModel::default();
        assert!(empty_model.active_levels().is_empty());
        assert!(empty_model.idle_states().is_empty());
        assert_eq!(empty_model.transitions().num_rows(), 0);
        assert!(empty_model.transitions().get(0).is_none());
        assert_eq!(empty_model.max_processing_rate().raw_value(), 0);
        assert_eq!(empty_model.idle_power_nw(0, Some(0)), 0);
        assert!(
            empty_model.find_active_power_level_for_rate(ProcessingRate::from_raw(0)).is_none()
        );

        // Unsorted active OPPs with non-monotonic `static_power_nw` (1_800_000 nW at rate 2 vs.
        // 1_500_000 nW at rate 4, matching real low-voltage silicon leakage curves).
        let active_levels = [
            ActivePowerLevelConfig {
                options: 0,
                processing_rate: 4,
                frequency_khz: 2_000_000,
                active_power_nw: 100,
                static_power_nw: 3_000_000,
                control_interface: ControlInterface::CpuDriver,
                control_argument: 1,
                diagnostic_name: "opp_high_power",
            },
            ActivePowerLevelConfig {
                options: 0,
                processing_rate: 2,
                frequency_khz: 1_000_000,
                active_power_nw: 50,
                static_power_nw: 1_800_000,
                control_interface: ControlInterface::CpuDriver,
                control_argument: 2,
                diagnostic_name: "opp_low",
            },
            ActivePowerLevelConfig {
                options: 0,
                processing_rate: 4,
                frequency_khz: 1_800_000,
                active_power_nw: 80,
                static_power_nw: 1_500_000,
                control_interface: ControlInterface::CpuDriver,
                control_argument: 0,
                diagnostic_name: "opp_mid",
            },
        ];

        // Unsorted idle states: C3 (deepest), WFI (ClockGated), C2 (shallow PowerGated).
        let idle_states = [
            IdlePowerStateConfig {
                power_model: IdlePowerModel::PowerGated { residual_power_nw: 0 },
                entry_latency_ns: 200_000,
                exit_latency_ns: 500_000,
                min_residency_ns: 2_000_000,
                scope_cpu_mask: 0x1c,
                flags: IdleStateFlags::LOCAL_TIMER_STOPS,
                control_interface: ControlInterface::ArmPsci,
                control_argument: 0x4100_0033,
                diagnostic_name: "c3",
            },
            IdlePowerStateConfig {
                power_model: IdlePowerModel::ClockGated,
                entry_latency_ns: 0,
                exit_latency_ns: 0,
                min_residency_ns: 0,
                scope_cpu_mask: 0,
                flags: IdleStateFlags::empty(),
                control_interface: ControlInterface::ArmWfi,
                control_argument: 0,
                diagnostic_name: "wfi",
            },
            IdlePowerStateConfig {
                power_model: IdlePowerModel::PowerGated { residual_power_nw: 50_000 },
                entry_latency_ns: 40_000,
                exit_latency_ns: 90_000,
                min_residency_ns: 400_000,
                scope_cpu_mask: 0,
                flags: IdleStateFlags::LOCAL_TIMER_STOPS,
                control_interface: ControlInterface::ArmPsci,
                control_argument: 0x4000_0002,
                diagnostic_name: "c2",
            },
        ];

        // Active transitions indexed by original `active_levels` positions:
        // - orig 1 (`opp_low`, sorted 0) -> orig 2 (`opp_mid`, sorted 1): latency 11, energy 22
        // - orig 2 (`opp_mid`, sorted 1) -> orig 0 (`opp_high_power`, sorted 2): latency 33,
        //   energy 44
        let transitions_desc = [
            ProcessorPowerLevelTransition { latency: 11, energy_nj: 22, from: 1, to: 2 },
            ProcessorPowerLevelTransition { latency: 33, energy_nj: 44, from: 2, to: 0 },
        ];

        let config = PowerDomainConfig {
            domain_id: 0,
            cpu_mask: 1,
            active_levels: &active_levels,
            idle_states: &idle_states,
            active_transitions: &transitions_desc,
        };
        let model = EnergyModel::create_from_config(&config, 0)
            .expect("EnergyModel::create_from_config should succeed");

        // Sorted active levels: 0 = opp_low, 1 = opp_mid, 2 = opp_high_power.
        let sorted_active = model.active_levels();
        assert_eq!(sorted_active.len(), 3);
        assert!(sorted_active[0].name() == b"opp_low");
        assert!(sorted_active[1].name() == b"opp_mid");
        assert!(sorted_active[2].name() == b"opp_high_power");
        for (i, lvl) in sorted_active.iter().enumerate() {
            assert_eq!(lvl.level(), i as u8);
            assert_eq!(
                model.find_active_power_level(lvl.control(), lvl.control_argument()),
                Some(i as u8),
            );
        }
        assert!(
            sorted_active[0].processing_rate().raw_value()
                <= sorted_active[1].processing_rate().raw_value()
        );
        assert!(sorted_active[1].active_power_nw() <= sorted_active[2].active_power_nw());
        // Non-monotonic static power preserved without affecting sort order.
        assert_eq!(sorted_active[0].static_power_nw(), 1_800_000);
        assert_eq!(sorted_active[1].static_power_nw(), 1_500_000);
        assert_eq!(sorted_active[2].static_power_nw(), 3_000_000);

        let active_for_zero = model.find_active_power_level_for_rate(ProcessingRate::from_raw(0));
        assert!(active_for_zero.is_some());
        assert_eq!(active_for_zero.unwrap().level(), 0);

        // Rate 4 matches both sorted_active[1] (power 80) and sorted_active[2] (power 100);
        // `find_active_power_level_for_rate` picks the lower-power level 1.
        let active_for_max = model.find_active_power_level_for_rate(model.to_processing_rate(4));
        assert!(active_for_max.is_some());
        assert_eq!(active_for_max.unwrap().level(), 1);

        // Sorted idle states: 0 = wfi, 1 = c2, 2 = c3.
        let sorted_idle = model.idle_states();
        assert_eq!(sorted_idle.len(), 3);
        assert!(sorted_idle[0].name() == b"wfi");
        assert!(sorted_idle[1].name() == b"c2");
        assert!(sorted_idle[2].name() == b"c3");
        for (i, state) in sorted_idle.iter().enumerate() {
            assert_eq!(state.state_index(), i as u8);
        }

        // TransitionMatrix is N_active x N_active (3 x 3).
        let transitions = model.transitions();
        assert_eq!(transitions.num_rows(), 3);
        assert!(transitions.get(3).is_none());
        assert_eq!(transitions[0][1].latency(), 11);
        assert_eq!(transitions[0][1].energy_cost_nj(), 22);
        assert_eq!(transitions[1][2].latency(), 33);
        assert_eq!(transitions[1][2].energy_cost_nj(), 44);
        assert!(!transitions[0][2].is_valid());

        // `idle_power_nw` tracks per-OPP static leakage for `ClockGated` WFI and fixed residual
        // power for `PowerGated` states.
        assert_eq!(model.idle_power_nw(0, None), 0);
        assert_eq!(model.idle_power_nw(0, Some(0)), 1_800_000);
        assert_eq!(model.idle_power_nw(0, Some(1)), 1_500_000);
        assert_eq!(model.idle_power_nw(0, Some(2)), 3_000_000);
        assert_eq!(model.idle_power_nw(0, Some(3)), 0);
        assert_eq!(model.idle_power_nw(1, None), 50_000);
        assert_eq!(model.idle_power_nw(1, Some(0)), 50_000);
        assert_eq!(model.idle_power_nw(1, Some(2)), 50_000);
        assert_eq!(model.idle_power_nw(2, Some(2)), 0);
        assert_eq!(model.idle_power_nw(99, Some(0)), 0);

        assert!(model.find_active_power_level(ControlInterface::CpuDriver, 495).is_none());
        assert!(ControlInterface::try_from(495).is_err());
    }

    /// Verifies active transition remapping across arbitrary sort permutations and ties.
    #[test]
    fn power_model_create_remaps_transitions_for_any_sort_order() {
        let active_levels = [
            ActivePowerLevelConfig {
                options: 0,
                processing_rate: 3,
                frequency_khz: 0,
                active_power_nw: 30,
                static_power_nw: 3,
                control_interface: ControlInterface::CpuDriver,
                control_argument: 0,
                diagnostic_name: "high",
            },
            ActivePowerLevelConfig {
                options: 0,
                processing_rate: 1,
                frequency_khz: 0,
                active_power_nw: 10,
                static_power_nw: 1,
                control_interface: ControlInterface::CpuDriver,
                control_argument: 1,
                diagnostic_name: "low",
            },
            ActivePowerLevelConfig {
                options: 0,
                processing_rate: 2,
                frequency_khz: 0,
                active_power_nw: 20,
                static_power_nw: 2,
                control_interface: ControlInterface::CpuDriver,
                control_argument: 2,
                diagnostic_name: "mid_a",
            },
            ActivePowerLevelConfig {
                options: 0,
                processing_rate: 2,
                frequency_khz: 0,
                active_power_nw: 20,
                static_power_nw: 2,
                control_interface: ControlInterface::CpuDriver,
                control_argument: 3,
                diagnostic_name: "mid_b",
            },
        ];

        let transitions = [
            ProcessorPowerLevelTransition { latency: 10, energy_nj: 1, from: 1, to: 0 },
            ProcessorPowerLevelTransition { latency: 20, energy_nj: 2, from: 2, to: 0 },
            ProcessorPowerLevelTransition { latency: 30, energy_nj: 3, from: 3, to: 0 },
        ];

        let config = PowerDomainConfig {
            domain_id: 0,
            cpu_mask: 1,
            active_levels: &active_levels,
            idle_states: &[],
            active_transitions: &transitions,
        };
        let model = EnergyModel::create_from_config(&config, 0)
            .expect("EnergyModel::create_from_config should succeed");

        assert_eq!(model.active_levels().len(), 4);
        assert!(model.active_levels()[0].name() == b"low");
        assert_eq!(model.active_levels()[0].level(), 0);
        assert!(model.active_levels()[3].name() == b"high");
        assert_eq!(model.active_levels()[3].level(), 3);

        let clamped_high = model.find_active_power_level_for_rate(ProcessingRate::from(
            ffl::Fixed::<i64, 31>::from_integer(2),
        ));
        assert!(clamped_high.is_some());
        assert_eq!(clamped_high.unwrap().level(), 3);

        let mid_a = model.find_active_power_level(ControlInterface::CpuDriver, 2).unwrap();
        let mid_b = model.find_active_power_level(ControlInterface::CpuDriver, 3).unwrap();
        assert_eq!(model.transitions()[0][3].latency(), 10);
        assert_eq!(model.transitions()[mid_a as usize][3].latency(), 20);
        assert_eq!(model.transitions()[mid_b as usize][3].latency(), 30);
        assert!(!model.transitions()[3][0].is_valid());
    }

    /// Verifies `EnergyModel` orders `ClockGated` before `PowerGated` and breaks timing ties
    /// deterministically.
    #[test]
    fn idle_state_sort_keys_and_tie_breakers() {
        let active = [ActivePowerLevelConfig {
            options: 0,
            processing_rate: 100,
            frequency_khz: 0,
            active_power_nw: 1_000,
            static_power_nw: 100,
            control_interface: ControlInterface::CpuDriver,
            control_argument: 0,
            diagnostic_name: "opp",
        }];
        let base_pg = IdlePowerStateConfig {
            power_model: IdlePowerModel::PowerGated { residual_power_nw: 0 },
            entry_latency_ns: 20,
            exit_latency_ns: 50,
            min_residency_ns: 100,
            scope_cpu_mask: 0,
            flags: IdleStateFlags::empty(),
            control_interface: ControlInterface::ArmPsci,
            control_argument: 0,
            diagnostic_name: "",
        };
        let idle = [
            // Tied timing with `tie_arg_1`, larger `control_interface` (`RiscvSbi > ArmPsci`) ->
            // last.
            IdlePowerStateConfig {
                control_interface: ControlInterface::RiscvSbi,
                control_argument: 1,
                diagnostic_name: "tie_ctrl_sbi",
                ..base_pg
            },
            // Tied timing + control with `tie_arg_1`, larger `control_argument` -> earlier than
            // `RiscvSbi`.
            IdlePowerStateConfig { control_argument: 2, diagnostic_name: "tie_arg_2", ..base_pg },
            // Tied residency + exit_latency with `tie_arg_1`, smaller `entry_latency_ns` ->
            // earlier.
            IdlePowerStateConfig {
                entry_latency_ns: 10,
                control_argument: 9,
                diagnostic_name: "smaller_entry",
                ..base_pg
            },
            // Tied timing + control with `tie_arg_2`, smaller `control_argument` -> earlier.
            IdlePowerStateConfig { control_argument: 1, diagnostic_name: "tie_arg_1", ..base_pg },
            // Tied residency with `smaller_entry`, smaller `exit_latency_ns` -> earlier.
            IdlePowerStateConfig {
                entry_latency_ns: 99,
                exit_latency_ns: 30,
                control_argument: 8,
                diagnostic_name: "smaller_exit",
                ..base_pg
            },
            // `PowerGated` with zero residency/latencies still sorts after `ClockGated`.
            IdlePowerStateConfig {
                entry_latency_ns: 0,
                exit_latency_ns: 0,
                min_residency_ns: 0,
                control_argument: 7,
                diagnostic_name: "pg_zero",
                ..base_pg
            },
            // `ClockGated` `ArmPsci` retention with zero residency/latencies sorts after baseline
            // `ClockGated` `ArmWfi`, and before `PowerGated` states.
            IdlePowerStateConfig {
                power_model: IdlePowerModel::ClockGated,
                entry_latency_ns: 0,
                exit_latency_ns: 0,
                min_residency_ns: 0,
                control_interface: ControlInterface::ArmPsci,
                control_argument: 6,
                diagnostic_name: "cg_psci_zero",
                ..base_pg
            },
            // `ClockGated` `ArmWfi` with non-zero residency/latencies still sorts to index 0.
            IdlePowerStateConfig {
                power_model: IdlePowerModel::ClockGated,
                entry_latency_ns: 500,
                exit_latency_ns: 500,
                min_residency_ns: 500,
                control_interface: ControlInterface::ArmWfi,
                control_argument: 0,
                diagnostic_name: "cg_nonzero",
                ..base_pg
            },
        ];

        let config = PowerDomainConfig {
            domain_id: 0,
            cpu_mask: 1,
            active_levels: &active,
            idle_states: &idle,
            active_transitions: &[],
        };
        let model = EnergyModel::create_from_config(&config, 0)
            .expect("EnergyModel::create_from_config should succeed");
        let states = model.idle_states();
        assert_eq!(states.len(), 8);
        assert!(states[0].name() == b"cg_nonzero");
        assert!(states[1].name() == b"cg_psci_zero");
        assert!(states[2].name() == b"pg_zero");
        assert!(states[3].name() == b"smaller_exit");
        assert!(states[4].name() == b"smaller_entry");
        assert!(states[5].name() == b"tie_arg_1");
        assert!(states[6].name() == b"tie_arg_2");
        assert!(states[7].name() == b"tie_ctrl_sbi");
        for (idx, state) in states.iter().enumerate() {
            assert_eq!(state.state_index(), idx as u8);
        }
    }

    /// Verifies `EnergyModel::create_from_config` with empty transitions and empty idle states.
    #[test]
    fn energy_model_create_with_empty_transitions_and_empty_idle_states() {
        let active_levels = [
            ActivePowerLevelConfig {
                options: 0,
                processing_rate: 4,
                frequency_khz: 0,
                active_power_nw: 8,
                static_power_nw: 1,
                control_interface: ControlInterface::CpuDriver,
                control_argument: 1,
                diagnostic_name: "0",
            },
            ActivePowerLevelConfig {
                options: 0,
                processing_rate: 8,
                frequency_khz: 0,
                active_power_nw: 16,
                static_power_nw: 2,
                control_interface: ControlInterface::CpuDriver,
                control_argument: 0,
                diagnostic_name: "1",
            },
        ];
        let config = PowerDomainConfig {
            domain_id: 0,
            cpu_mask: 1,
            active_levels: &active_levels,
            idle_states: &[],
            active_transitions: &[],
        };

        let model = EnergyModel::create_from_config(&config, 0)
            .expect("EnergyModel::create_from_config should succeed");

        assert!(model.idle_states().is_empty());
        assert_eq!(model.idle_power_nw(0, Some(0)), 0);
        for row in 0..model.active_levels().len() {
            for col in 0..model.active_levels().len() {
                let transition = model.transitions()[row][col];
                assert!(transition == PowerLevelTransition::zero());
            }
        }
    }

    /// Verifies heterogeneous multi-domain scaling across little and big domains.
    #[test]
    fn heterogeneous_multi_domain_scaling() {
        let wfi = [IdlePowerStateConfig::ARM_WFI];
        let little_levels = [
            ActivePowerLevelConfig {
                options: 0,
                processing_rate: 50,
                frequency_khz: 0,
                active_power_nw: 100,
                static_power_nw: 10,
                control_interface: ControlInterface::CpuDriver,
                control_argument: 0,
                diagnostic_name: "opp0",
            },
            ActivePowerLevelConfig {
                options: 0,
                processing_rate: 150,
                frequency_khz: 0,
                active_power_nw: 300,
                static_power_nw: 20,
                control_interface: ControlInterface::CpuDriver,
                control_argument: 1,
                diagnostic_name: "opp1",
            },
        ];
        let big_levels = [
            ActivePowerLevelConfig {
                options: 0,
                processing_rate: 500,
                frequency_khz: 0,
                active_power_nw: 1000,
                static_power_nw: 50,
                control_interface: ControlInterface::CpuDriver,
                control_argument: 0,
                diagnostic_name: "opp0",
            },
            ActivePowerLevelConfig {
                options: 0,
                processing_rate: 1000,
                frequency_khz: 0,
                active_power_nw: 2500,
                static_power_nw: 90,
                control_interface: ControlInterface::CpuDriver,
                control_argument: 1,
                diagnostic_name: "opp1",
            },
        ];

        const SYSTEM_MAX_PROCESSING_RATE: u64 = 1000;

        let little_config = PowerDomainConfig {
            domain_id: 0,
            cpu_mask: 0x03,
            active_levels: &little_levels,
            idle_states: &wfi,
            active_transitions: &[],
        };
        let little_model =
            EnergyModel::create_from_config(&little_config, SYSTEM_MAX_PROCESSING_RATE)
                .expect("little model should succeed");
        assert_eq!(little_model.max_processing_rate_scale(), SYSTEM_MAX_PROCESSING_RATE);
        let levels = little_model.active_levels();
        assert_eq!(levels.len(), 2);
        assert_eq!(
            levels[0].processing_rate().raw_value(),
            ActivePowerLevel::to_processing_rate(50, SYSTEM_MAX_PROCESSING_RATE).raw_value()
        );
        assert_eq!(
            levels[1].processing_rate().raw_value(),
            ActivePowerLevel::to_processing_rate(150, SYSTEM_MAX_PROCESSING_RATE).raw_value()
        );
        assert_eq!(little_model.from_processing_rate(levels[1].processing_rate()), 150);

        let big_config = PowerDomainConfig {
            domain_id: 1,
            cpu_mask: 0x0c,
            active_levels: &big_levels,
            idle_states: &wfi,
            active_transitions: &[],
        };
        let big_model = EnergyModel::create_from_config(&big_config, SYSTEM_MAX_PROCESSING_RATE)
            .expect("big model should succeed");
        let big_model_levels = big_model.active_levels();
        assert_eq!(big_model_levels.len(), 2);
        assert_eq!(
            big_model_levels[1].processing_rate().raw_value(),
            ProcessingRate::from(ffl::Fixed::<i64, 31>::from_integer(1)).raw_value()
        );
    }

    /// Verifies `PowerDomainSet::find_by_domain_id` and `PowerDomainSet` lookup helpers.
    #[test]
    fn find_domain() {
        let domain_0 = make_domain(0, &[1, 2, 3]);
        let min_cost = domain_0.model().active_levels()[0].power_cost_nw_per_rate();
        let top_cost = domain_0
            .model()
            .active_levels()
            .last()
            .expect("non-empty active levels")
            .power_cost_nw_per_rate();
        let domain_1 = make_domain(1, &[4, 5, 6]);
        let domain_2 = make_domain(2, &[7, 8, 9]);

        let mut domains = [Some(domain_0), Some(domain_1), Some(domain_2)];
        let domain_set = PowerDomainSet::create(&mut domains).expect("PowerDomainSet::create");

        for id in [0u32, 1, 2] {
            let found_domain = domain_set.find_by_domain_id(id);
            assert!(found_domain.is_some_and(|found| found.id() == id));
        }
        assert!(domain_set.find_by_domain_id(112345567).is_none());

        assert!(domain_set.find_by_cpu_num(5).is_some_and(|d| d.id() == 1));
        assert!(domain_set.find_by_cpu_num(0).is_none());
        assert_eq!(domain_set.lookup_power_cost(0, ProcessingRate::from_raw(0)), 0);

        assert_eq!(domain_set.lookup_power_cost(1, ProcessingRate::from_raw(0)), min_cost);
        let max_rate_above = ProcessingRate::from(ffl::Fixed::<i64, 31>::from_integer(2));
        assert_eq!(domain_set.lookup_power_cost(2, max_rate_above), top_cost);
    }

    /// Verifies `PowerDomainSet::create` validation rules.
    #[test]
    fn create_validation() {
        let mut valid_domains = [
            Some(make_domain(0, &[0, 1, 2])),
            Some(make_domain(1, &[4, 5, 6])),
            Some(make_domain(2, &[8, 9, 10])),
        ];
        let domain_set =
            PowerDomainSet::create(&mut valid_domains).expect("PowerDomainSet::create");
        assert_eq!(domain_set.count(), 3);

        let mut visited_ids = [u32::MAX; 3];
        let mut visited = 0usize;
        domain_set.visit(|visited_domain| {
            visited_ids[visited] = visited_domain.id();
            visited += 1;
        });
        assert_eq!(visited, 3);
        assert_eq!(visited_ids, [0, 1, 2]);

        // Duplicate domain ID.
        let mut duplicate_id_domains =
            [Some(make_domain(0, &[0, 1])), Some(make_domain(0, &[2, 3]))];
        assert_eq!(
            PowerDomainSet::create(&mut duplicate_id_domains).err(),
            Some(Status::INVALID_ARGS)
        );

        // Overlapping CPU mask.
        let mut overlapping_domains =
            [Some(make_domain(0, &[0, 1])), Some(make_domain(1, &[1, 2]))];
        assert_eq!(
            PowerDomainSet::create(&mut overlapping_domains).err(),
            Some(Status::INVALID_ARGS)
        );

        // Empty CPU mask.
        let mut zero_cpu_domain = [Some(make_domain(0, &[]))];
        assert_eq!(PowerDomainSet::create(&mut zero_cpu_domain).err(), Some(Status::INVALID_ARGS));

        // Null domain reference.
        let mut null_domains: [Option<PowerDomain>; 1] = [None];
        assert_eq!(PowerDomainSet::create(&mut null_domains).err(), Some(Status::INVALID_ARGS));

        // Exceeding MAX_POWER_DOMAINS (limit 4).
        let mut too_many_domains = [
            Some(make_domain(0, &[0])),
            Some(make_domain(1, &[1])),
            Some(make_domain(2, &[2])),
            Some(make_domain(3, &[3])),
            Some(make_domain(4, &[4])),
        ];
        assert_eq!(PowerDomainSet::create(&mut too_many_domains).err(), Some(Status::OUT_OF_RANGE));
    }

    /// Verifies `EnergyModel::create_from_config` name truncation and scaled cost calculation.
    #[test]
    fn create_from_config() {
        const LONG_NAME: &str = "0123456789abcdef0123456789abcdef_overflow";
        let active_levels = [
            ActivePowerLevelConfig {
                options: 0,
                processing_rate: 200,
                frequency_khz: 2_400_000,
                active_power_nw: 2_500_000,
                static_power_nw: 300_000,
                control_interface: ControlInterface::CpuDriver,
                control_argument: 0,
                diagnostic_name: "OPP_FAST",
            },
            ActivePowerLevelConfig {
                options: 0,
                processing_rate: 100,
                frequency_khz: 1_200_000,
                active_power_nw: 1_000_000,
                static_power_nw: 400_000,
                control_interface: ControlInterface::CpuDriver,
                control_argument: 7,
                diagnostic_name: LONG_NAME,
            },
        ];
        let idle_states = [
            IdlePowerStateConfig {
                power_model: IdlePowerModel::PowerGated { residual_power_nw: 0 },
                entry_latency_ns: 110_000,
                exit_latency_ns: 450_000,
                min_residency_ns: 1_900_000,
                scope_cpu_mask: 0xe0,
                flags: IdleStateFlags::LOCAL_TIMER_STOPS,
                control_interface: ControlInterface::ArmPsci,
                control_argument: 0x4100_0043,
                diagnostic_name: "C3\0ignored",
            },
            IdlePowerStateConfig {
                power_model: IdlePowerModel::ClockGated,
                entry_latency_ns: 0,
                exit_latency_ns: 0,
                min_residency_ns: 0,
                scope_cpu_mask: 0,
                flags: IdleStateFlags::empty(),
                control_interface: ControlInterface::ArmWfi,
                control_argument: 0,
                diagnostic_name: "",
            },
        ];
        // Original index 1 (rate 100, sorted 0) -> original index 0 (rate 200, sorted 1).
        let active_transitions =
            [ProcessorPowerLevelTransition { from: 1, to: 0, latency: 50_000, energy_nj: 42 }];
        let config = PowerDomainConfig {
            domain_id: 2,
            cpu_mask: 0x60,
            active_levels: &active_levels,
            idle_states: &idle_states,
            active_transitions: &active_transitions,
        };

        let model = EnergyModel::create_from_config(&config, 0).expect("create_from_config");
        assert_eq!(model.active_levels().len(), 2);
        assert_eq!(model.idle_states().len(), 2);

        let wfi = &model.idle_states()[0];
        assert_eq!(wfi.state_index(), 0);
        assert!(wfi.power_model() == IdlePowerModel::ClockGated);
        assert_eq!(wfi.control(), ControlInterface::ArmWfi);
        assert!(!wfi.local_timer_stops());
        assert!(wfi.name().is_empty());

        let c3 = &model.idle_states()[1];
        assert_eq!(c3.state_index(), 1);
        assert!(c3.power_model() == IdlePowerModel::PowerGated { residual_power_nw: 0 });
        assert_eq!(c3.scope_cpu_mask(), 0xe0);
        assert!(c3.local_timer_stops());
        assert!(c3.name() == b"C3");

        let slow_opp = &model.active_levels()[0];
        assert_eq!(slow_opp.level(), 0);
        assert_eq!(slow_opp.frequency_khz(), 1_200_000);
        assert!(slow_opp.name() == &LONG_NAME.as_bytes()[..ZX_MAX_NAME_LEN - 1]);
        assert_eq!(model.active_levels()[1].frequency_khz(), 2_400_000);

        let transition = model.transitions()[0][1];
        assert!(transition.is_valid());
        assert_eq!(transition.latency(), 50_000);
        assert_eq!(transition.energy_cost_nj(), 42);
        assert!(!model.transitions()[1][0].is_valid());

        assert_eq!(model.idle_power_nw(0, Some(0)), 400_000);
        assert_eq!(model.idle_power_nw(0, Some(1)), 300_000);
        assert_eq!(model.idle_power_nw(1, Some(0)), 0);

        const SYSTEM_MAX_RATE: u64 = 400;
        let scaled =
            EnergyModel::create_from_config(&config, SYSTEM_MAX_RATE).expect("scaled model");
        assert_eq!(scaled.max_processing_rate_scale(), SYSTEM_MAX_RATE);
        assert_eq!(scaled.active_levels()[1].processing_rate().raw_value(), 1i64 << 30);
        assert_eq!(scaled.active_levels()[0].power_cost_nw_per_rate(), 4_000_000);
    }

    /// Verifies `EnergyModel::create_from_config` accepts and applies a full `N^2` transition
    /// table.
    #[test]
    fn create_from_config_accepts_full_transition_table() {
        let active_levels = [
            ActivePowerLevelConfig {
                options: 0,
                processing_rate: 100,
                frequency_khz: 0,
                active_power_nw: 1000,
                static_power_nw: 50,
                control_interface: ControlInterface::CpuDriver,
                control_argument: 1,
                diagnostic_name: "OPP0",
            },
            ActivePowerLevelConfig {
                options: 0,
                processing_rate: 200,
                frequency_khz: 0,
                active_power_nw: 2000,
                static_power_nw: 80,
                control_interface: ControlInterface::CpuDriver,
                control_argument: 0,
                diagnostic_name: "OPP1",
            },
        ];
        let full_transitions = [
            ProcessorPowerLevelTransition { from: 0, to: 0, latency: 0, energy_nj: 0 },
            ProcessorPowerLevelTransition { from: 0, to: 1, latency: 10, energy_nj: 20 },
            ProcessorPowerLevelTransition { from: 1, to: 0, latency: 15, energy_nj: 25 },
            ProcessorPowerLevelTransition { from: 1, to: 1, latency: 0, energy_nj: 0 },
        ];
        let config = PowerDomainConfig {
            domain_id: 0,
            cpu_mask: 1,
            active_levels: &active_levels,
            idle_states: &[],
            active_transitions: &full_transitions,
        };
        let model = EnergyModel::create_from_config(&config, 0).expect("create_from_config");
        assert_eq!(model.transitions()[0][1].latency(), 10);
        assert_eq!(model.transitions()[0][1].energy_cost_nj(), 20);
        assert_eq!(model.transitions()[1][0].latency(), 15);
        assert_eq!(model.transitions()[1][0].energy_cost_nj(), 25);
    }

    /// Verifies `EnergyModel::create_from_config` bounds and rejects invalid active, idle, and
    /// transition inputs.
    #[test]
    fn create_from_config_errors() {
        let valid_level = [ActivePowerLevelConfig {
            options: 0,
            processing_rate: 100,
            frequency_khz: 0,
            active_power_nw: 1000,
            static_power_nw: 50,
            control_interface: ControlInterface::CpuDriver,
            control_argument: 0,
            diagnostic_name: "OPP",
        }];
        let zero_rate_level = [ActivePowerLevelConfig { processing_rate: 0, ..valid_level[0] }];
        let valid_idle = IdlePowerStateConfig::ARM_WFI;
        let neg_entry_idle = [IdlePowerStateConfig { entry_latency_ns: -1, ..valid_idle }];
        let neg_exit_idle = [IdlePowerStateConfig { exit_latency_ns: -1, ..valid_idle }];
        let neg_residency_idle = [IdlePowerStateConfig { min_residency_ns: -1, ..valid_idle }];
        let bad_flags_idle = [IdlePowerStateConfig {
            flags: IdleStateFlags::from_bits_retain(1 << 30),
            ..valid_idle
        }];
        let psci_only_power_gated_idle = [IdlePowerStateConfig {
            power_model: IdlePowerModel::PowerGated { residual_power_nw: 0 },
            control_interface: ControlInterface::ArmPsci,
            control_argument: 1,
            diagnostic_name: "psci_pg_only",
            ..valid_idle
        }];
        let psci_only_clock_gated_idle = [IdlePowerStateConfig {
            power_model: IdlePowerModel::ClockGated,
            control_interface: ControlInterface::ArmPsci,
            control_argument: 1,
            diagnostic_name: "psci_cg_only",
            ..valid_idle
        }];
        let power_gated_wfi_idle = [IdlePowerStateConfig {
            power_model: IdlePowerModel::PowerGated { residual_power_nw: 0 },
            control_interface: ControlInterface::ArmWfi,
            diagnostic_name: "pg_wfi",
            ..valid_idle
        }];
        let power_gated_riscv_wfi_idle = [IdlePowerStateConfig {
            power_model: IdlePowerModel::PowerGated { residual_power_nw: 0 },
            control_interface: ControlInterface::RiscvWfi,
            diagnostic_name: "pg_riscv_wfi",
            ..valid_idle
        }];

        // Positive RISC-V baseline WFI test: `ClockGated + RiscvWfi` sorts to index 0 ahead of
        // shallower-residency `ClockGated + RiscvSbi` and `PowerGated` states.
        let riscv_baseline_idle = [
            IdlePowerStateConfig {
                power_model: IdlePowerModel::ClockGated,
                control_interface: ControlInterface::RiscvSbi,
                control_argument: 1,
                diagnostic_name: "cg_sbi",
                ..valid_idle
            },
            IdlePowerStateConfig {
                power_model: IdlePowerModel::PowerGated { residual_power_nw: 0 },
                entry_latency_ns: 2_000_000,
                exit_latency_ns: 2_600_000,
                min_residency_ns: 1_000_000,
                control_interface: ControlInterface::RiscvSbi,
                control_argument: 2,
                diagnostic_name: "pg_sbi_high_lat",
                ..valid_idle
            },
            IdlePowerStateConfig {
                power_model: IdlePowerModel::ClockGated,
                entry_latency_ns: 100,
                exit_latency_ns: 100,
                min_residency_ns: 100,
                control_interface: ControlInterface::RiscvWfi,
                diagnostic_name: "riscv_wfi",
                ..valid_idle
            },
        ];
        let riscv_model = EnergyModel::create_from_config(
            &PowerDomainConfig {
                domain_id: 0,
                cpu_mask: 1,
                active_levels: &valid_level,
                idle_states: &riscv_baseline_idle,
                active_transitions: &[],
            },
            0,
        )
        .expect("ClockGated RiscvWfi baseline should succeed");
        assert_eq!(riscv_model.idle_states()[0].control(), ControlInterface::RiscvWfi);
        assert_eq!(riscv_model.idle_states()[0].name(), b"riscv_wfi");
        assert_eq!(riscv_model.idle_states()[0].min_effective_sleep_ns(), Some(201));
        assert_eq!(riscv_model.idle_states()[1].name(), b"cg_sbi");
        assert_eq!(riscv_model.idle_states()[1].min_effective_sleep_ns(), Some(1));
        assert_eq!(riscv_model.idle_states()[2].name(), b"pg_sbi_high_lat");
        assert_eq!(riscv_model.idle_states()[2].min_effective_sleep_ns(), Some(4_600_001));

        // Overflowing `entry_latency_ns + exit_latency_ns + 1` returns `None`.
        let max_lat_state = IdlePowerState::new(
            1,
            &IdlePowerStateConfig {
                entry_latency_ns: ZX_TIME_INFINITE,
                exit_latency_ns: 0,
                min_residency_ns: 0,
                ..valid_idle
            },
        );
        assert_eq!(max_lat_state.min_effective_sleep_ns(), None);
        let sum_overflow_state = IdlePowerState::new(
            1,
            &IdlePowerStateConfig {
                entry_latency_ns: ZX_TIME_INFINITE - 1,
                exit_latency_ns: 2,
                min_residency_ns: 0,
                ..valid_idle
            },
        );
        assert_eq!(sum_overflow_state.min_effective_sleep_ns(), None);

        // Exactly 256 active levels succeeds (`level` fits in `u8`); 257 is rejected.
        let mut too_many_levels = Vector::new();
        assert!(too_many_levels.reserve(257).is_ok());
        for i in 0..257usize {
            assert!(
                too_many_levels
                    .push_back(ActivePowerLevelConfig {
                        processing_rate: (i + 1) as u64,
                        control_argument: i as u64,
                        ..valid_level[0]
                    })
                    .is_ok()
            );
        }
        let max_active_cfg = PowerDomainConfig {
            domain_id: 0,
            cpu_mask: 1,
            active_levels: &too_many_levels[..256],
            idle_states: &[],
            active_transitions: &[],
        };
        let max_active_model =
            EnergyModel::create_from_config(&max_active_cfg, 0).expect("256 active levels");
        assert_eq!(max_active_model.active_levels().len(), 256);
        assert_eq!(max_active_model.active_levels()[255].level(), 255);

        // Exactly 256 idle states succeeds (`state_index` fits in `u8`); 257 is rejected.
        let mut too_many_idle = Vector::new();
        assert!(too_many_idle.reserve(257).is_ok());
        for i in 0..257usize {
            assert!(
                too_many_idle
                    .push_back(IdlePowerStateConfig { control_argument: i as u64, ..valid_idle })
                    .is_ok()
            );
        }
        let max_idle_cfg = PowerDomainConfig {
            domain_id: 0,
            cpu_mask: 1,
            active_levels: &valid_level,
            idle_states: &too_many_idle[..256],
            active_transitions: &[],
        };
        let max_idle_model =
            EnergyModel::create_from_config(&max_idle_cfg, 0).expect("256 idle states");
        assert_eq!(max_idle_model.idle_states().len(), 256);
        assert_eq!(max_idle_model.idle_states()[255].state_index(), 255);

        let too_many_transitions = [
            ProcessorPowerLevelTransition { from: 0, to: 0, latency: 1, energy_nj: 1 },
            ProcessorPowerLevelTransition { from: 0, to: 0, latency: 1, energy_nj: 1 },
        ];
        let from_out_of_range =
            [ProcessorPowerLevelTransition { from: 1, to: 0, latency: 1, energy_nj: 1 }];
        let to_out_of_range =
            [ProcessorPowerLevelTransition { from: 0, to: 1, latency: 1, energy_nj: 1 }];

        let cases = [
            (
                "empty active levels",
                PowerDomainConfig {
                    domain_id: 0,
                    cpu_mask: 1,
                    active_levels: &[],
                    idle_states: &[],
                    active_transitions: &[],
                },
            ),
            (
                "zero processing rate",
                PowerDomainConfig {
                    domain_id: 0,
                    cpu_mask: 1,
                    active_levels: &zero_rate_level,
                    idle_states: &[],
                    active_transitions: &[],
                },
            ),
            (
                "257 active levels",
                PowerDomainConfig {
                    domain_id: 0,
                    cpu_mask: 1,
                    active_levels: &too_many_levels,
                    idle_states: &[],
                    active_transitions: &[],
                },
            ),
            (
                "257 idle states",
                PowerDomainConfig {
                    domain_id: 0,
                    cpu_mask: 1,
                    active_levels: &valid_level,
                    idle_states: &too_many_idle,
                    active_transitions: &[],
                },
            ),
            (
                "negative entry latency",
                PowerDomainConfig {
                    domain_id: 0,
                    cpu_mask: 1,
                    active_levels: &valid_level,
                    idle_states: &neg_entry_idle,
                    active_transitions: &[],
                },
            ),
            (
                "negative exit latency",
                PowerDomainConfig {
                    domain_id: 0,
                    cpu_mask: 1,
                    active_levels: &valid_level,
                    idle_states: &neg_exit_idle,
                    active_transitions: &[],
                },
            ),
            (
                "negative min residency",
                PowerDomainConfig {
                    domain_id: 0,
                    cpu_mask: 1,
                    active_levels: &valid_level,
                    idle_states: &neg_residency_idle,
                    active_transitions: &[],
                },
            ),
            (
                "unknown idle state flags",
                PowerDomainConfig {
                    domain_id: 0,
                    cpu_mask: 1,
                    active_levels: &valid_level,
                    idle_states: &bad_flags_idle,
                    active_transitions: &[],
                },
            ),
            (
                "missing baseline wfi (power-gated psci only)",
                PowerDomainConfig {
                    domain_id: 0,
                    cpu_mask: 1,
                    active_levels: &valid_level,
                    idle_states: &psci_only_power_gated_idle,
                    active_transitions: &[],
                },
            ),
            (
                "missing baseline wfi (clock-gated psci only)",
                PowerDomainConfig {
                    domain_id: 0,
                    cpu_mask: 1,
                    active_levels: &valid_level,
                    idle_states: &psci_only_clock_gated_idle,
                    active_transitions: &[],
                },
            ),
            (
                "power-gated arm wfi without baseline clock-gated wfi",
                PowerDomainConfig {
                    domain_id: 0,
                    cpu_mask: 1,
                    active_levels: &valid_level,
                    idle_states: &power_gated_wfi_idle,
                    active_transitions: &[],
                },
            ),
            (
                "power-gated riscv wfi without baseline clock-gated wfi",
                PowerDomainConfig {
                    domain_id: 0,
                    cpu_mask: 1,
                    active_levels: &valid_level,
                    idle_states: &power_gated_riscv_wfi_idle,
                    active_transitions: &[],
                },
            ),
            (
                "too many transitions",
                PowerDomainConfig {
                    domain_id: 0,
                    cpu_mask: 1,
                    active_levels: &valid_level,
                    idle_states: &[],
                    active_transitions: &too_many_transitions,
                },
            ),
            (
                "from index out of range",
                PowerDomainConfig {
                    domain_id: 0,
                    cpu_mask: 1,
                    active_levels: &valid_level,
                    idle_states: &[],
                    active_transitions: &from_out_of_range,
                },
            ),
            (
                "to index out of range",
                PowerDomainConfig {
                    domain_id: 0,
                    cpu_mask: 1,
                    active_levels: &valid_level,
                    idle_states: &[],
                    active_transitions: &to_out_of_range,
                },
            ),
        ];

        for (name, config) in &cases {
            assert_eq!(
                EnergyModel::create_from_config(config, 0).err(),
                Some(Status::INVALID_ARGS),
                "{}",
                *name
            );
        }
    }

    /// Verifies per-domain down-scale hysteresis arming, 64 ns quantization, peer deferral,
    /// atomic owner handoff, clearing, expiration, and boundary inputs.
    #[test]
    fn power_domain_down_hold_hysteresis() {
        let domain = make_domain(1, &[2, 3, 4]);
        let active_all = (1u64 << 2) | (1u64 << 3) | (1u64 << 4);
        let hysteresis_ns = 500_000;
        let d1 = 1_500_032; // 1_500_000 rounded up to a 64 ns boundary.
        let d2 = 1_900_032; // 1_900_000 rounded up to a 64 ns boundary.
        let d3 = 2_450_048; // 2_450_000 rounded up to a 64 ns boundary.

        // Zero or negative hysteresis proceeds immediately without arming a hold.
        assert_eq!(
            domain.check_or_arm_down_hold(1_000_000, 0, 2, active_all),
            DownscaleHysteresis::Proceed
        );
        assert_eq!(
            domain.check_or_arm_down_hold(1_000_000, -1, 2, active_all),
            DownscaleHysteresis::Proceed
        );
        assert_eq!(domain.down_hold_deadline_ns_for_testing(), None);

        // Out-of-range CPU number or saturated monotonic timestamp proceeds without arming.
        assert_eq!(
            domain.check_or_arm_down_hold(1_000_000, hysteresis_ns, 64, active_all),
            DownscaleHysteresis::Proceed
        );
        assert_eq!(
            domain.check_or_arm_down_hold(i64::MAX - 10, hysteresis_ns, 2, active_all),
            DownscaleHysteresis::Proceed
        );
        assert_eq!(domain.down_hold_deadline_ns_for_testing(), None);

        // First drop arms the hold on CPU 2 and requests a preemption timer on CPU 2.
        assert_eq!(
            domain.check_or_arm_down_hold(1_000_000, hysteresis_ns, 2, active_all),
            DownscaleHysteresis::Defer { deadline_ns: d1, arm_timer: true }
        );
        assert_eq!(domain.down_hold_deadline_ns_for_testing(), Some(d1));
        assert!(domain.is_down_hold_owner(2));
        assert!(!domain.is_down_hold_owner(3));

        // Re-evaluating on the owning CPU before expiration keeps the original deadline and
        // re-arms its timer (including just before the 64 ns-quantized deadline).
        assert_eq!(
            domain.check_or_arm_down_hold(1_500_000, hysteresis_ns, 2, active_all),
            DownscaleHysteresis::Defer { deadline_ns: d1, arm_timer: true }
        );

        // A peer CPU sees the active hold and does not arm a duplicate timer while CPU 2 is
        // active.
        assert_eq!(
            domain.check_or_arm_down_hold(1_250_000, hysteresis_ns, 3, active_all),
            DownscaleHysteresis::Defer { deadline_ns: d1, arm_timer: false }
        );

        // If the owning CPU goes offline, a peer CPU atomically claims ownership and arms its
        // timer; the previous owner is no longer reported as owner.
        let active_without_cpu2 = (1u64 << 3) | (1u64 << 4);
        assert_eq!(
            domain.check_or_arm_down_hold(1_300_000, hysteresis_ns, 3, active_without_cpu2),
            DownscaleHysteresis::Defer { deadline_ns: d1, arm_timer: true }
        );
        assert!(!domain.is_down_hold_owner(2));
        assert!(domain.is_down_hold_owner(3));
        // Once CPU 3 owns the hold, CPU 4 defers without arming a duplicate timer.
        assert_eq!(
            domain.check_or_arm_down_hold(1_350_000, hysteresis_ns, 4, active_without_cpu2),
            DownscaleHysteresis::Defer { deadline_ns: d1, arm_timer: false }
        );

        // Clearing the hold cancels both deadline and ownership so a subsequent drop starts a
        // fresh window.
        domain.clear_down_hold();
        assert_eq!(domain.down_hold_deadline_ns_for_testing(), None);
        assert!(!domain.is_down_hold_owner(3));
        assert_eq!(
            domain.check_or_arm_down_hold(1_400_000, hysteresis_ns, 3, active_without_cpu2),
            DownscaleHysteresis::Defer { deadline_ns: d2, arm_timer: true }
        );

        // Reaching the quantized deadline consumes the hold and clears ownership; a later drop by
        // CPU 4 atomically establishes CPU 4 as the sole owner.
        assert_eq!(
            domain.check_or_arm_down_hold(d2, hysteresis_ns, 3, active_without_cpu2),
            DownscaleHysteresis::Proceed
        );
        assert_eq!(domain.down_hold_deadline_ns_for_testing(), None);
        assert!(!domain.is_down_hold_owner(3));
        assert_eq!(
            domain.check_or_arm_down_hold(1_950_000, hysteresis_ns, 4, active_without_cpu2),
            DownscaleHysteresis::Defer { deadline_ns: d3, arm_timer: true }
        );
        assert!(domain.is_down_hold_owner(4));
        assert!(!domain.is_down_hold_owner(3));
        assert!(!domain.is_down_hold_owner(2));
    }
}

/// Kernel-only unit tests for power domain registration and CPU rate limit validation.
#[cfg(ktest)]
#[unittest::suite(name = "power_domain_kernel")]
mod kernel_tests {
    use core::sync::atomic::Ordering;
    use kalloc::Box;
    use unittest::{expect_eq, expect_err, expect_true, unwrap_ok};

    use super::{
        ActivePowerLevelConfig, AtomicConstPtr, ControlInterface, EMPTY_POWER_DOMAIN_SET,
        EnergyModel, PerCpu, PowerDomain, PowerDomainConfig, PowerDomainSet, SMP_MAX_CPUS, Status,
        cpu_mask_t, power_domain_set, publish_power_domain_set_in, register_domains,
        set_rate_limits,
    };

    /// Verifies lock-free `power_domain_set()` access and empty `register_domains(&[])` no-op.
    #[test]
    fn power_domain_set_lockfree_and_empty_register() {
        let initial = power_domain_set();
        expect_true!(register_domains(&[]).is_ok());
        // An empty registration is a no-op and must not alter the active global domain set.
        expect_true!(core::ptr::eq(initial, power_domain_set()));
    }

    /// Verifies write-once CAS publication, duplicate `ALREADY_EXISTS` rejection, and cleanup.
    #[test]
    fn publish_power_domain_set_once_and_reject_duplicate() {
        let empty: *const PowerDomainSet = &raw const EMPTY_POWER_DOMAIN_SET;
        let slot = AtomicConstPtr::new(empty);

        let first_domain =
            unwrap_ok!(PowerDomain::create_for_test(1, 0b1, EnergyModel::create_for_test(1, 2),));
        let first_set = unwrap_ok!(PowerDomainSet::create_for_test(first_domain));
        let published = unwrap_ok!(publish_power_domain_set_in(&slot, empty, first_set));
        expect_true!(core::ptr::eq(slot.load(Ordering::Acquire), published));
        // SAFETY: `published` was allocated via `Box::into_raw` by `publish_power_domain_set_in`
        // and is uniquely owned by this test until reclaimed below.
        expect_eq!(unsafe { (*published).as_slice().len() }, 1usize);

        // A second publication must fail with `ALREADY_EXISTS`, free the duplicate allocation,
        // and leave the originally published pointer untouched.
        let second_domain =
            unwrap_ok!(PowerDomain::create_for_test(2, 0b1, EnergyModel::create_for_test(1, 2),));
        let second_set = unwrap_ok!(PowerDomainSet::create_for_test(second_domain));
        expect_err!(publish_power_domain_set_in(&slot, empty, second_set), Status::ALREADY_EXISTS);
        expect_true!(core::ptr::eq(slot.load(Ordering::Acquire), published));

        // Reclaim the test-local allocation before returning so the test leaks no kernel memory.
        slot.store(empty, Ordering::Release);
        // SAFETY: `published` came from `Box::into_raw` in `publish_power_domain_set_in` and no
        // references remain after clearing `slot`.
        drop(unsafe { Box::from_raw(published.cast_mut()) });
    }

    /// Verifies `set_rate_limits` rejects CPU masks with bits beyond `processor_count`.
    #[test]
    fn set_rate_limits_rejects_out_of_range_cpu_mask() {
        let processor_count = PerCpu::processor_count().min(SMP_MAX_CPUS);
        if processor_count < 64 {
            expect_err!(set_rate_limits(1u64 << processor_count, 0, 1000), Status::INVALID_ARGS);
            expect_err!(set_rate_limits(u64::MAX, 0, 1000), Status::INVALID_ARGS);
        }
    }

    /// Verifies `PowerDomainSet::create_from_configs` input validation branches.
    #[test]
    fn power_domain_set_create_from_configs_validation() {
        let empty = unwrap_ok!(PowerDomainSet::create_from_configs(&[]));
        expect_true!(empty.is_empty());

        let valid_level = [ActivePowerLevelConfig {
            options: 0,
            processing_rate: 100,
            frequency_khz: 0,
            active_power_nw: 1000,
            static_power_nw: 50,
            control_interface: ControlInterface::CpuDriver,
            control_argument: 0,
            diagnostic_name: "OPP",
        }];
        let zero_mask = [PowerDomainConfig {
            domain_id: 0,
            cpu_mask: 0,
            active_levels: &valid_level,
            idle_states: &[],
            active_transitions: &[],
        }];
        expect_err!(PowerDomainSet::create_from_configs(&zero_mask), Status::INVALID_ARGS);

        let out_of_range_mask = [PowerDomainConfig {
            domain_id: 0,
            cpu_mask: 1u64 << cpu_mask_t::BITS,
            active_levels: &valid_level,
            idle_states: &[],
            active_transitions: &[],
        }];
        expect_err!(PowerDomainSet::create_from_configs(&out_of_range_mask), Status::INVALID_ARGS);

        let processor_count = PerCpu::processor_count().min(SMP_MAX_CPUS);
        if processor_count < 64 {
            let beyond_online_mask = [PowerDomainConfig {
                domain_id: 0,
                cpu_mask: 1u64 << processor_count,
                active_levels: &valid_level,
                idle_states: &[],
                active_transitions: &[],
            }];
            expect_err!(
                PowerDomainSet::create_from_configs(&beyond_online_mask),
                Status::INVALID_ARGS
            );
        }

        let empty_levels = [PowerDomainConfig {
            domain_id: 0,
            cpu_mask: 1,
            active_levels: &[],
            idle_states: &[],
            active_transitions: &[],
        }];
        expect_err!(PowerDomainSet::create_from_configs(&empty_levels), Status::INVALID_ARGS);

        let too_many = [empty_levels[0]; PowerDomainSet::MAX_POWER_DOMAINS + 1];
        expect_err!(PowerDomainSet::create_from_configs(&too_many), Status::OUT_OF_RANGE);
    }
}
