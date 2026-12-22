// Copyright 2016 The Fuchsia Authors
// Copyright (c) 2012 Google, Inc.
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use crate::arch_rs::curr_cpu_num;
#[cfg(console_enabled)]
use crate::console::{CMD_AVAIL_ALWAYS, CMD_FLAG_PANIC, CmdArgs, static_command};
use crate::jtrace::jtrace_invalidate;
use crate::kernel::scheduler::{ScopedCpuDeepSuspend, ScopedCpuIdleState};
use crate::kernel::types::cpu_num_t;
use crate::pdev_power::PowerCpuState;
use crate::pdev_watchdog::{hw_watchdog_pet, hw_watchdog_set_enabled};
use crate::persistent_debuglog_rs::persistent_dlog_invalidate;
use crate::platform_rs::crashlog::PlatformCrashlog;
use crate::platform_rs::timer::{DurationMono, InstantBoot};
use crate::power_management::{ControlInterface, IdlePowerState};
use boot_options::BootOptions;
#[cfg(console_enabled)]
use core::ffi::{CStr, c_int};
use core::slice;
#[cfg(console_enabled)]
use debug::dprintf;
use zx_status::Status;

/// Action to perform when halting the platform.
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlatformHaltAction {
    /// Spin forever.
    Halt = 0,

    /// Reset the CPU.
    Reboot = 1,

    /// Reboot into the bootloader.
    RebootBootloader = 2,

    /// Reboot into the recovery partition.
    RebootRecovery = 3,

    /// Shutdown and power off.
    Shutdown = 4,
}

/// Software reason for a recent crash or reboot.
///
/// TODO(https://fxbug.dev/534467534): For now, these values are copied from
/// `zircon/system/public/zircon/boot/crash-reason.h`.
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ZirconCrashReason {
    /// 0 is reserved for "Invalid".  It will never be used by a functioning
    /// crash-logger.
    Invalid = 0,

    /// "Unknown" indicates that the system does not know the reason for a recent
    /// crash.  The primary use of this reason is to be something which can be left
    /// in the crashlog in case the system spontaneously reboots without a chance to
    /// gracefully finalize the log, perhaps because of something like a hardware
    /// watchdog timer.
    Unknown = 1,

    /// "No Crash" indicates that the system deliberately rebooted in an
    /// orderly fashion.  No crash occurred.
    NoCrash = 2,

    /// "OOM" indicates a crash triggered by the system because of an unrecoverable
    /// out-of-memory situation.
    Oom = 3,

    /// "Panic" indicates a crash triggered by the system because of an unrecoverable
    /// kernel panic situation.
    Panic = 4,

    /// "Software watchdog" indicates a crash triggered by a kernel level software
    /// watchdog construct.  Note that this is distinct from a hardware based WDT.
    /// If the system reboots because of a hardware watchdog, it will have no chance
    /// to record the reboot reason, and the crashlog will indicate "unknown".  The
    /// HW reboot reason may be known, but only if the bootloader reports it to us.
    SoftwareWatchdog = 5,

    /// "Userspace root job termination" indicates a crash triggered by the system
    /// because it detected the termination of the userspace root job, most likely
    /// because one of its critical processes crashed.
    UserspaceRootJobTermination = 6,
}

impl TryFrom<u32> for ZirconCrashReason {
    type Error = u32;

    /// Converts a raw `zircon_crash_reason_t` value, returning it as the error if it does not name
    /// a known reason.
    fn try_from(raw: u32) -> Result<Self, Self::Error> {
        match raw {
            x if x == Self::Invalid as u32 => Ok(Self::Invalid),
            x if x == Self::Unknown as u32 => Ok(Self::Unknown),
            x if x == Self::NoCrash as u32 => Ok(Self::NoCrash),
            x if x == Self::Oom as u32 => Ok(Self::Oom),
            x if x == Self::Panic as u32 => Ok(Self::Panic),
            x if x == Self::SoftwareWatchdog as u32 => Ok(Self::SoftwareWatchdog),
            x if x == Self::UserspaceRootJobTermination as u32 => {
                Ok(Self::UserspaceRootJobTermination)
            }
            _ => Err(raw),
        }
    }
}

/// Specifies whether a CPU suspend operation is limited to the calling CPU or may power down the
/// encapsulating power domain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlatformAllowDomainPowerDown {
    /// Only suspend the calling CPU.
    No,
    /// Allow powering down the encapsulating power domain as well.
    Yes,
}

/// Whether [`platform_enter_cpu_idle`] should suppress earlier deferrable timers on the local
/// comparator for the duration of the deep-idle transition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlatformDeferrableTimers {
    /// Leave the local comparator at `next_timer_deadline` (no earlier deferrable timer is armed).
    Keep,
    /// Suppress earlier deferrable timers (reprogramming or stopping the local comparator to
    /// `next_waking_timer_deadline` when the local timer stays running, or letting
    /// `LOCAL_TIMER_STOPS` suspend it directly) and restore `next_timer_deadline` on exit.
    ///
    /// Callers must pass `Suppress` only when an earlier deferrable timer is armed
    /// (`next_timer_deadline < next_waking_timer_deadline`), as the platform path reprograms the
    /// comparator unconditionally without re-checking.
    Suppress,
}

