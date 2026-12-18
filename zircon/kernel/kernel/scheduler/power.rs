// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::bandwidth_reservation::BandwidthReservationCache;
use super::{
    DEEP_IDLE_ACCOUNTING, LOCAL_KTRACE_LEVEL, QueueLockGuard, QueueLockIrqSaveGuard, SchedDuration,
    SchedProcessingRate, SchedTime, SchedUtilization, Scheduler, SchedulerQueueLockClass,
    cpu_stats_get, opp_down_hysteresis_ns, peek_active_mask, sample_mono_time, sched_s,
    scheduler_get, shallow_idle_energy_nj, thread_name,
};
use crate::kernel::idle_power_thread::State as IdlePowerThreadState;
use crate::kernel::mp;
use crate::kernel::percpu::PerCpu;
use crate::kernel::scheduler_state::ThreadStateKind as ThreadState;
use crate::kernel::thread::Thread;
use crate::kernel::types::{
    cpu_mask_t as CpuMask, cpu_num_t as CpuNum, cpu_num_to_mask, is_valid_cpu_num,
    remove_cpu_from_mask,
};
use crate::ktrace;
#[cfg(ktest)]
use crate::power_management::PowerDomain;
use crate::power_management::{
    ControlInterface, DownscaleHysteresis, PowerDomainSet, PowerLevelUpdateRequest, PowerState,
};
use fbl::RefPtr;
use ffl::{FastFixed, Fixed};
use zx_status::Status;

/// Controls whether [`Scheduler::power_level_control_reevaluate_if_needed`] applies
/// down-scale OPP hysteresis or flushes downward transitions immediately.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DownscaleHysteresisMode {
    /// Defer downward transitions according to `kernel.power.opp-down-hysteresis-us`
    /// relative to `now`.
    Allow {
        /// Monotonic timestamp used to evaluate or arm the domain's down-scale hold.
        now: SchedTime,
    },
    /// Bypass hysteresis and emit downward transitions immediately.
    Bypass,
}

/// Controls whether [`Scheduler::flush_power_level_down_hold`] resets an armed preemption timer
/// to the next reservation deadline (or `ZX_TIME_INFINITE`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DownHoldPreemptTimerAction {
    /// Leave the preemption timer unchanged (for example, when CPU unplug will stop the platform
    /// timer).
    Keep,
    /// Reset an armed preemption timer to the next reservation deadline or `ZX_TIME_INFINITE`
    /// (for example, before pausing the monotonic clock for suspend).
    Reset,
}

/// Outcome of updating a single scheduler's active power level.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct UpdateActivePowerLevelOutcome {
    /// True if the scheduler's active power level changed from its previous value.
    level_changed: bool,
    /// True if the CPU was running a non-idle thread when the level changed and needs a
    /// reschedule IPI to latch the new processing rate and adjust any deadline preemption timer.
    needs_reschedule: bool,
}

/// Emits a `kernel:power` per-domain `CpuMask` counter event (`Rate`, `Freq` in kHz, `OPP`) keyed
/// by the domain's `u64` CPU bitmask at the current boot ticks timestamp when `kernel:power`
/// tracing is enabled.
#[inline]
fn trace_domain_power_level_now(
    cpus_mask: u64,
    rate: SchedProcessingRate,
    freq_khz: u32,
    opp: u64,
) {
    ktrace::cpu_counter!(
        "kernel:power",
        "CpuMask",
        cpus_mask,
        "Rate" => Scheduler::round_1000(rate),
        "Freq" => freq_khz,
        "OPP" => opp,
    );
}

/// Emits a `kernel:power` per-domain `CpuMask` counter event (`Rate`, `Freq` in kHz, `OPP`) keyed
/// by the domain's `u64` CPU bitmask at an explicit boot ticks timestamp when `kernel:power`
/// tracing is enabled.
#[inline]
fn trace_domain_power_level(
    cpus_mask: u64,
    rate: SchedProcessingRate,
    freq_khz: u32,
    opp: u64,
    ts: ktrace::InstantBootTicks,
) {
    ktrace::cpu_counter_timestamp!(
        "kernel:power",
        "CpuMask",
        ts,
        cpus_mask,
        "Rate" => Scheduler::round_1000(rate),
        "Freq" => freq_khz,
        "OPP" => opp,
    );
}