/// Outcome of entering a platform runtime CPU idle state via [`platform_enter_cpu_idle`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CpuIdleOutcome {
    /// Index within the submitted `candidates` slice whose idle state was entered.
    pub candidate_pos: u8,
    /// For a multi-CPU domain state (`scope_cpu_mask.count_ones() > 1`), `true` when all online
    /// peers in that domain were already in a compatible domain-eligible idle state at entry.
    pub domain_last_cpu: bool,
    /// `true` when the platform or firmware rejected at least one deeper candidate before
    /// `candidate_pos` succeeded.
    pub denied_by_platform: bool,
}

/// Reason why [`platform_enter_cpu_idle`] returned without entering any platform idle state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CpuIdleError {
    /// No candidate remained eligible after re-checking peer idle state, peer deadlines, or
    /// runtime-disabled states.
    Canceled,
    /// Platform or firmware rejected every attempted candidate (for example, ARM64 PSCI
    /// `ACCESS_DENIED` or `INVALID_ARGS`).
    Denied,
    /// Platform hardware-preparation or entry failure (for example, `Status::NOT_SUPPORTED`).
    Platform(Status),
}

impl CpuIdleError {
    /// Returns `true` when the failure represents a platform or firmware state denial.
    #[inline]
    pub const fn is_denied(self) -> bool {
        matches!(self, Self::Denied)
    }
}

/// Token produced by [`platform_prepare_cpu_idle`] representing a pre-checked runtime CPU idle
/// transition to be executed by [`platform_enter_cpu_idle`].
#[cfg(target_arch = "aarch64")]
pub type PreparedCpuIdle = crate::generic_arm::platform::PreparedPsciIdle;

/// Uninhabited placeholder on platforms without runtime CPU idle support (`!Send + !Sync`,
/// matching the ARM64 type) where [`platform_prepare_cpu_idle`] returns
/// `Err(Status::NOT_SUPPORTED)`.
#[cfg(not(target_arch = "aarch64"))]
#[derive(Debug)]
pub struct PreparedCpuIdle(core::convert::Infallible, core::marker::PhantomData<*mut ()>);

#[cfg(not(target_arch = "aarch64"))]
impl PreparedCpuIdle {
    /// Returns whether any prepared candidate state stops the local architectural timer.
    #[inline]
    pub const fn local_timer_stops(&self) -> bool {
        match self.0 {}
    }
}

/// Whether [`platform_panic_start_with_option`] should halt other CPUs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanicStartHaltOtherCpus {
    No,
    Yes,
}

use super::debug::platform_serial_drain_tx;
pub use super::debug::{platform_serial_is_suspended, platform_serial_suspended_at};

/// Returns `true` iff this platform supports [`platform_suspend_cpu`].
#[inline]
pub fn platform_supports_suspend_cpu() -> bool {
    #[cfg(target_arch = "aarch64")]
    {
        crate::generic_arm::platform_supports_suspend_cpu()
    }
    #[cfg(target_arch = "x86_64")]
    {
        crate::platform_pc::power::platform_supports_suspend_cpu()
    }
    #[cfg(target_arch = "riscv64")]
    {
        crate::generic_riscv64::platform::platform_supports_suspend_cpu()
    }
}

/// Returns `true` iff this platform supports runtime CPU idle via [`platform_prepare_cpu_idle`]
/// and [`platform_enter_cpu_idle`].
#[inline]
pub fn platform_supports_cpu_idle() -> bool {
    #[cfg(target_arch = "aarch64")]
    {
        crate::generic_arm::platform_supports_cpu_idle()
    }
    #[cfg(target_arch = "x86_64")]
    {
        crate::platform_pc::power::platform_supports_cpu_idle()
    }
    #[cfg(target_arch = "riscv64")]
    {
        crate::generic_riscv64::platform::platform_supports_cpu_idle()
    }
}