/// Emits starting `kernel:power` `CpuMask` counters (`Rate`, `Freq` in kHz, `OPP`) for every
/// registered power domain.
///
/// Must be called with interrupts enabled and no scheduler `queue_lock_` held.
pub(super) fn report_starting_power_domains() {
    if !ktrace::category_enabled!("kernel:power") {
        return;
    }

    // Clone the system's `PowerDomainSet` from the current CPU's scheduler (disabling interrupts
    // only across `get_current` + `power_domain_set_snapshot`) so `RefPtr<PowerDomain>`s are
    // iterated and dropped with interrupts enabled and no `queue_lock_` held.
    let power_domain_set = {
        let _irqd = crate::arch_rs::InterruptDisableGuard::new();
        PerCpu::get_current().scheduler.power_domain_set_snapshot()
    };
    if power_domain_set.is_empty() {
        return;
    }

    let processor_count = PerCpu::processor_count();
    power_domain_set.visit(|domain| {
        let cpus = domain.cpus();
        if cpus == 0 {
            return;
        }

        let first_cpu = cpus.trailing_zeros();
        if (first_cpu as usize) >= processor_count {
            return;
        }

        // Timestamp before reading the active power level (with interrupts disabled so we cannot
        // be preempted between sampling `ts` and acquiring `queue_lock_`). Because
        // `update_power_level` updates all CPUs' `active_power_level` before sampling its
        // transition timestamp, a concurrent transition sorts at or after `ts` and cannot be
        // overwritten by a stale starting value.
        //
        // Check `RefPtr::ptr_eq` rather than `domain_id` equality so a concurrent
        // `set_power_domain_set` reusing the same `domain_id` cannot pair the new domain's level
        // index with this stale `domain.model()`.
        let (ts, active_level) = {
            let _irqd = crate::arch_rs::InterruptDisableGuard::new();
            let ts = ktrace::KTrace::timestamp();
            // SAFETY: `first_cpu < processor_count` was checked above.
            let scheduler = unsafe { &PerCpu::get(first_cpu).scheduler };
            ksync::lock!(let guard = scheduler.queue_lock().lock_with(ksync::source_tag!()));
            // SAFETY: `guard.token()` was obtained from `scheduler.queue_lock()`, and no mutable
            // access to `power_state` occurs while the shared reference is live.
            let power_state = unsafe { scheduler.power_state(guard.token()) };
            let active_level = if let Some(installed) = power_state.domain()
                && RefPtr::ptr_eq(installed, domain)
            {
                power_state.active_power_level()
            } else {
                None
            };
            (ts, active_level)
        };

        if let Some(level_idx) = active_level
            && let Some(level) = domain.model().active_levels().get(level_idx as usize)
        {
            trace_domain_power_level(
                cpus,
                level.processing_rate(),
                level.frequency_khz(),
                level.control_argument(),
                ts,
            );
        }
    });
}

/// Updates the current power level with the value reported by the power level controller for the
/// power domain identified by `domain_id`.
pub fn update_power_level(
    domain_id: u32,
    controller_id: u64,
    interface: ControlInterface,
    arg: u64,
) -> Result<CpuMask, Status> {
    // Resolve the power level, trace metadata, and CPU mask from the current CPU's power domain
    // set while holding `queue_lock_`, without cloning `RefPtr<PowerDomain>` (dropping the final
    // reference while the caller holds `PostLock` with interrupts disabled would attempt to
    // acquire `TheHeapLock`).
    let result: Result<(u8, u64, SchedProcessingRate, u32, u64), Status> = {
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
            let level = &domain.model().active_levels()[power_level as usize];
            Ok((
                power_level,
                domain.cpus(),
                level.processing_rate(),
                level.frequency_khz(),
                level.control_argument(),
            ))
        } else {
            core::hint::cold_path();
            Err(Status::NOT_FOUND)
        }
    };
    let (power_level, domain_cpus_u64, rate, freq_khz, opp) = result?;
    let mut domain_cpus = domain_cpus_u64 as CpuMask;

    // Release check required for soundness of `PerCpu::get(cpu_num)` below, since `PowerDomain`
    // validates `cpus <= cpu_mask_t::MAX` rather than `< PerCpu::processor_count()`. Checking the
    // highest set bit once before the loop avoids reloading atomic `PROCESSOR_COUNT` per CPU.
    let processor_count = PerCpu::processor_count();
    assert!(domain_cpus == 0 || (domain_cpus.ilog2() as usize) < processor_count);

    let mut cpus_to_reschedule_mask: CpuMask = 0;
    let mut level_changed = false;
    while domain_cpus != 0 {
        let cpu_num = remove_cpu_from_mask(&mut domain_cpus);
        // SAFETY: Every set bit in `domain_cpus` is `< processor_count` per the assertion above.
        let scheduler = unsafe { &PerCpu::get(cpu_num).scheduler };
        if let Ok(outcome) = scheduler.update_active_power_level_inner(power_level) {
            level_changed |= outcome.level_changed;
            if outcome.needs_reschedule {
                cpus_to_reschedule_mask |= cpu_num_to_mask(cpu_num);
            }
        }
    }

    // Emit the per-domain `CpuMask` counter after updating all CPUs' `active_power_level` so that
    // its timestamp sorts after any concurrent `report_starting_power_domains()` snapshot that read
    // the previous level.
    if level_changed {
        trace_domain_power_level_now(domain_cpus_u64, rate, freq_khz, opp);
    }

    Ok(cpus_to_reschedule_mask)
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