/// Suspends the calling CPU.
///
/// On success, the CPU will enter an implementation-defined suspend state.
///
/// If `allow_domain` is [`PlatformAllowDomainPowerDown::No`], then the operation will only target
/// the calling CPU. However, if [`PlatformAllowDomainPowerDown::Yes`] is specified, then, depending
/// on the implementation, the power domain encapsulating the calling CPU may also be suspended and
/// powered down.
///
/// Prior to calling this function, it's critical to set up some kind of interrupt that will wake
/// the CPU and resume execution. Upon successful suspend and resume, this call returns `Ok(())`.
///
/// Possible error results include (but are not limited to):
/// - `Err(Status::NOT_SUPPORTED)` if unsupported on this platform.
/// - `Err(Status::ACCESS_DENIED)` or `Err(Status::INVALID_ARGS)` if the suspend power state is
///   incompatible with the current power state of other CPUs. This is a somewhat normal error and
///   must be handled by callers.
///
/// TODO(https://fxbug.dev/417556024): Consider adding a platform-specific or custom result type to
/// differentiate between success-but-did-not-power-down and powered-down.
///
/// TODO(https://fxbug.dev/417558115): Consider checking the state of the secondary CPUs in order to
/// determine which power state value to use so that we can eliminate the need to return
/// `Status::ACCESS_DENIED` or `Status::INVALID_ARGS` in "normal" situations.
///
/// TODO(https://fxbug.dev/417558115): Currently, the caller is responsible for determining if
/// pausing/resuming the monotonic clock is necessary and then actually doing it. More thought needs
/// to be given to where that logic should live. Right now, it's done in
/// `IdlePowerThread::update_monotonic_clock`, however, it might be better to move some of that
/// logic down into the platform layer (perhaps within `platform_suspend_cpu`).
///
/// # Safety
///
/// The caller must ensure interrupts and preemption are disabled for the duration of the call, and
/// that the calling thread is a kernel-only thread (no `ThreadDispatcher` / user half, because
/// this routine saves only the minimum required register state). On `arm64`, a power-down resume
/// resets `TTBR0_EL1` to the root lower page table rather than restoring any attached user
/// `VmAspace`, and context switches skip reloading `TTBR0_EL1` when switching to the same
/// `VmAspace` or between a unified `VmAspace` and its paired restricted `VmAspace`
/// (`old_ttbr == ttbr`), so neither the caller nor any thread on the calling CPU using that
/// `VmAspace` (or its paired unified/restricted `VmAspace`) may perform any
/// `TTBR0_EL1`-translated (lower-half) access until `TTBR0_EL1` is reloaded by switching to a
/// `VmAspace` with a different root page table (or none).
#[inline]
pub unsafe fn platform_suspend_cpu(
    allow_domain: PlatformAllowDomainPowerDown,
) -> Result<(), Status> {
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: The caller upholds this function's `# Safety` section, which is the same contract
        // as `generic_arm::platform_suspend_cpu`.
        unsafe { crate::generic_arm::platform_suspend_cpu(allow_domain) }
    }
    #[cfg(target_arch = "x86_64")]
    {
        crate::platform_pc::power::platform_suspend_cpu(allow_domain)
    }
    #[cfg(target_arch = "riscv64")]
    {
        crate::generic_riscv64::platform::platform_suspend_cpu(allow_domain)
    }
}

/// Returns `true` when an idle state identified by `(interface, control_argument)` is currently
/// supported and usable on this platform (i.e., supported by the active platform idle backend and
/// not disabled at runtime by firmware rejection).
#[inline]
pub fn platform_is_idle_state_supported(
    interface: ControlInterface,
    control_argument: u64,
) -> bool {
    #[cfg(target_arch = "aarch64")]
    {
        crate::generic_arm::platform_is_idle_state_supported(interface, control_argument)
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        let _ = (interface, control_argument);
        false
    }
}

/// Notifies the platform layer when `cpu_num`'s registered energy model idle states change
/// (passing `&[]` when the CPU's power domain is cleared).
///
/// Called under `cpu_num`'s scheduler `queue_lock_` with interrupts disabled, so implementations
/// must be lock-free and non-blocking.
#[inline]
pub fn platform_on_idle_states_updated(cpu_num: cpu_num_t, idle_states: &[IdlePowerState]) {
    #[cfg(target_arch = "aarch64")]
    {
        crate::generic_arm::platform_on_idle_states_updated(cpu_num, idle_states);
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        let _ = (cpu_num, idle_states);
    }
}

/// Pre-checks platform runtime CPU idle eligibility for `candidates` (ordered deepest to
/// shallowest with strictly narrowing coordination scopes, at most
/// [`crate::power_management::MAX_IDLE_SELECTION_CANDIDATES`] entries) prior to arming any
/// external wakeup timer, publishing deep idle state, or modifying hardware state.
///
/// Return contract:
/// - `Ok(Some(prepared))` when at least one platform-supported candidate may be eligible; the
///   returned [`PreparedCpuIdle`] token is bound to the calling CPU (`!Send + !Sync`) and upholds
///   the platform initialization and CPU-bounds invariants required by [`platform_enter_cpu_idle`].
/// - `Ok(None)` when `candidates` is empty or contains no currently eligible platform-supported
///   candidate (for example, all candidates are unsupported by this platform, disabled, or blocked
///   by active domain peers), allowing the caller to remain in shallow architectural idle.
/// - `Err(Status::INVALID_ARGS)` when `candidates.len()` exceeds
///   `MAX_IDLE_SELECTION_CANDIDATES`.
/// - `Err(Status::NOT_SUPPORTED)` when runtime CPU idle is unsupported on this platform or the
///   calling CPU index is out of range.
///
/// # Safety
///
/// Must be called after `LK_INIT_LEVEL_THREADING` on a kernel-only thread pinned to the calling
/// CPU with both interrupts and preemption disabled.
#[inline]
pub unsafe fn platform_prepare_cpu_idle(
    candidates: &[IdlePowerState],
) -> Result<Option<PreparedCpuIdle>, Status> {
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: Caller guarantees post-`LK_INIT_LEVEL_THREADING` execution on a pinned
        // kernel-only thread with interrupts and preemption disabled, matching
        // `generic_arm::platform::platform_prepare_psci_idle`.
        unsafe { crate::generic_arm::platform::platform_prepare_psci_idle(candidates) }
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        let _ = candidates;
        Err(Status::NOT_SUPPORTED)
    }
}

/// Enters a runtime platform CPU idle state resolved by [`platform_prepare_cpu_idle`], updating
/// `idle_state` when platform coordination or denial narrows the active state.
///
/// When the calling CPU is the last online core entering a multi-CPU domain candidate with at
/// least one other online CPU in `scope_cpu_mask`, `domain_peer_remaining(scope_cpu_mask)` is
/// queried after synchronizing peer idle visibility with the platform coordination mask to verify
/// that the earliest remaining peer sleep satisfies the state's minimum effective sleep; otherwise
/// the immediate idle entry cascades to a shallower candidate while preserving this CPU's
/// compatible domain vote. When no other online peer exists in `scope_cpu_mask`, the peer-deadline
/// check short-circuits to allowed without invoking `domain_peer_remaining`.
///
/// Return contract:
/// - `Ok(CpuIdleOutcome)` when entering `candidate_pos` succeeded (possibly after cascading past
///   denied deeper candidates).
/// - `Err(CpuIdleError::Canceled)` when no candidate remains eligible after re-checking peers,
///   peer deadlines, and disabled states.
/// - `Err(CpuIdleError::Denied)` when the platform or firmware rejected every attempted candidate.
/// - `Err(CpuIdleError::Platform(status))` on hardware-preparation or entry failure (such as
///   `Status::NOT_SUPPORTED`).
///
/// If this function updated `idle_state` to a deep state before returning `Err`, it resets
/// `idle_state` to `0` prior to returning. Callers should initialize `idle_state` to `0` so early
/// `Err` returns before entry (or a subsequent shallow idle fallback under the same guard) never
/// advertise a rejected deep state.
///
/// On the rare path where a platform permanently disables an invalid state, a one-time
/// `dprintf!(CRITICAL, ...)` runs after hardware restoration. In normal runtime
/// (`!dlog_bypass()`), signaling the debuglog notifier can set a local pending preemption before
/// returning `Ok` or `Err`; callers handling `Err` must re-check `preempts_pending()` (or return
/// to the idle loop) before falling back to shallow architectural idle.
///
/// # Safety
///
/// Must be called after `LK_INIT_LEVEL_THREADING` on the same CPU that created `prepared` (without
/// re-enabling interrupts or preemption in between), on a kernel-only thread (no attached user
/// `VmAspace`; see [`platform_suspend_cpu`] for the `arm64` `TTBR0_EL1` requirement), with
/// `TimerLock`, `DLog` / `DputcSpinLock`, and scheduler / `WaitQueue` chain locks not held,
/// `idle_state` entered for the calling CPU, per-CPU lockup detection paused via
/// [`crate::lockup_detector::lockup_percpu_idle_enter`] for the entire call (so `aarch64`
/// power-down states cannot race with peer fatal DAP diagnostics), a wakeup interrupt source
/// configured, a `domain_peer_remaining` callback that preserves interrupts/preemption disabled,
/// does not acquire forbidden locks, and (when `deferrable_timers` is
/// [`PlatformDeferrableTimers::Suppress`]) does not arm or cancel timers, call `preempt_reset`, or
/// invoke `update_platform_timer_*` on the calling CPU, and, when `prepared.local_timer_stops()`
/// is `true`, the calling CPU's waking local timer deadline (`next_waking_timer_deadline`, if
/// finite) registered with the always-on idle wakeup timer for the entire call (this function may
/// suspend the local timer and enter a `LOCAL_TIMER_STOPS` domain state).
#[inline]
pub unsafe fn platform_enter_cpu_idle(
    prepared: PreparedCpuIdle,
    idle_state: &ScopedCpuIdleState,
    deferrable_timers: PlatformDeferrableTimers,
    domain_peer_remaining: impl FnMut(u64) -> DurationMono,
) -> Result<CpuIdleOutcome, CpuIdleError> {
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: Caller guarantees post-`LK_INIT_LEVEL_THREADING` execution on the CPU that
        // created `prepared` with interrupts and preemption kept disabled, kernel-only thread (no
        // attached user `VmAspace`), `TimerLock`/`DLog`/`DputcSpinLock`/scheduler chain locks not
        // held, `idle_state` entered for the calling CPU, per-CPU lockup detection paused via
        // `lockup_percpu_idle_enter`, a wakeup interrupt source configured, a non-blocking
        // `domain_peer_remaining` callback that does not mutate `TimerQueue` when
        // `deferrable_timers` is `Suppress`, and always-on wakeup timer registration for
        // `next_waking_timer_deadline` whenever `prepared.local_timer_stops()` is `true`,
        // matching `generic_arm::platform::platform_enter_psci_idle`.
        unsafe {
            crate::generic_arm::platform::platform_enter_psci_idle(
                prepared,
                idle_state,
                deferrable_timers,
                domain_peer_remaining,
            )
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        let _ = (idle_state, deferrable_timers, domain_peer_remaining);
        match prepared.0 {}
    }
}