/// Returns the power cost of `cpu` at `rate` in `power_domain_set`
/// (`PowerDomainSet::lookup_power_cost`).
#[inline(never)]
pub(super) fn lookup_power_cost(
    power_domain_set: &PowerDomainSet,
    cpu: CpuNum,
    rate: SchedProcessingRate,
) -> u64 {
    // Out of line: inlining the lookup into `Scheduler::find_target_cpu` grows it (x64).
    power_domain_set.lookup_power_cost(cpu, rate)
}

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

impl Default for PowerLevelControlState {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl PowerLevelControlState {
    /// Creates a default `PowerLevelControlState` with unit processing rates and no pending update.
    #[inline]
    pub fn new() -> Self {
        let one = SchedProcessingRate::from_raw(1 << 31);
        Self {
            processing_rate: one,
            processing_rate_reciprocal: one,
            updated_processing_rate: one,
            default_processing_rate: one,
            max_processing_rate: one,
            processing_rate_limit_min: SchedProcessingRate::from_raw(0),
            processing_rate_limit_max: one,
            active_power_coefficient_nw: 0,
            idle_power_nw: 0,
            pending_update_request: PowerLevelUpdateRequest::default(),
            has_pending_update_request: false,
            has_pending_power_coefficient_update: false,
        }
    }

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

impl Scheduler {
    /// Consumes and resets accumulated total idle duration, deep idle duration, and pre-computed
    /// deep idle energy for this CPU.
    ///
    /// # Safety
    /// The caller must hold `queue_lock_` exclusively.
    #[inline]
    pub(super) unsafe fn take_processor_idle_accounting(&self) -> (SchedDuration, i64, u64) {
        // SAFETY: `self.state` and `this_cpu` are valid, and `queue_lock_` is held exclusively.
        let idle_processor_time_ns =
            unsafe { SchedDuration::from_raw((*self.state.get()).processor_idle_time_ns.swap(0)) };
        let cpu = self.this_cpu();
        debug_assert!(is_valid_cpu_num(cpu));
        let accounting = DEEP_IDLE_ACCOUNTING[cpu as usize].get();
        let deep_idle_time_ns =
            if accounting.time_ns.load() != 0 { accounting.time_ns.swap(0) } else { 0 };
        let deep_idle_energy_nj =
            if accounting.energy_nj.load() != 0 { accounting.energy_nj.swap(0) } else { 0 };
        (idle_processor_time_ns, deep_idle_time_ns, deep_idle_energy_nj)
    }