/// Registers `handler` with the platform's always-on idle wakeup timer (if present) and enables
/// its interrupt, returning `Ok(())` when an always-on wakeup timer is active and ready to wake
/// CPUs from `LOCAL_TIMER_STOPS` idle states.
///
/// Platforms implementing this hook must invoke `handler` on `BOOT_CPU_ID` in hard-IRQ context
/// with interrupts disabled and without holding any timer driver lock that
/// [`platform_arm_idle_wakeup_timer`] or [`platform_disarm_idle_wakeup_timer`] acquires.
///
/// Returns `Err(Status::NOT_SUPPORTED)` when no always-on wakeup timer is present on this
/// platform, or propagates registration/IRQ-unmask errors from the underlying timer driver.
#[inline]
pub fn platform_init_idle_wakeup_timer(handler: fn()) -> Result<(), Status> {
    #[cfg(target_arch = "aarch64")]
    {
        crate::generic_arm::platform_init_idle_wakeup_timer(handler)
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        let _ = handler;
        Err(Status::NOT_SUPPORTED)
    }
}

/// Programs the platform's always-on idle wakeup timer to fire at `deadline` relative to `now`
/// (`ZX_CLOCK_BOOT`), returning the effective armed boot instant (`<= deadline`, clamped to the
/// hardware timer's range) or `None` if no always-on wakeup timer is available.
///
/// Must be called with interrupts disabled.
#[inline]
pub fn platform_arm_idle_wakeup_timer(
    now: InstantBoot,
    deadline: InstantBoot,
) -> Option<InstantBoot> {
    #[cfg(target_arch = "aarch64")]
    {
        crate::generic_arm::platform_arm_idle_wakeup_timer(now, deadline)
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        let _ = (now, deadline);
        None
    }
}

/// Disarms the platform's always-on idle wakeup timer and clears any latched interrupt state.
///
/// Must be called with interrupts disabled.
#[inline]
pub fn platform_disarm_idle_wakeup_timer() {
    #[cfg(target_arch = "aarch64")]
    {
        crate::generic_arm::platform_disarm_idle_wakeup_timer();
    }
}

/// Returns `true` iff this platform supports [`platform_suspend_system`].
#[inline]
pub fn platform_supports_suspend_system() -> bool {
    #[cfg(target_arch = "aarch64")]
    {
        crate::generic_arm::platform_supports_suspend_system()
    }
    #[cfg(target_arch = "x86_64")]
    {
        crate::platform_pc::power::platform_supports_suspend_system()
    }
    #[cfg(target_arch = "riscv64")]
    {
        crate::generic_riscv64::platform::platform_supports_suspend_system()
    }
}

/// Suspends the entire system from the boot CPU after all secondary CPUs have been powered off.
///
/// Prior to calling this function, it's critical to set up some kind of interrupt that will wake
/// the boot CPU and resume execution.
///
/// Returns:
/// - `Ok(())` on success. Note that this does not necessarily mean that the system actually
///   suspended (e.g. it may return immediately if an interrupt is pending).
/// - `Err(Status::NOT_SUPPORTED)` if unsupported on this platform.
/// - `Err(Status::BAD_STATE)`, without suspending, if any secondary CPU is online or the platform
///   cannot confirm that every secondary CPU has powered off.
/// - Other errors if the platform rejects the request.
///
/// # Safety
///
/// The caller must ensure interrupts and preemption are disabled for the duration of the call, the
/// caller is running on the boot CPU (`curr_cpu_num() == BOOT_CPU_ID`), and the calling thread is
/// a kernel-only thread (no `ThreadDispatcher` / user half, because this routine saves only the
/// minimum required register state). On `arm64`, a power-down resume resets `TTBR0_EL1` to the
/// root lower page table rather than restoring any attached user `VmAspace`, and context switches
/// skip reloading `TTBR0_EL1` when switching to the same `VmAspace` or between a unified
/// `VmAspace` and its paired restricted `VmAspace` (`old_ttbr == ttbr`), so neither the caller nor
/// any thread on the calling CPU using that `VmAspace` (or its paired unified/restricted
/// `VmAspace`) may perform any `TTBR0_EL1`-translated (lower-half) access until `TTBR0_EL1` is
/// reloaded by switching to a `VmAspace` with a different root page table (or none).
#[inline]
pub unsafe fn platform_suspend_system() -> Result<(), Status> {
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: The caller upholds this function's `# Safety` section, which covers the boot CPU,
        // kernel-only thread (including `TTBR0_EL1` / user `VmAspace`), interrupt, and preemption
        // requirements of `generic_arm::platform_suspend_system`.
        unsafe { crate::generic_arm::platform_suspend_system() }
    }
    #[cfg(target_arch = "x86_64")]
    {
        crate::platform_pc::power::platform_suspend_system()
    }
    #[cfg(target_arch = "riscv64")]
    {
        crate::generic_riscv64::platform::platform_suspend_system()
    }
}

/// Returns `true` iff this platform supports [`platform_suspend_off_cpu`] and
/// [`platform_resume_off_cpu`].
#[inline]
pub fn platform_supports_suspend_off_cpu() -> bool {
    #[cfg(target_arch = "aarch64")]
    {
        crate::generic_arm::platform_supports_suspend_off_cpu()
    }
    #[cfg(target_arch = "x86_64")]
    {
        crate::platform_pc::power::platform_supports_suspend_off_cpu()
    }
    #[cfg(target_arch = "riscv64")]
    {
        crate::generic_riscv64::platform::platform_supports_suspend_off_cpu()
    }
}

/// Powers the calling secondary CPU off, keeping its state.
///
/// This is a second way to power a CPU down, next to [`platform_suspend_cpu`]. A suspended CPU is
/// woken by any interrupt. A CPU powered off here is not: it masks its interrupts at the interrupt
/// controller first, so an interrupt that arrives later (e.g. an IPI from a sender that saw the
/// CPU online a moment earlier) stays pending and does not wake it. The CPU only comes back when
/// another CPU calls [`platform_resume_off_cpu`]. Unlike an unplugged CPU, it keeps its threads,
/// timers and other per-CPU state, and stays active in the scheduler.
///
/// For as long as it is in here, the CPU is published to the scheduler as
/// `CpuIdleState::DeepSuspend` (see `ScopedCpuDeepSuspend::enter`), which then places a
/// thread on it only if the thread can run nowhere else, or if the thread has a migrate function
/// (such as a hypervisor vCPU) and last ran here. So the caller must not hold a
/// `ScopedCpuIdleState` or `ScopedCpuDeepSuspend` for this CPU itself.
///
/// The CPU marks itself not online for as long as it is off, and online again before this returns.
/// While it is not online, `mp::sync_exec` skips it, so it misses anything broadcast in that time.
/// A reschedule IPI sent to it in that time can be lost, so the caller must have the CPU look at
/// its run queue again after this returns.
///
/// This does not wait for anything and gives no signal that the CPU is off. To learn that, poll
/// [`platform_get_cpu_state`] from another CPU until it reports [`PowerCpuState::Off`].
///
/// Returns:
/// - `Ok(())` once the CPU has been powered off and resumed by [`platform_resume_off_cpu`]. This
///   can take arbitrarily long, and never happens if nobody resumes the CPU.
/// - `Err(Status::NOT_SUPPORTED)`, having changed nothing, if unsupported on this platform (see
///   [`platform_supports_suspend_off_cpu`]).
/// - Another error if the platform refused to power the CPU off (e.g. `Err(Status::ACCESS_DENIED)`
///   when firmware runs a Trusted OS on this CPU that cannot move). The CPU did not power off, and
///   it is online with its interrupt and timer state set up again, exactly as after `Ok(())`. Such
///   a refusal is likely permanent, so callers should not retry in a loop.
///
/// While the CPU is off, `mp::hotplug_cpu_mask` refuses to start it, because it is still active in
/// the scheduler.
///
/// # Safety
///
/// The caller must ensure interrupts and preemption are disabled for the duration of the call, that
/// it is pinned to the calling CPU, which must not be the boot CPU, and that the calling thread is
/// a kernel-only thread (no `ThreadDispatcher` / user half, because this routine saves only the
/// minimum required register state) that is not in the middle of running an `mp::sync_exec` task.
/// The caller must also ensure that nothing unplugs the calling CPU (`mp::unplug_cpu*`) or starts
/// it (`platform_start_cpu`) from when this is called until it returns.
///
/// On `arm64`, the resume resets `TTBR0_EL1` to the root lower page table rather than restoring
/// any attached user `VmAspace`, and context switches skip reloading `TTBR0_EL1` when switching to
/// the same `VmAspace` or between a unified `VmAspace` and its paired restricted `VmAspace`
/// (`old_ttbr == ttbr`), so neither the caller nor any thread on the calling CPU using that
/// `VmAspace` (or its paired unified/restricted `VmAspace`) may perform any
/// `TTBR0_EL1`-translated (lower-half) access until `TTBR0_EL1` is reloaded by switching to a
/// `VmAspace` with a different root page table (or none).
#[inline]
pub unsafe fn platform_suspend_off_cpu() -> Result<(), Status> {
    if !platform_supports_suspend_off_cpu() {
        return Err(Status::NOT_SUPPORTED);
    }

    // Tell the scheduler that this CPU is about to stop answering IPIs, so that it stops placing
    // threads here, and tell it again once the CPU is back. Only the thread running on a CPU
    // publishes that CPU's idle state, and the caller has preemption disabled, so nothing else can
    // publish another state for this CPU until this returns.
    let _deep_suspend = ScopedCpuDeepSuspend::enter(curr_cpu_num());

    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: The caller upholds this function's `# Safety` section, which is the same contract
        // as `generic_arm::platform_suspend_off_cpu` (including `TTBR0_EL1` / user `VmAspace`).
        unsafe { crate::generic_arm::platform_suspend_off_cpu() }
    }
    #[cfg(target_arch = "x86_64")]
    {
        crate::platform_pc::power::platform_suspend_off_cpu()
    }
    #[cfg(target_arch = "riscv64")]
    {
        crate::generic_riscv64::platform::platform_suspend_off_cpu()
    }
}