    /// Computes the estimated energy consumed since the last reschedule and
    /// updates the current thread and CPU energy accumulators.
    ///
    /// # Safety
    /// `current_thread` must point to a valid `Thread`, and the caller must hold
    /// both `queue_lock_` and `current_thread`'s lock exclusively.
    pub(super) unsafe fn update_estimated_energy_consumption(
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
        // SAFETY: `queue_lock_` is held exclusively per the caller contract.
        let (idle_processor_time_ns, deep_idle_time_ns, deep_idle_energy_nj) =
            unsafe { self.take_processor_idle_accounting() };
        let cpu = self.this_cpu();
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

            // Charge steady-state shallow idle power (`index 0`, e.g. clock-gated WFI static
            // leakage at the active OPP) over the portion of `idle_processor_time_ns` not spent in
            // deep idle, combined with the pre-computed deep idle energy accumulated
            // lock-free in `complete_deep_idle`.
            // SAFETY: `queue_lock_` is held. Active intervals are split at OPP transitions by
            // the reschedule IPI; idle spans defer re-latching `idle_power_nw` until wakeup
            // to avoid waking idle CPUs for OPP changes (exact for deep power-gated idle states
            // charged via `complete_deep_idle`, and a static-leakage approximation for
            // clock-gated WFI).
            let idle_power_nw = unsafe { (*self.state.get()).power_level_control.idle_power_nw };
            let shallow_energy_nj = shallow_idle_energy_nj(
                idle_processor_time_ns.raw_value(),
                deep_idle_time_ns,
                idle_power_nw,
            );
            let idle_energy_nj = deep_idle_energy_nj.saturating_add(shallow_energy_nj);
            if idle_energy_nj > 0 {
                // SAFETY: `queue_lock_` is held, synchronizing access to `stats_ptr`.
                unsafe {
                    (*stats_ptr).idle_energy_consumption_nj += idle_energy_nj;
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

    /// Returns true if power control is enabled.
    ///
    /// # Safety
    ///
    /// The caller must hold this scheduler's `queue_lock_` (or call during
    /// single-threaded early boot before the scheduler is active).
    #[inline]
    pub(super) unsafe fn power_level_control_is_enabled(&self) -> bool {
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
            if let Some(domain) = (*tail).power_state.domain().as_ref() {
                domain.clear_down_hold();
            }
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
    /// When `down_hysteresis` is `Some((now, duration))` with `duration > 0`,
    /// downward transitions are deferred until demand stays at or below the
    /// preceding OPP for at least `duration`. Returns the monotonic deadline to
    /// clamp this CPU's preemption timer to when this CPU owns the deferred
    /// down-scale wakeup.
    ///
    /// # Safety
    ///
    /// The caller must hold this scheduler's `queue_lock_`.
    unsafe fn reevaluate_current_power_level(
        &self,
        down_hysteresis: Option<(SchedTime, SchedDuration)>,
    ) -> Option<SchedTime> {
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

        if max_clamped_demand > target_rate {
            // SAFETY: `queue_lock_` is held by the caller.
            unsafe {
                self.pend_power_level_request_for_rate(max_clamped_demand);
            }
            return None;
        }

        // SAFETY: `queue_lock_` is held by the caller.
        if unsafe { self.has_preceding_target_power_level() }
            && max_clamped_demand <= preceding_rate
        {
            if let Some((now, down_hysteresis_ns)) = down_hysteresis
                && down_hysteresis_ns.raw_value() > 0
            {
                // SAFETY: `queue_lock_` is held by the caller, guarding `power_state`.
                if let Some(domain) = unsafe { (*self.tail_ptr()).power_state.domain() }.as_ref() {
                    match domain.check_or_arm_down_hold(
                        now.raw_value(),
                        down_hysteresis_ns.raw_value(),
                        self.this_cpu(),
                        u64::from(peek_active_mask()),
                    ) {
                        DownscaleHysteresis::Proceed => {}
                        DownscaleHysteresis::Defer { deadline_ns, arm_timer } => {
                            return if arm_timer {
                                Some(SchedTime::from_raw(deadline_ns))
                            } else {
                                None
                            };
                        }
                        DownscaleHysteresis::Skip => return None,
                    }
                }
            }
            // SAFETY: `queue_lock_` is held by the caller.
            unsafe {
                self.pend_power_level_request_for_rate(max_clamped_demand);
            }
            return None;
        }

        // Domain demand remains within the current target OPP's band (e.g. a sibling CPU keeps
        // demand above `preceding_rate`), so cancel any pending down-scale hold.
        // SAFETY: `queue_lock_` is held by the caller, guarding `power_state`.
        if let Some(domain) = unsafe { (*self.tail_ptr()).power_state.domain() }.as_ref() {
            domain.clear_down_hold();
        }
        None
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
    pub(super) unsafe fn send_pending_power_level_request(&self) -> CpuMask {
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
    /// beyond the current rate, accounting for current limits, and cancels any
    /// active domain down-scale hold if local demand is within the current OPP.
    ///
    /// # Safety
    ///
    /// The caller must hold this scheduler's `queue_lock_`.
    pub(super) unsafe fn power_level_control_update_rate(&self) {
        // SAFETY: `queue_lock_` is held by the caller.
        if unsafe {
            self.power_level_control_is_enabled()
                && (*self.tail_ptr()).power_state.scheduler_control_enabled()
        } {
            // SAFETY: `queue_lock_` is held by the caller.
            let demand = unsafe { self.clamped_total_demand() };
            // SAFETY: `queue_lock_` is held by the caller.
            if demand > unsafe { self.target_processing_rate() } {
                // SAFETY: `queue_lock_` is held by the caller.
                unsafe { self.pend_power_level_request_for_rate(demand) };
            } else if !unsafe {
                // SAFETY: `queue_lock_` is held by the caller.
                self.has_preceding_target_power_level()
                    && demand <= self.preceding_target_processing_rate()
            } {
                // SAFETY: `queue_lock_` is held by the caller, guarding `tail_ptr().power_state`.
                if let Some(domain) = unsafe { (*self.tail_ptr()).power_state.domain() }.as_ref() {
                    domain.clear_down_hold();
                }
            }
        }
    }

    /// Evaluates changing the processing rate when the required utilization
    /// moves outside the bounds of the current power level. All of the
    /// processors in the same domain must be re-evaluated to determine whether
    /// an actual rate change should occur.
    ///
    /// When `hysteresis_mode` is [`DownscaleHysteresisMode::Allow`], downward transitions respect
    /// `kernel.power.opp-down-hysteresis-us`, returning the monotonic deadline to clamp this CPU's
    /// preemption timer to if this CPU owns the deferred wakeup.
    ///
    /// # Safety
    ///
    /// The caller must hold this scheduler's `queue_lock_`.
    pub(super) unsafe fn power_level_control_reevaluate_if_needed(
        &self,
        hysteresis_mode: DownscaleHysteresisMode,
    ) -> Option<SchedTime> {
        // SAFETY: `queue_lock_` is held by the caller, guarding `tail_ptr().power_state` and
        // `state.power_level_control`.
        if unsafe {
            !(*self.tail_ptr()).power_state.scheduler_control_enabled()
                || (*self.state.get()).power_level_control.has_pending_update_request
        } {
            return None;
        }
        // SAFETY: `queue_lock_` is held by the caller.
        if unsafe { self.processing_rate_should_change() } {
            let down_hysteresis = match hysteresis_mode {
                DownscaleHysteresisMode::Allow { now } => Some((now, opp_down_hysteresis_ns())),
                DownscaleHysteresisMode::Bypass => None,
            };
            // SAFETY: `queue_lock_` is held by the caller.
            unsafe { self.reevaluate_current_power_level(down_hysteresis) }
        } else {
            // Local demand is within the current target OPP's band (or at the minimum OPP),
            // so cancel any pending domain down-scale hold.
            // SAFETY: `queue_lock_` is held by the caller, guarding `tail_ptr().power_state`.
            if let Some(domain) = unsafe { (*self.tail_ptr()).power_state.domain() }.as_ref() {
                domain.clear_down_hold();
            }
            None
        }
    }

    /// Flushes any active power-domain down-scale hysteresis hold owned by this CPU, sends any
    /// pending power level request on this CPU, and according to `preempt_timer_action`, resets
    /// an armed preemption timer to the next reservation deadline (or `ZX_TIME_INFINITE`).
    ///
    /// Called by `IdlePowerThread` when transitioning directly into `Offline` or `Suspend`
    /// without passing through `reschedule_common`, ensuring the domain drops promptly without
    /// leaving a down-hold owned by an offline CPU, stranding an externally pended OPP update,
    /// or carrying a stale down-hold preemption timer into suspend.
    ///
    /// # Safety
    ///
    /// - `self` must be the current CPU's initialized `Scheduler` with interrupts disabled.
    /// - No scheduler `queue_lock_` or power-controller lock may be held on the current CPU.
    /// - When `preempt_timer_action` is [`DownHoldPreemptTimerAction::Reset`], `self`'s active
    ///   thread must be the idle/power thread (so no runnable thread's time-slice preemption
    ///   deadline is discarded).
    pub unsafe fn flush_power_level_down_hold(
        &self,
        preempt_timer_action: DownHoldPreemptTimerAction,
    ) {
        debug_assert!(crate::arch_rs::ints_disabled());
        let cpu = self.this_cpu();
        debug_assert_eq!(cpu, crate::arch_rs::curr_cpu_num());
        let cpus_to_reschedule_mask = {
            // SAFETY: `cpu` is the current CPU, which has an initialized `Scheduler`.
            let sched_ptr = unsafe { scheduler_get(cpu) };
            // SAFETY: Caller guarantees interrupts are disabled, `sched_ptr` is the current CPU's
            // initialized `Scheduler`, and no `queue_lock_` or power-controller lock is held on
            // the current CPU.
            let _guard = unsafe { QueueLockGuard::acquire(sched_ptr) };

            // SAFETY: `_guard` holds `self.queue_lock_`.
            if !unsafe { self.power_level_control_is_enabled() } {
                return;
            }

            // SAFETY: `_guard` holds `self.queue_lock_`, guarding `tail_ptr().power_state`.
            let is_owner = unsafe { (*self.tail_ptr()).power_state.domain() }
                .as_ref()
                .is_some_and(|domain| domain.is_down_hold_owner(cpu));
            if is_owner {
                // SAFETY: `_guard` holds `self.queue_lock_`.
                let _ = unsafe {
                    self.power_level_control_reevaluate_if_needed(DownscaleHysteresisMode::Bypass)
                };
                // SAFETY: `_guard` holds `self.queue_lock_`, guarding `tail_ptr().power_state`.
                if let Some(domain) = unsafe { (*self.tail_ptr()).power_state.domain() }.as_ref() {
                    domain.clear_down_hold();
                }
            }

            // Send any pending power level request unconditionally so requests pended by another
            // CPU (for example, `Scheduler::update_processing_limits`) before this CPU entered
            // `Offline` or `Suspend` are not stranded when `is_owner` is false.
            // SAFETY: `_guard` holds `self.queue_lock_` untracked with interrupts disabled, caller
            // guarantees no other `queue_lock_` or power-controller lock is held on this CPU, and
            // this method holds no invariants across the temporary unlock/re-lock performed by
            // `send_pending_power_level_request`.
            let mask = unsafe { self.send_pending_power_level_request() };

            if preempt_timer_action == DownHoldPreemptTimerAction::Reset {
                let timer_queue = &PerCpu::get_current().timer_queue;
                // SAFETY: Running on the owning CPU with interrupts disabled per the caller's
                // contract.
                if unsafe { timer_queue.preempt_armed() } {
                    let now = sample_mono_time();
                    let state = self.state.get();
                    // SAFETY: `_guard` holds `self.queue_lock_`, serializing access to
                    // `bandwidth_reservation_cache` and `variable_reservation_cache`.
                    let next_deadline = unsafe {
                        Self::next_reservation_preempt_deadline(
                            &(*state).bandwidth_reservation_cache,
                            &(*state).variable_reservation_cache,
                            now,
                        )
                    };
                    let deadline =
                        crate::platform_rs::timer::InstantMono(next_deadline.raw_value());
                    // SAFETY: Running on the owning CPU with interrupts disabled, and caller
                    // guarantees `self`'s active thread is the idle/power thread when resetting
                    // the preemption timer.
                    unsafe { timer_queue.preempt_reset(deadline) };
                }
            }
            mask
        };
        let other_cpus = cpus_to_reschedule_mask & !cpu_num_to_mask(cpu);
        if other_cpus != 0 {
            mp::reschedule(other_cpus, 0);
        }
    }

    /// Computes the next reservation-cache preemption deadline from `bw_cache` and `var_cache`,
    /// clamping any already-expired entry up to `now` so `preempt_reset` is never programmed into
    /// the past. Returns `SchedTime::max()` (`ZX_TIME_INFINITE`) when both caches are empty.
    #[inline]
    pub(super) fn next_reservation_preempt_deadline<const B: usize, const V: usize>(
        bw_cache: &BandwidthReservationCache<B>,
        var_cache: &BandwidthReservationCache<V>,
        now: SchedTime,
    ) -> SchedTime {
        let clamped = bw_cache.clamp_to_next_finish_time(SchedTime::max());
        var_cache.clamp_to_next_finish_time(clamped).max(now)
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
            // Reset the processing rate using either the current rate for the domain or the
            // default.
            if active_rate > SchedProcessingRate::from_raw(0) {
                plc.updated_processing_rate = active_rate;
            } else {
                plc.updated_processing_rate = plc.default_processing_rate;
            }
            // If `exported_processing_rate` differs from `updated_processing_rate` (e.g. an idle
            // CPU updated its exported shadow before a domain swap whose initial rate matches
            // `processing_rate`), force `update_processing_rate` to reconcile the shadow and trace
            // on the next reschedule.
            plc.has_pending_power_coefficient_update =
                (*state).exported_processing_rate.load() != plc.updated_processing_rate.raw_value();
            // Set the max processing rate for admission control comparisons.
            plc.max_processing_rate =
                if has_domain { domain_max_rate } else { plc.default_processing_rate };
            // Update the cross-processor shadow value of the max processing rate to match the
            // current power domain value.
            (*state)
                .exported_max_processing_rate
                .store(plc.clamped_max_processing_rate().raw_value());
        }
        self.update_selectable_deep_idle_flags(power_state);
    }

    /// Called by the power level controller server (e.g. the userspace component servicing the
    /// kernel power level control interface) for the domain associated with this scheduler to
    /// acknowledge that a power level request has been completed.
    pub fn update_active_power_level(&self, power_level: u8) -> Result<(), Status> {
        self.update_active_power_level_inner(power_level).map(|_| ())
    }

    /// Updates this scheduler's active power level bookkeeping and reports whether the level
    /// changed and whether a reschedule IPI is needed (true only when the level changed while the
    /// CPU was running a non-idle thread, so it latches the new processing rate and adjusts any
    /// deadline preemption timer promptly). Idle CPUs and no-op updates omit the IPI; idle CPUs
    /// have their `exported_processing_rate` and legacy `kernel:power` `Rate` trace updated
    /// immediately and latch `processing_rate` and power coefficients on their next wakeup
    /// reschedule without re-emitting a duplicate `Rate` event.
    fn update_active_power_level_inner(
        &self,
        power_level: u8,
    ) -> Result<UpdateActivePowerLevelOutcome, Status> {
        ksync::lock!(let _guard = self.queue_lock().lock_with(ksync::source_tag!()));

        let trace = local_ktrace_begin_scope!(
            COMMON,
            "UpdateActivePowerLevel",
            "cpu" => self.this_cpu(),
            "power_level" => power_level as u32,
        );

        // SAFETY: `_guard` holds `self.queue_lock_` with interrupts disabled, serializing access
        // to the initialized `tail_ptr()` (`power_state`) and `state` (`power_level_control`,
        // `active_thread`, `exported_processing_rate`). When `active_thread` is non-null, its
        // pointee remains a valid, live `Thread` for `Thread::is_idle_ptr` because the target CPU
        // cannot complete a context switch away from it while its `queue_lock_` is held. The
        // temporary `&mut PowerState` borrow ends before `&PowerState` is formed for
        // `active_processing_rate()`, and no `&mut RustSchedulerState` is formed.
        let result = unsafe {
            let tail = self.tail_ptr();
            let previous_level = (*tail).power_state.active_power_level();
            match (*tail).power_state.update_active_power_level(power_level) {
                Ok(()) => {
                    let level_changed = previous_level != Some(power_level);
                    let state = self.state.get();
                    let active_thread = (*state).active_thread;
                    let is_busy = !active_thread.is_null() && !Thread::is_idle_ptr(active_thread);
                    if level_changed {
                        let new_rate = (*tail).power_state.active_processing_rate();
                        (*state).power_level_control.updated_processing_rate = new_rate;
                        (*state).power_level_control.has_pending_power_coefficient_update = true;
                        if !is_busy {
                            // Publish the updated rate to the lock-free shadow immediately so
                            // placement searches (`find_target_cpu`) do not observe a stale OPP
                            // rate on idle siblings omitted from the reschedule IPI mask.
                            // `processing_rate` remains unchanged so
                            // `is_processing_rate_update_pending()` stays true until wakeup.
                            let prev_exported = (*state).exported_processing_rate.load();
                            (*state).exported_processing_rate.store(new_rate.raw_value());
                            // Emit the legacy per-CPU `Rate` counter on the idle CPU's behalf
                            // (timestamped after the store to preserve ordering against
                            // `report_starting_cpu_counters`) only when the exported rate changed.
                            if prev_exported != new_rate.raw_value() {
                                self.trace_processing_rate_now(new_rate);
                            }
                        }
                    }
                    Ok(UpdateActivePowerLevelOutcome {
                        level_changed,
                        needs_reschedule: level_changed && is_busy,
                    })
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
    /// The caller must ensure `PerCpu::initialize_boot` has completed, the current
    /// CPU has a valid, live current `Thread` with an initialized preemption state,
    /// `self` is a valid initialized `Scheduler`, no scheduler `queue_lock_` is
    /// already held by the current CPU (`TA_EXCL(queue_lock_)`), and if
    /// `self.this_cpu()` is the current CPU without a non-zero preemption disable
    /// count, `Self::reschedule_mask`'s local-preemption preconditions hold.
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
            // SAFETY: Interrupts are disabled by `_irqd`, `_guard` above was dropped
            // (so no `queue_lock_` is held per `TA_EXCL(queue_lock_)`), and the
            // remaining `Self::reschedule_mask` obligations are forwarded from the
            // caller.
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
                        mp::sync_exec(mp::MpIpiTarget::All, 0, || {});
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
                mp::sync_exec(mp::MpIpiTarget::All, 0, || {});
            }
        }
        if !power_domain_set.is_empty() {
            report_starting_power_domains();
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

    /// Returns the lock-free `exported_processing_rate` shadow for this scheduler (for testing).
    #[cfg(ktest)]
    pub fn exported_processing_rate_for_testing(&self) -> SchedProcessingRate {
        // SAFETY: `self.state` is initialized and `exported_processing_rate` is a
        // `RelaxedAtomicI64` safe for concurrent reads without holding `queue_lock_`.
        unsafe {
            SchedProcessingRate::from_raw((*self.state.get()).exported_processing_rate.load())
        }
    }

    /// Sets the lock-free `exported_processing_rate` shadow for this scheduler (for testing).
    #[cfg(ktest)]
    pub fn set_exported_processing_rate_for_testing(&self, rate: SchedProcessingRate) {
        ksync::lock!(let _guard = self.queue_lock().lock_with(ksync::source_tag!()));
        // SAFETY: `_guard` holds `self.queue_lock_`, which protects `self.state`.
        unsafe {
            (*self.state.get()).exported_processing_rate.store(rate.raw_value());
        }
    }

    /// Runs [`Self::reevaluate_current_power_level`] with an explicit timestamp and hysteresis
    /// duration for testing, returning any deferred down-hold deadline and consuming any newly
    /// pended power level update request.
    #[cfg(ktest)]
    pub fn reevaluate_current_power_level_for_testing(
        &self,
        now_ns: i64,
        down_hysteresis_ns: i64,
    ) -> (Option<i64>, Option<PowerLevelUpdateRequest>) {
        ksync::lock!(let _guard = self.queue_lock().lock_with(ksync::source_tag!()));
        // SAFETY: `_guard` holds `self.queue_lock_`, which protects `power_state` and
        // `power_level_control`.
        unsafe {
            let deadline = self.reevaluate_current_power_level(Some((
                SchedTime::from_raw(now_ns),
                SchedDuration::from_raw(down_hysteresis_ns),
            )));
            let plc = &mut (*self.state.get()).power_level_control;
            let pending = if plc.has_pending_update_request {
                plc.has_pending_update_request = false;
                Some(plc.pending_update_request)
            } else {
                None
            };
            (deadline.map(|d| d.raw_value()), pending)
        }
    }

    /// Returns a cloned snapshot of this scheduler's current power domain set.
    pub(super) fn power_domain_set_snapshot(&self) -> PowerDomainSet {
        ksync::lock!(let guard = self.queue_lock().lock_with(ksync::source_tag!()));
        // SAFETY: `guard.token()` was obtained from `self.queue_lock()`, and no mutable access to
        // `power_state` occurs while the shared reference is live.
        unsafe { self.power_state(guard.token()) }.power_domain_set().clone()
    }

    /// Returns the current power domain set for this scheduler instance.
    pub fn get_power_domain_set_for_testing(&self) -> PowerDomainSet {
        self.power_domain_set_snapshot()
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
    /// The caller must ensure `PerCpu::initialize_boot` has completed, the current
    /// CPU has a valid, live current `Thread` with an initialized preemption state,
    /// `info.len()` and each `entry.logical_cpu_number` are valid CPU numbers
    /// (`< PerCpu::processor_count()`), no scheduler `queue_lock_` is held by the
    /// current CPU (`TA_EXCL(queue_lock_)`), and either a preemption disable count
    /// is non-zero (or the current CPU is not in `info`) or
    /// `Self::reschedule_mask`'s local-preemption preconditions hold.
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

        // SAFETY: Interrupts are disabled by `_irqd`, every `_guard` acquired in the
        // loop was dropped (so no `queue_lock_` is held per `TA_EXCL(queue_lock_)`),
        // and the remaining `Self::reschedule_mask` obligations are forwarded from
        // the caller.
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
    /// The caller must ensure `PerCpu::initialize_boot` has completed, the current
    /// CPU has a valid, live current `Thread` with an initialized preemption state,
    /// `limits.len()` and each `entry.logical_cpu_number` are valid CPU numbers
    /// (`< PerCpu::processor_count()`), no scheduler `queue_lock_` is held by the
    /// current CPU (`TA_EXCL(queue_lock_)`), and either a preemption disable count
    /// is non-zero (or the current CPU is not in an updated domain) or
    /// `Self::reschedule_mask`'s local-preemption preconditions hold.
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
                // Explicit rate-limit updates (e.g. thermal caps or boost release) bypass
                // down-scale hysteresis so limits take effect immediately.
                scheduler.reevaluate_current_power_level(None);
            }
        }

        // SAFETY: Interrupts are disabled by `_irqd`, every `_guard` acquired in the
        // loop was dropped (so no `queue_lock_` is held per `TA_EXCL(queue_lock_)`),
        // and the remaining `Self::reschedule_mask` obligations are forwarded from
        // the caller.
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

    /// Re-latches the active and idle power coefficients if a rate or coefficient update is
    /// pending and, if the processing rate changed, updates the rate and reciprocal. Also
    /// refreshes `exported_processing_rate` and emits the legacy per-CPU `kernel:power` `Rate`
    /// counter only when the exported shadow actually changed (avoiding duplicate events after
    /// `update_active_power_level_inner` already published an idle CPU's rate, while still
    /// reconciling an idle-then-busy round trip back to the prior rate). Called by
    /// `reschedule_common` after accounting is performed for the time spent at the previous OPP.
    /// Returns `true` only if `processing_rate` changed.
    ///
    /// # Safety
    ///
    /// The caller must ensure that the scheduler's queue lock is held before calling
    /// this method to guarantee consistent access to the power level control properties.
    pub(super) unsafe fn update_processing_rate(&self) -> bool {
        let state = self.state.get();
        // SAFETY: The caller holds `queue_lock_`, synchronizing access to `power_level_control`,
        // `power_state`, and exported processing rate state.
        unsafe {
            let rate = (*state).power_level_control.updated_processing_rate;
            let rate_changed = (*state).power_level_control.processing_rate != rate;
            if (*state).power_level_control.is_processing_rate_update_pending() {
                core::hint::cold_path();
                (*state).power_level_control.has_pending_power_coefficient_update = false;
                let power_state = &(*self.tail_ptr()).power_state;
                (*state).power_level_control.active_power_coefficient_nw =
                    power_state.active_power_coefficient_nw();
                (*state).power_level_control.idle_power_nw = power_state.idle_power_nw();
                let exported_changed = (*state).exported_processing_rate.load() != rate.raw_value();
                if rate_changed {
                    (*state).power_level_control.processing_rate = rate;
                    (*state).power_level_control.processing_rate_reciprocal =
                        SchedProcessingRate::from(SchedDuration::from_raw(1) / rate);
                    if !self.power_level_control_is_enabled() {
                        (*state).power_level_control.max_processing_rate = rate;
                        let clamped_max =
                            (*state).power_level_control.clamped_max_processing_rate();
                        (*state).exported_max_processing_rate.store(clamped_max.raw_value());
                    }
                }
                if exported_changed {
                    (*state).exported_processing_rate.store(rate.raw_value());
                    self.trace_processing_rate_now(rate);
                }
                return rate_changed;
            }
            false
        }
    }

    /// Invokes [`Self::update_processing_rate`] under `queue_lock_` (for testing).
    #[cfg(ktest)]
    pub fn update_processing_rate_for_testing(&self) -> bool {
        ksync::lock!(let _guard = self.queue_lock().lock_with(ksync::source_tag!()));
        // SAFETY: `_guard` holds `self.queue_lock_`.
        unsafe { self.update_processing_rate() }
    }

    /// Returns `true` if this CPU's idle/power thread has pending power work that
    /// requires scheduling the idle/power thread instead of eligible work.
    ///
    /// # Safety
    /// `self` must be a valid `Scheduler` whose `this_cpu` field has been
    /// initialized by `PerCpu::init` (`< PerCpu::processor_count()`).
    #[inline]
    pub(super) unsafe fn has_pending_power_work(&self) -> bool {
        // SAFETY: The caller guarantees `self`'s `this_cpu` has been initialized by
        // `PerCpu::init`, which sets it to a CPU number `< PerCpu::processor_count()`.
        let pending_work =
            unsafe { PerCpu::get(self.this_cpu()) }.idle_power_thread.pending_power_work();
        if pending_work.is_pending() {
            core::hint::cold_path();
            // If the idle power thread is in the (offline, offline) state, CPU hot
            // plugging attempted to block before restoring the idle power thread.
            debug_assert!(!pending_work.is_settled_in(IdlePowerThreadState::Offline));
            return true;
        }
        false
    }
}