/// Powers on `cpu_id`, which powered itself off with [`platform_suspend_off_cpu`], so that it
/// resumes from where it left off and returns from that call.
///
/// This does not wait for `cpu_id`. On success the CPU has been asked to power on. It is running
/// again once it is back in the online mask (see `mp::is_cpu_online`).
///
/// Returns:
/// - `Ok(())` if the platform accepted the request.
/// - `Err(Status::NOT_SUPPORTED)` if unsupported on this platform.
/// - `Err(Status::INVALID_ARGS)` if `cpu_id` is the boot CPU or not a CPU of this system.
/// - `Err(Status::BAD_STATE)`, without asking the platform to power anything on, if the platform
///   does not report `cpu_id` as off, or if `cpu_id` is off for another reason (e.g. it was
///   unplugged). A caller that is merely too early can wait for [`platform_get_cpu_state`] to
///   report [`PowerCpuState::Off`] and try again.
/// - Another error if the platform cannot report the state of `cpu_id` or rejects the request. In
///   that case `cpu_id` stays powered off. It is still active in the scheduler, so threads on it
///   do not run until a later call succeeds.
///
/// Nothing here detects a CPU that the platform agreed to power on but that never comes back.
///
/// A caller that has powered several CPUs off must wait until the platform reports each of them off
/// (see [`platform_get_cpu_state`]) before it powers any of them on again. On some platforms, a CPU
/// powered on while another one is still powering off may never start, and so may other CPUs
/// powered on at the same time, although this returns `Ok(())` for each of them.
///
/// # Safety
///
/// No other CPU may be resuming `cpu_id` at the same time, and the caller must ensure that nothing
/// unplugs `cpu_id` (`mp::unplug_cpu*`) or starts it (`platform_start_cpu`) during the call.
#[inline]
pub unsafe fn platform_resume_off_cpu(cpu_id: cpu_num_t) -> Result<(), Status> {
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: The caller upholds this function's `# Safety` section, which is the same contract
        // as `generic_arm::platform_resume_off_cpu`.
        unsafe { crate::generic_arm::platform_resume_off_cpu(cpu_id) }
    }
    #[cfg(target_arch = "x86_64")]
    {
        crate::platform_pc::power::platform_resume_off_cpu(cpu_id)
    }
    #[cfg(target_arch = "riscv64")]
    {
        crate::generic_riscv64::platform::platform_resume_off_cpu(cpu_id)
    }
}

/// Makes later calls to [`platform_suspend_off_cpu`] fail with `Status::ACCESS_DENIED` where they
/// would power the CPU off, as if the platform had refused, or stops doing so if `before_refusing`
/// is `None`. `before_refusing` runs at the point where the CPU would power off, on that CPU, with
/// interrupts disabled, and returns whether to refuse: if it returns false, the CPU powers off
/// after all. Has no effect on platforms that do not support [`platform_suspend_off_cpu`].
///
/// For tests only: no firmware we test on refuses to power a CPU off.
#[cfg(ktest)]
pub fn platform_suspend_off_cpu_refuse_for_testing(before_refusing: Option<fn() -> bool>) {
    #[cfg(target_arch = "aarch64")]
    {
        crate::generic_arm::platform_suspend_off_cpu_refuse_for_testing(before_refusing);
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        let _ = before_refusing;
    }
}

/// Queries the current power state of `cpu_id` from the platform layer.
#[inline]
pub fn platform_get_cpu_state(cpu_id: cpu_num_t) -> Result<PowerCpuState, Status> {
    #[cfg(target_arch = "aarch64")]
    {
        crate::generic_arm::platform_get_cpu_state(cpu_id)
    }
    #[cfg(target_arch = "x86_64")]
    {
        crate::platform_pc::platform::platform_get_cpu_state(cpu_id)
    }
    #[cfg(target_arch = "riscv64")]
    {
        crate::generic_riscv64::platform::platform_get_cpu_state(cpu_id)
    }
}

#[inline]
fn platform_specific_halt(
    suggested_action: PlatformHaltAction,
    reason: ZirconCrashReason,
    halt_on_panic: bool,
) -> ! {
    #[cfg(target_arch = "aarch64")]
    {
        crate::generic_arm::platform_specific_halt(suggested_action, reason, halt_on_panic)
    }
    #[cfg(target_arch = "x86_64")]
    {
        crate::platform_pc::power::platform_specific_halt(suggested_action, reason, halt_on_panic)
    }
    #[cfg(target_arch = "riscv64")]
    {
        crate::generic_riscv64::platform::platform_specific_halt(
            suggested_action,
            reason,
            halt_on_panic,
        )
    }
}

/// Common platform halt path. This handles some tasks we always want to make
/// sure we handle before dropping into the common platform specific halt
/// routine.
pub fn platform_halt(suggested_action: PlatformHaltAction, reason: ZirconCrashReason) -> ! {
    // Disable the automatic uptime updating.  We are going to attempt to
    // deliberately halt the system, and we don't want the crashlog to indicate a
    // spontaneous reboot.
    PlatformCrashlog::get().enable_crashlog_uptime_updates(false);

    // We are haling on purpose.  Disable the watchdog (if we have one, and if we
    // can) if we plan to halt instead of instigate a reboot.  If we are going to
    // try to actually reboot, pet the dog one last time to give ourselves the
    // maximum amount of time to arrange our graceful reboot.
    let mut halt_on_panic = BootOptions::get().halt_on_panic;

    // If we are crashing while usermode has suspended the debug UART, there is no
    // way for anyone to interact with the panic shell, and we cannot print
    // anything to the UART.  Rather than silently hanging, reboot so that the
    // crashlog (which will note that the UART was suspended) can be recovered.
    if halt_on_panic && reason != ZirconCrashReason::NoCrash && platform_serial_is_suspended() {
        halt_on_panic = false;
    }

    if halt_on_panic {
        let _ = hw_watchdog_set_enabled(false);
    } else {
        hw_watchdog_pet();
    }

    // Render and stash our crashlog.  crashlog_to_string will decide what should
    // be in the crashlog payload based on the provided crash reason.
    {
        let mut rendered_crashlog_len = 0;
        let crashlog = PlatformCrashlog::get();
        let target = crashlog.get_render_target();
        if target.len() > 0 {
            // SAFETY: `target` was returned by `crashlog.get_render_target()` with
            // `target.len() > 0`, so by `crashlog::Interface`'s safety contract it is non-null,
            // valid for writes of `target.len()` bytes, and unaliased during `platform_halt`.
            let target = unsafe { slice::from_raw_parts_mut(target.cast::<u8>(), target.len()) };
            rendered_crashlog_len = crate::crashlog::crashlog_to_string(target, reason as u32);
        }
        // SAFETY: Called during single-threaded platform halt after
        // `enable_crashlog_uptime_updates(false)` and after rendering to `target` has completed.
        unsafe {
            crashlog.finalize(reason, rendered_crashlog_len);
        }
    }

    // This is a graceful reboot, invalidate the persistent dlog (if we have one)
    // and persistent trace buffer (if we have one) so that we don't attempt to
    // recover it during a reboot.
    if reason == ZirconCrashReason::NoCrash {
        persistent_dlog_invalidate();
        jtrace_invalidate();
    }

    // Flush any pending debug UART output before handing off to the platform
    // halt/reboot/shutdown implementation.
    platform_serial_drain_tx();

    // Finally, fall into the platform specific halt handler.
    platform_specific_halt(suggested_action, reason, halt_on_panic);
}

/// Prepares the platform to print a panic: stops the other CPUs and switches the
/// console to a mode that works without them.
#[inline]
pub fn platform_panic_start() {
    platform_panic_start_with_option(PanicStartHaltOtherCpus::Yes);
}

/// Prepares the platform to print a panic, optionally halting other CPUs.
#[inline]
pub fn platform_panic_start_with_option(option: PanicStartHaltOtherCpus) {
    let halt_other_cpus = matches!(option, PanicStartHaltOtherCpus::Yes);
    #[cfg(target_arch = "aarch64")]
    {
        crate::generic_arm::platform_panic_start(halt_other_cpus);
    }
    #[cfg(target_arch = "x86_64")]
    {
        crate::platform_pc::power::platform_panic_start(halt_other_cpus);
    }
    #[cfg(target_arch = "riscv64")]
    {
        crate::generic_riscv64::platform::platform_panic_start(halt_other_cpus);
    }
}

/// # Safety
///
/// If `argc > 1`, `argv` must be valid for at least 2 elements and `argv[1].arg_str` must be a
/// valid NUL-terminated C string.
#[cfg(console_enabled)]
unsafe extern "C" fn cmd_reboot(argc: c_int, argv: *const CmdArgs, flags: u32) -> c_int {
    let is_panic_shell = (flags & CMD_FLAG_PANIC) != 0;

    // If we are already panicking, don't repeat the first half of `platform_halt`. Instead,
    // just finish the reboot.
    if is_panic_shell {
        platform_specific_halt(
            PlatformHaltAction::Reboot,
            ZirconCrashReason::Panic,
            /*halt_on_panic=*/ false,
        );
        // unreachable
    }

    // SAFETY: The console dispatcher guarantees `argv` is valid for `argc` elements when `argc > 1`
    // and that `arg_str` points to a valid NUL-terminated string.
    if argc > 1 && unsafe { CStr::from_ptr((*argv.add(1)).arg_str) } == c"bootloader" {
        dprintf!(INFO, "rebooting to the bootloader . . .\n");
        platform_halt(PlatformHaltAction::RebootBootloader, ZirconCrashReason::NoCrash);
        // unreachable
    }
    platform_halt(PlatformHaltAction::Reboot, ZirconCrashReason::NoCrash);
}

#[cfg(console_enabled)]
static_command!(
    CMD_REBOOT,
    c"reboot".as_ptr(),
    c"reboot the system".as_ptr(),
    cmd_reboot,
    CMD_AVAIL_ALWAYS
);
