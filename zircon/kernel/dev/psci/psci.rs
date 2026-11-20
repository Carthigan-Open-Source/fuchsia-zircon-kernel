// Copyright 2017 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! The Arm Power State Coordination Interface (PSCI) driver: CPU on/off, CPU and system suspend,
//! and system off/reset through the firmware.
//!
//! Currently these routines assume CPU topologies that are described only in AFF0 and AFF1. If a
//! system is architected such that AFF2 or AFF3 are non-zero then this code will need to be
//! revisited.

use crate::arch_rs::arm64::smccc::{arm_smccc_hvc, arm_smccc_smc};
use crate::arch_rs::arm64::{
    arch_curr_cpu_num, arm64_get_boot_el, arm64_secondary_resume_start_paddr,
};
use crate::arch_rs::ints_disabled;
use crate::counters;
use crate::pdev_power::{PdevPowerOps, PowerCpuState, PowerRebootFlags, pdev_register_power};
use core::cell::UnsafeCell;
use debug::{dprintf, ltrace_entry, ltracef};
use zbi::{ArmPsciCpuSuspendStateFlags, DcfgArmPsciCpuSuspendState, DcfgArmPsciDriver};
use zx_status::Status;

const LOCAL_TRACE: u32 = 0;

// Known PSCI calls as of PSCI 1.2, Document DEN0022E, and SMCCC version discovery, generated from
// <dev/psci.h>.
use psci_bindings::{
    PSCI64_AFFINITY_INFO, PSCI64_CPU_DEFAULT_SUSPEND, PSCI64_CPU_FREEZE, PSCI64_CPU_OFF,
    PSCI64_CPU_ON, PSCI64_CPU_SUSPEND, PSCI64_MEM_PROTECT, PSCI64_MEM_PROTECT_RANGE,
    PSCI64_MIGRATE, PSCI64_MIGRATE_INFO_TYPE, PSCI64_MIGRATE_INFO_UP_CPU, PSCI64_NODE_HW_STATE,
    PSCI64_PSCI_FEATURES, PSCI64_PSCI_SET_SUSPEND_MODE, PSCI64_PSCI_STAT_COUNT,
    PSCI64_PSCI_STAT_RESIDENCY, PSCI64_PSCI_VERSION, PSCI64_SMCCC_VERSION, PSCI64_SYSTEM_OFF,
    PSCI64_SYSTEM_RESET, PSCI64_SYSTEM_RESET2, PSCI64_SYSTEM_SUSPEND,
};

// See section 5.2.2 of "Arm Power State Coordination Interface", DEN0022F.b.
//
// The PSCI return values from <dev/psci.h>, widened to the `i64` that PSCI calls return. bindgen
// types these macros as `u32` (`PSCI_SUCCESS`) or `i32` (the negative errors), and `match`
// patterns cannot convert, so these consts widen them losslessly with `as`.

/// PSCI call succeeded.
const PSCI_SUCCESS: i64 = psci_bindings::PSCI_SUCCESS as i64;
/// Operation is not implemented or not supported.
const PSCI_NOT_SUPPORTED: i64 = psci_bindings::PSCI_NOT_SUPPORTED as i64;
/// One or more arguments to the PSCI call are invalid.
const PSCI_INVALID_PARAMETERS: i64 = psci_bindings::PSCI_INVALID_PARAMETERS as i64;
/// Operation is not permitted in the current system state.
const PSCI_DENIED: i64 = psci_bindings::PSCI_DENIED as i64;
/// Target CPU or power domain is already powered on.
const PSCI_ALREADY_ON: i64 = psci_bindings::PSCI_ALREADY_ON as i64;
/// A `CPU_ON` request for the target CPU is already in progress.
const PSCI_ON_PENDING: i64 = psci_bindings::PSCI_ON_PENDING as i64;
/// Internal error in the PSCI implementation.
const PSCI_INTERNAL_FAILURE: i64 = psci_bindings::PSCI_INTERNAL_FAILURE as i64;
/// Target core is not present (e.g., for `MIGRATE`).
const PSCI_NOT_PRESENT: i64 = psci_bindings::PSCI_NOT_PRESENT as i64;
/// Target core is disabled and cannot be powered on.
const PSCI_DISABLED: i64 = psci_bindings::PSCI_DISABLED as i64;
/// Entry point address is invalid.
const PSCI_INVALID_ADDRESS: i64 = psci_bindings::PSCI_INVALID_ADDRESS as i64;

zr::static_assert!(core::mem::size_of::<DcfgArmPsciDriver>() == 104);
zr::static_assert!(core::mem::align_of::<DcfgArmPsciDriver>() == 8);
zr::static_assert!(core::mem::size_of::<DcfgArmPsciCpuSuspendState>() == 32);
zr::static_assert!(core::mem::align_of::<DcfgArmPsciCpuSuspendState>() == 8);

// The number of PSCI CPU_SUSPEND calls that completed successfully and resulted in a powered down
// state.
counters::define_kcounter!(
    COUNTER_PSCI_CPU_SUSPEND_POWERED_DOWN,
    "psci.cpu_suspend.ok.powered_down",
    Sum
);

// The number of PSCI CPU_SUSPEND calls that completed successfully, but where state was retained
// (i.e. did not reach a powered down state for whatever reason).
counters::define_kcounter!(COUNTER_PSCI_CPU_SUSPEND_RETAINED, "psci.cpu_suspend.ok.retained", Sum);

// The number of PSCI CPU_SUSPEND calls that failed with PSCI_INVALID_PARAMETERS.
counters::define_kcounter!(
    COUNTER_PSCI_CPU_SUSPEND_INVALID_PARAMETERS,
    "psci.cpu_suspend.invalid_parameters",
    Sum
);

// The number of PSCI CPU_SUSPEND calls that failed with PSCI_DENIED.
counters::define_kcounter!(COUNTER_PSCI_CPU_SUSPEND_DENIED, "psci.cpu_suspend.psci_denied", Sum);

// The number of PSCI SYSTEM_SUSPEND calls that completed successfully and resulted in a powered
// down state.
counters::define_kcounter!(
    COUNTER_PSCI_SYSTEM_SUSPEND_POWERED_DOWN,
    "psci.system_suspend.ok.powered_down",
    Sum
);

// The number of PSCI SYSTEM_SUSPEND calls that completed successfully, but where state was retained
// (i.e. did not reach a powered down state for whatever reason).
counters::define_kcounter!(
    COUNTER_PSCI_SYSTEM_SUSPEND_RETAINED,
    "psci.system_suspend.ok.retained",
    Sum
);

// The number of PSCI SYSTEM_SUSPEND calls that failed with PSCI_INVALID_PARAMETERS.
counters::define_kcounter!(
    COUNTER_PSCI_SYSTEM_SUSPEND_INVALID_PARAMETERS,
    "psci.system_suspend.invalid_parameters",
    Sum
);

// The number of PSCI SYSTEM_SUSPEND calls that failed with PSCI_DENIED.
counters::define_kcounter!(
    COUNTER_PSCI_SYSTEM_SUSPEND_DENIED,
    "psci.system_suspend.psci_denied",
    Sum
);

// The number of PSCI SYSTEM_SUSPEND calls that failed with PSCI_ALREADY_ON.
counters::define_kcounter!(
    COUNTER_PSCI_SYSTEM_SUSPEND_ALREADY_ON,
    "psci.system_suspend.already_on",
    Sum
);

/// Specifies which power_state format is used by this PSCI implementation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PowerStateFormat {
    Unknown,
    /// Section 5.4.2.1 of "Arm Power State Coordination Interface", DEN0022F.b.
    Original,
    /// Section 5.4.2.2 of "Arm Power State Coordination Interface", DEN0022F.b.
    Extended,
}

/// Returns true iff `power_state` is a "powerdown" power_state (as opposed to a standby or
/// retention state) under `power_state_format`.
fn psci_is_powerdown_power_state(power_state_format: PowerStateFormat, power_state: u32) -> bool {
    match power_state_format {
        // In the original format, StateType is bit-16. If StateType is 1, it's a powerdown state.
        PowerStateFormat::Original => (power_state & (1 << 16)) != 0,
        // In the extended format, StateType is bit-30.
        PowerStateFormat::Extended => (power_state & (1 << 30)) != 0,
        format => panic!("unknown power_state_format {}", format as u32),
    }
}

/// Represents a power state that can be used with the PSCI CPU_SUSPEND call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CpuSuspendPowerState {
    /// The value to pass to a PSCI CPU_SUSPEND call.
    value: u32,
    /// Whether this value is a powerdown state or not.
    is_powerdown_state: bool,
}

/// Stores the power state values to be used with PSCI CPU_SUSPEND, organized by the scope they
/// target.
#[derive(Clone, Copy, Debug)]
struct CpuSuspendPowerStates {
    /// Contains a power state value targeting the calling CPU or `None` if not supported.
    target_cpu: Option<CpuSuspendPowerState>,

    /// Optionally contains a power state value targeting the enclosing power domain (think cluster
    /// or whole system). Will only contain a value if `target_cpu` contains a value.
    target_power_domain: Option<CpuSuspendPowerState>,
}

/// Configuration and probed capabilities of the PSCI driver.
///
/// Written once by [`psci_init`] during single-CPU early boot with interrupts disabled before
/// secondary CPUs start, and read-only thereafter. Boards without a PSCI driver never call
/// `psci_init` and retain [`PsciState::DEFAULT`].
#[derive(Clone, Copy)]
struct PsciState {
    psci_set_suspend_mode_supported: bool,
    psci_system_suspend_supported: bool,
    shutdown_args: [u64; 3],
    reboot_args: [u64; 3],
    reboot_bootloader_args: [u64; 3],
    reboot_recovery_args: [u64; 3],
    reset_command: u32,
    power_state_format: PowerStateFormat,
    power_states: CpuSuspendPowerStates,
    /// The routine used to issue PSCI calls.
    // Safety invariant: `psci_hvc_call` is stored only when `arm64_get_boot_el() < 2` (so every
    // CPU runs at EL1).
    do_psci_call: PsciCallProc,
}

impl PsciState {
    /// Initial driver state before [`psci_init`] runs: SMC conduit, `PSCI64_SYSTEM_RESET` with
    /// zeroed reboot/shutdown arguments, and no optional suspend capabilities enabled.
    const DEFAULT: Self = Self {
        psci_set_suspend_mode_supported: false,
        psci_system_suspend_supported: false,
        shutdown_args: [0, 0, 0],
        reboot_args: [0, 0, 0],
        reboot_bootloader_args: [0, 0, 0],
        reboot_recovery_args: [0, 0, 0],
        reset_command: PSCI64_SYSTEM_RESET,
        power_state_format: PowerStateFormat::Unknown,
        power_states: CpuSuspendPowerStates { target_cpu: None, target_power_domain: None },
        do_psci_call: psci_smc_call,
    };
}

// TODO(https://fxbug.dev/540178114): Use the shared `zr` type for boot-initialized statics once
// `BootInitCell`, `BootStatic`, `BootGlobal`, and `BootCell` are consolidated.
/// Static storage initialized to a default value at compile time, written at most once during
/// single-CPU early boot by [`psci_init`] with interrupts disabled before secondary CPUs are
/// started, and read-only thereafter.
#[repr(transparent)]
struct BootInitCell<T>(UnsafeCell<T>);

impl<T> BootInitCell<T> {
    const fn new(val: T) -> Self {
        Self(UnsafeCell::new(val))
    }

    #[inline]
    const fn as_ptr(&self) -> *mut T {
        self.0.get()
    }
}

// SAFETY: `BootInitCell<T>` is module-private and `as_ptr` only returns a raw pointer without
// dereferencing it, so safe code cannot perform unsynchronized reads or writes through
// `&BootInitCell<T>`. Every dereference in this module is either the single-CPU boot-time write by
// `psci_init` (with interrupts disabled before secondary CPUs start) or a by-value read through
// `state()` that cannot execute concurrently with that write. `T: Send + Sync` permits values
// written on the boot CPU to be copied and shared across CPUs.
unsafe impl<T: Send + Sync> Sync for BootInitCell<T> {}

/// The PSCI driver state. See [`PsciState`].
static PSCI_STATE: BootInitCell<PsciState> = BootInitCell::new(PsciState::DEFAULT);

/// Returns a copy of the PSCI driver state.
fn state() -> PsciState {
    // SAFETY: `PSCI_STATE` is statically initialized to `PsciState::DEFAULT` and written at most
    // once by `psci_init` on the boot CPU with interrupts disabled before secondary CPUs start
    // (`lk_main -> platform_early_init -> PlatformDriverHandoffEarly -> PsciInit -> rust_psci_init
    // -> psci_init`). `psci_init` builds its state on the stack and performs a single store without
    // calling `state()`, and no reference to `PSCI_STATE` is ever formed, so no write can race
    // with or alias this by-value read.
    unsafe { *PSCI_STATE.as_ptr() }
}

fn psci_status_to_zx_status(psci_result: u64) -> Result<(), Status> {
    let status = psci_result as i64;
    match status {
        PSCI_SUCCESS => Ok(()),
        PSCI_NOT_SUPPORTED | PSCI_DISABLED => Err(Status::NOT_SUPPORTED),
        PSCI_INVALID_PARAMETERS => Err(Status::INVALID_ARGS),
        PSCI_INVALID_ADDRESS => Err(Status::OUT_OF_RANGE),
        PSCI_DENIED => Err(Status::ACCESS_DENIED),
        PSCI_ALREADY_ON => Err(Status::BAD_STATE),
        PSCI_ON_PENDING => Err(Status::SHOULD_WAIT),
        PSCI_INTERNAL_FAILURE => Err(Status::INTERNAL),
        PSCI_NOT_PRESENT => Err(Status::NOT_FOUND),
        _ => Err(Status::BAD_STATE),
    }
}

/// Issues a PSCI call via the SMC conduit.
///
/// # Safety
///
/// The caller must ensure that `function` and `arg0..=arg2` conform to the ARM SMCCC / PSCI
/// specification and that executing the call at EL3 preserves Rust memory safety.
unsafe extern "C" fn psci_smc_call(function: u32, arg0: u64, arg1: u64, arg2: u64) -> u64 {
    ltracef!("0x{:x} 0x{:x} 0x{:x} 0x{:x}\n", function, arg0, arg1, arg2);
    arm_smccc_smc(function, arg0, arg1, arg2, 0, 0, 0, 0).x0
}

/// Issues a PSCI call via the HVC conduit.
///
/// # Safety
///
/// The caller must ensure that:
/// - The calling CPU is executing at EL1 (`CurrentEL.EL == 1`).
/// - `function` and `arg0..=arg2` conform to the ARM SMCCC / PSCI specification and executing the
///   call at the hypervisor level preserves Rust memory safety.
unsafe extern "C" fn psci_hvc_call(function: u32, arg0: u64, arg1: u64, arg2: u64) -> u64 {
    // SAFETY: The caller guarantees `CurrentEL.EL == 1` and that `function` and `arg0..=arg2`
    // (with remaining parameter registers zeroed) are SMCCC-conformant and safe to execute at the
    // hypervisor level.
    unsafe { arm_smccc_hvc(function, arg0, arg1, arg2, 0, 0, 0, 0).x0 }
}

/// A routine that issues a PSCI call: `psci_smc_call` or `psci_hvc_call`.
type PsciCallProc = unsafe extern "C" fn(u32, u64, u64, u64) -> u64;

/// Issues a PSCI call through the conduit selected by `psci_init`.
///
/// # Safety
///
/// The caller must ensure that `function` and `arg0..=arg2` conform to the ARM SMCCC / PSCI
/// specification and that executing the call through the configured firmware conduit preserves
/// Rust memory safety (for example, `PSCI64_CPU_ON` must pass a valid kernel entry point and
/// context; raw calls from the `psci` debug console command are operator-authorized).
unsafe fn do_psci_call(function: u32, arg0: u64, arg1: u64, arg2: u64) -> u64 {
    // SAFETY: By `PsciState::do_psci_call`'s safety invariant, `psci_hvc_call` is installed only
    // when `arm64_get_boot_el() < 2`, in which case every CPU enters the kernel at EL1 via
    // `ArmDropToEl1` (`CurrentEL.EL == 1`). The caller guarantees that `function` and `arg0..=arg2`
    // are SMCCC/PSCI-conformant and safe for firmware to execute.
    unsafe { (state().do_psci_call)(function, arg0, arg1, arg2) }
}

/// Parse and print `config`, returning the parsed CPU_SUSPEND power states.
fn parse_cpu_suspend_power_states(
    power_state_format: PowerStateFormat,
    config: &[DcfgArmPsciCpuSuspendState],
) -> CpuSuspendPowerStates {
    debug_assert!(power_state_format != PowerStateFormat::Unknown);

    let mut power_states = CpuSuspendPowerStates { target_cpu: None, target_power_domain: None };

    if config.is_empty() {
        dprintf!(INFO, "PSCI power_states: none\n");
        return power_states;
    }

    const KNOWN_FLAGS: u32 = ArmPsciCpuSuspendStateFlags::LOCAL_TIMER_STOPS.bits()
        | ArmPsciCpuSuspendStateFlags::TARGETS_POWER_DOMAIN.bits();

    dprintf!(
        INFO,
        "PSCI power_state format: {}\n",
        if power_state_format == PowerStateFormat::Original { "original" } else { "extended" }
    );
    dprintf!(INFO, "PSCI power_states:\n");

    // Iterate over every element. The elements are in no particular order. The last-one-wins
    // behavior of this loop is somewhat arbitrary.
    for elem in config {
        let flags = elem.flags.bits();
        // Ignore any power state that contains flags we don't know about as they may indicate a
        // requirement that must be met before invoking that power state.
        let skip = (flags & !KNOWN_FLAGS) != 0;

        let is_powerdown_state =
            psci_is_powerdown_power_state(power_state_format, elem.power_state);
        dprintf!(
            INFO,
            "  id=0x{:x}, power_state=0x{:x}, flags=0x{:x}, powerdown={}{}\n",
            elem.id,
            elem.power_state,
            flags,
            u8::from(is_powerdown_state),
            if skip { " SKIPPED" } else { "" }
        );
        dprintf!(
            INFO,
            "    entry_latency_us={}, exit_latency_us={}, min_residency_us={}, cpu_mask=0x{:x}\n",
            elem.entry_latency_us,
            elem.exit_latency_us,
            elem.min_residency_us,
            elem.cpu_mask
        );

        if skip {
            continue;
        }

        let power_state = CpuSuspendPowerState { value: elem.power_state, is_powerdown_state };
        if (flags & ArmPsciCpuSuspendStateFlags::TARGETS_POWER_DOMAIN.bits()) == 0 {
            power_states.target_cpu = Some(power_state);
        } else {
            power_states.target_power_domain = Some(power_state);
        }
    }

    power_states
}

/// Holds register state to be saved/restored across a suspend/resume cycle.
///
/// Must be kept in sync with `psci_do_suspend`, `psci_do_system_suspend`, and `psci_do_resume`.
///
/// Layout (see save_resume_context in psci-suspend.S):
///   regs[0..13]:  daif, sctlr_el1, tcr_el1, vbar_el1, mdscr_el1, cpacr_el1,
///                 osdlr_el1, sp, sp_el0, contextidr_el1, tpidr_el1,
///                 tpidrro_el0, tpidr_el0, zcr_el1
///   regs[14..25]: x18-x29
///   regs[26]:     lr
///   regs[27]:     PSTATE.PAN
///   regs[28]:     vtcr_el2 (when running in EL2)
///   regs[29]:     unused (padding)
#[repr(C)]
#[derive(Debug, Default)]
struct PsciCpuResumeContext {
    regs: [u64; 2 * 15],
}

zr::static_assert!(core::mem::size_of::<PsciCpuResumeContext>() == 240);
zr::static_assert!(core::mem::align_of::<PsciCpuResumeContext>() == 8);

unsafe extern "C" {
    /// Saves register state in `context`, then issues a `PSCI64_CPU_SUSPEND` call using
    /// `psci_call`, passing along the supplied `power_state`, `entry`, and `context` arguments.
    ///
    /// This function is designed to work with `psci_do_resume` and `arm64_secondary_resume_start`.
    ///
    /// In all cases, this function will always appear to return to its caller. Depending on the
    /// PSCI implementation and the conditions, it may do so directly, or in the case of a
    /// successful CPU_SUSPEND, it may do so via `arm64_secondary_resume_start` and
    /// `psci_do_resume`.
    ///
    /// If the return value is less than or equal to zero, then control did not branch to `entry`
    /// and the return value should be interpreted as a PSCI return value (see section 5.4.5 of
    /// DEN0022F.b):
    ///
    ///   PSCI_SUCCESS - The CPU_SUSPEND call succeeded. However, the CPU did not reach a powerdown
    ///   state because of a pending interrupt, or simply because the requested `power_state` is
    ///   not a powerdown state.
    ///
    ///   PSCI_INVALID_PARAMETERS - The `power_state` is invalid, or a low-power state was
    ///   requested for a higher-than-core-level topology node (e.g. cluster) and at least one of
    ///   the children in that node is in a local low-power state that is incompatible with the
    ///   request.
    ///
    ///   PSCI_DENIED - A low-power state is requested for a higher-than-core-level topology node
    ///   (e.g. cluster) and all the cores that are in an incompatible state with the request are
    ///   running, as opposed to being in a low-power state.
    ///
    ///   PSCI_INVALID_ADDRESS - `entry` is not a valid physical address.
    ///
    /// If the return value is greater than zero, then the CPU did in fact suspend and resume
    /// execution at `entry` before returning to the caller.
    ///
    /// Implemented in assembly.
    ///
    /// # Safety
    ///
    /// The caller must meet the requirements of [`psci_cpu_suspend`], and:
    ///
    /// - `psci_call` must be a valid PSCI conduit (`psci_smc_call` or `psci_hvc_call`, as selected
    ///   by `psci_init`).
    /// - `entry` must be the physical address of `arm64_secondary_resume_start`.
    /// - `context` must be valid for writes for the duration of the call, and must stay valid for
    ///   reads until `psci_do_resume` has restored the CPU state from it on the resume path (that
    ///   is, until this function returns, by either path).
    fn psci_do_suspend(
        psci_call: PsciCallProc,
        power_state: u32,
        entry: u64,
        context: *mut PsciCpuResumeContext,
    ) -> i64;

    /// Like `psci_do_suspend`, but issues PSCI SYSTEM_SUSPEND (entry, context) rather than
    /// CPU_SUSPEND. The return value is interpreted the same way: if it is greater than zero, the
    /// system did in fact suspend and the calling CPU resumed execution at `entry` before
    /// returning to the caller.
    ///
    /// Implemented in assembly.
    ///
    /// # Safety
    ///
    /// The caller must meet the requirements of [`psci_system_suspend`], and:
    ///
    /// - `psci_call` must be a valid PSCI conduit (`psci_smc_call` or `psci_hvc_call`, as selected
    ///   by `psci_init`).
    /// - `entry` must be the physical address of `arm64_secondary_resume_start`.
    /// - `context` must be valid for writes for the duration of the call, and must stay valid for
    ///   reads until `psci_do_resume` has restored the CPU state from it on the resume path (that
    ///   is, until this function returns, by either path).
    fn psci_do_system_suspend(
        psci_call: PsciCallProc,
        entry: u64,
        context: *mut PsciCpuResumeContext,
    ) -> i64;
}

/// Powers off the system. Only returns if the call fails.
pub extern "C" fn psci_system_off() -> Result<(), Status> {
    let [arg0, arg1, arg2] = state().shutdown_args;
    // SAFETY: `PSCI64_SYSTEM_OFF` with ZBI-configured `shutdown_args` either shuts down the system
    // without returning or returns a PSCI status code.
    psci_status_to_zx_status(unsafe { do_psci_call(PSCI64_SYSTEM_OFF, arg0, arg1, arg2) })
}

/// Returns the PSCI version, with the major version in bits 16-31 and the minor version in bits
/// 0-15.
pub fn psci_get_version() -> u32 {
    // SAFETY: `PSCI64_PSCI_VERSION` is a read-only PSCI query taking no arguments.
    unsafe { do_psci_call(PSCI64_PSCI_VERSION, 0, 0, 0) as u32 }
}

/// Powers down the calling cpu - only returns if call fails.
pub extern "C" fn psci_cpu_off() -> Result<(), Status> {
    // SAFETY: `PSCI64_CPU_OFF` takes no arguments and either powers down the calling CPU without
    // returning or returns a PSCI error code.
    psci_status_to_zx_status(unsafe { do_psci_call(PSCI64_CPU_OFF, 0, 0, 0) })
}

/// Powers on the CPU whose MPIDR is `mpid`, starting it at physical address `entry` with
/// `context`.
///
/// # Safety
///
/// The caller must ensure that:
/// - `entry` is the physical address of a valid kernel CPU entry point (e.g.
///   `arm64_secondary_start_paddr()`) that accepts `context` in `x0`.
/// - `context` is valid for that entry point (e.g. a bootstrap stack created by
///   `arm64_create_secondary_stack` for the target CPU).
/// - `mpid` does not name a CPU that is currently executing kernel code in an incompatible state.
pub unsafe fn psci_cpu_on(mpid: u64, entry: u64, context: u64) -> Result<(), Status> {
    ltracef!("CPU_ON mpid {:#x}, entry {:#x}\n", mpid, entry);
    // SAFETY: The caller guarantees that `entry`, `context`, and `mpid` satisfy `PSCI64_CPU_ON`'s
    // requirements so firmware starts the target CPU cleanly into valid kernel code.
    psci_status_to_zx_status(unsafe { do_psci_call(PSCI64_CPU_ON, mpid, entry, context) })
}

/// The `PdevPowerOps::cpu_on` entry point for [`psci_cpu_on`].
extern "C" fn psci_cpu_on_op(mpid: u64, entry: u64, context: u64) -> Result<(), Status> {
    // SAFETY: `PdevPowerOps::cpu_on` callers (via `power_cpu_on`) supply the kernel secondary
    // entry physical address and bootstrap context (or operator-authorized console arguments).
    unsafe { psci_cpu_on(mpid, entry, context) }
}

/// Specifies whether a requested power state can target more than the calling CPU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PsciCpuSuspendMaxScope {
    CpuOnly,
    CpuAndMore,
}

/// Returns an appropriate power_state value to be used with [`psci_cpu_suspend`].
///
/// `scope` specifies the maximum topological scope that the selected power state is allowed to
/// target.
///
/// `last` indicates whether the calling CPU is the last one to enter suspend.
///
/// # Panics
///
/// If it selects the power state targeting the calling CPU and none was configured, which is when
/// [`psci_is_cpu_suspend_supported`] returns false.
pub fn psci_select_cpu_suspend_power_state(scope: PsciCpuSuspendMaxScope, last: bool) -> u32 {
    if scope == PsciCpuSuspendMaxScope::CpuAndMore
        && last
        && let Some(power_state) = state().power_states.target_power_domain
    {
        return power_state.value;
    }
    let target_cpu = state().power_states.target_cpu;
    debug_assert!(target_cpu.is_some());
    target_cpu.expect("no CPU_SUSPEND power_state targets the calling CPU").value
}

/// Returns true if a [`psci_cpu_suspend`] might result in a powerdown event for the calling CPU.
/// This function allows callers to skip saving/restoring some CPU state in the case where the
/// suspend operation will not powerdown the calling CPU.
pub fn psci_might_powerdown() -> bool {
    let power_states = state().power_states;
    power_states.target_cpu.is_some_and(|s| s.is_powerdown_state)
        || power_states.target_power_domain.is_some_and(|s| s.is_powerdown_state)
}

/// Whether or not the CPU powered down (lost state) during a CPU_SUSPEND operation. See
/// [`psci_cpu_suspend`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CpuPoweredDown {
    No,
    Yes,
}

/// Enters a PSCI CPU_SUSPEND state on the calling CPU.
///
/// `power_state` specifies the power state to enter. See also
/// [`psci_select_cpu_suspend_power_state`].
///
/// On success, returns either `CpuPoweredDown::No` or `CpuPoweredDown::Yes`, depending on whether
/// the CPU actually powered down during the operation.
///
/// Returns `Status::NOT_SUPPORTED` if CPU_SUSPEND is not supported on this platform.
///
/// Returns `Status::INVALID_ARGS` if the requested power_state is invalid, or a low-power state
/// was requested for a higher-than-core-level topology node (e.g. cluster) and at least one of the
/// children in that node is in a local low-power state that is incompatible with the request. This
/// is a "normal" error that callers must be prepared to handle.
///
/// Returns `Status::ACCESS_DENIED` if a low-power state was requested for a higher-than-core-level
/// topology node (e.g. cluster) and all the cores that are in an incompatible state with the
/// request are running, as opposed to being in a low-power state. This is a "normal" error that
/// callers must be prepared to handle (typically with a retry).
///
/// # Panics
///
/// If PSCI returns any result other than PSCI_SUCCESS, PSCI_INVALID_PARAMETERS, PSCI_DENIED, or a
/// positive value (e.g. PSCI_INVALID_ADDRESS or PSCI_NOT_SUPPORTED).
///
/// # Safety
///
/// Prior to calling, interrupts must be disabled, preemption must be disabled, and the caller must
/// be pinned to the calling CPU.
///
/// The calling thread must be a kernel-only thread. Because this routine saves only the minimum
/// required register state, it is an error to call this function on a thread that has a "user
/// half" (ThreadDispatcher).
pub unsafe fn psci_cpu_suspend(power_state: u32) -> Result<CpuPoweredDown, Status> {
    ltrace_entry!();

    debug_assert!(ints_disabled());

    if !psci_is_cpu_suspend_supported() {
        return Err(Status::NOT_SUPPORTED);
    }

    let entry_pa = u64::from(arm64_secondary_resume_start_paddr());
    let mut context = PsciCpuResumeContext::default();
    let psci_call = state().do_psci_call;

    ltracef!(
        "cpu {}, psci_call_routine 0x{:x}, power_state 0x{:x}, entry 0x{:x}, context {:p}\n",
        arch_curr_cpu_num(),
        (psci_call as *const ()).addr(),
        power_state,
        entry_pa,
        &context
    );
    // SAFETY: The caller meets `psci_cpu_suspend`'s requirements. `psci_call` is the conduit
    // `psci_init` selected, `entry_pa` relies on the safety-usable invariant of
    // `arm64_secondary_resume_start_paddr`, and `context` is a local of this frame, live until
    // `psci_do_suspend` returns on either path.
    let result = unsafe { psci_do_suspend(psci_call, power_state, entry_pa, &raw mut context) };

    if result > 0 {
        // We took the "long way" and restored CPU context from a powerdown state.
        COUNTER_PSCI_CPU_SUSPEND_POWERED_DOWN.add(1);
        return Ok(CpuPoweredDown::Yes);
    }

    match result {
        PSCI_SUCCESS => {
            COUNTER_PSCI_CPU_SUSPEND_RETAINED.add(1);
            Ok(CpuPoweredDown::No)
        }
        PSCI_INVALID_PARAMETERS => {
            COUNTER_PSCI_CPU_SUSPEND_INVALID_PARAMETERS.add(1);
            Err(Status::INVALID_ARGS)
        }
        PSCI_DENIED => {
            COUNTER_PSCI_CPU_SUSPEND_DENIED.add(1);
            Err(Status::ACCESS_DENIED)
        }
        _ => panic!(
            "cpu {}, psci_call_routine 0x{:x}, power_state 0x{:x}, entry 0x{:x}, context {:p}, \
             result {}",
            arch_curr_cpu_num(),
            (psci_call as *const ()).addr(),
            power_state,
            entry_pa,
            &context,
            result
        ),
    }
}

/// Enters a PSCI SYSTEM_SUSPEND state.
///
/// Only the calling CPU's register state is saved and restored (as for [`psci_cpu_suspend`]). Any
/// system-level state which may be lost while the system is suspended (e.g. interrupt controller
/// distributor state, or peripheral state) is the caller's responsibility.
///
/// Returns `Ok(())` if the call succeeded. Note that this does not necessarily mean that the
/// system actually suspended; PSCI implementations may return success without suspending (e.g.
/// Trusted Firmware-A does so when an interrupt is pending).
///
/// Returns `Status::NOT_SUPPORTED` if SYSTEM_SUSPEND is not supported on this platform.
///
/// Returns `Status::INVALID_ARGS` if the parameters were rejected by PSCI.
///
/// Returns `Status::ACCESS_DENIED` if the request was denied by PSCI. Note that some PSCI
/// implementations (e.g. Trusted Firmware-A) return PSCI_DENIED, not PSCI_ALREADY_ON, if another
/// CPU is still powered on.
///
/// Returns `Status::BAD_STATE` if PSCI reported that another CPU was still powered on
/// (PSCI_ALREADY_ON).
///
/// Panics if PSCI reports any other error (e.g. PSCI_INVALID_ADDRESS, which would indicate a
/// kernel bug).
///
/// TODO(https://fxbug.dev/568438295): Determine whether GIC distributor state must be saved and
/// restored by the caller on platforms which lose it during SYSTEM_SUSPEND.
///
/// # Safety
///
/// Prior to calling, all other CPUs must be powered off, interrupts must be disabled, preemption
/// must be disabled, and the caller must be running on the boot CPU.
///
/// The calling thread must be a kernel-only thread. Because this routine saves only the minimum
/// required register state, it is an error to call this function on a thread that has a "user
/// half" (ThreadDispatcher).
pub unsafe fn psci_system_suspend() -> Result<(), Status> {
    ltrace_entry!();

    debug_assert!(ints_disabled());

    if !psci_is_system_suspend_supported() {
        return Err(Status::NOT_SUPPORTED);
    }

    let entry_pa = u64::from(arm64_secondary_resume_start_paddr());
    let mut context = PsciCpuResumeContext::default();
    let psci_call = state().do_psci_call;

    ltracef!(
        "cpu {}, psci_call_routine 0x{:x}, entry 0x{:x}, context {:p}\n",
        arch_curr_cpu_num(),
        (psci_call as *const ()).addr(),
        entry_pa,
        &context
    );
    // SAFETY: The caller meets `psci_system_suspend`'s requirements. `psci_call` is the conduit
    // `psci_init` selected, `entry_pa` relies on the safety-usable invariant of
    // `arm64_secondary_resume_start_paddr`, and `context` is a local of this frame, live until
    // `psci_do_system_suspend` returns on either path.
    let result = unsafe { psci_do_system_suspend(psci_call, entry_pa, &raw mut context) };

    if result > 0 {
        // We took the "long way" and restored CPU context from a powerdown state.
        COUNTER_PSCI_SYSTEM_SUSPEND_POWERED_DOWN.add(1);
        return Ok(());
    }

    match result {
        PSCI_SUCCESS => {
            COUNTER_PSCI_SYSTEM_SUSPEND_RETAINED.add(1);
            Ok(())
        }
        PSCI_INVALID_PARAMETERS => {
            COUNTER_PSCI_SYSTEM_SUSPEND_INVALID_PARAMETERS.add(1);
            Err(Status::INVALID_ARGS)
        }
        PSCI_DENIED => {
            COUNTER_PSCI_SYSTEM_SUSPEND_DENIED.add(1);
            Err(Status::ACCESS_DENIED)
        }
        PSCI_ALREADY_ON => {
            COUNTER_PSCI_SYSTEM_SUSPEND_ALREADY_ON.add(1);
            Err(Status::BAD_STATE)
        }
        // Any other result (e.g. PSCI_INVALID_ADDRESS, if `entry_pa` were bad) indicates a kernel
        // bug, so deliberately panic rather than return an error.
        _ => panic!(
            "cpu {}, psci_call_routine 0x{:x}, entry 0x{:x}, context {:p}, result {}",
            arch_curr_cpu_num(),
            (psci_call as *const ()).addr(),
            entry_pa,
            &context,
            result
        ),
    }
}

/// Returns the PSCI AFFINITY_INFO of the CPU whose MPIDR is `mpid`: 0 if it is on, 1 if it is
/// off, 2 if it is pending on, or a negative PSCI error.
fn psci_get_affinity_info(mpid: u64) -> i64 {
    // SAFETY: `PSCI64_AFFINITY_INFO` is a read-only PSCI query for `mpid` at lowest affinity level.
    unsafe { do_psci_call(PSCI64_AFFINITY_INFO, mpid, 0, 0) as i64 }
}

/// Returns the power state of the CPU whose MPIDR is `mpid`.
pub fn psci_get_cpu_state(mpid: u64) -> Result<PowerCpuState, Status> {
    let aff_info = psci_get_affinity_info(mpid);
    match aff_info {
        0 => Ok(PowerCpuState::On),
        1 => Ok(PowerCpuState::Off),
        2 => Ok(PowerCpuState::OnPending),
        _ => psci_status_to_zx_status(aff_info as u64).and(Err(Status::BAD_STATE)),
    }
}

/// The `PdevPowerOps::get_cpu_state` entry point for [`psci_get_cpu_state`].
extern "C" fn psci_get_cpu_state_op(
    mpid: u64,
    out_state: *mut PowerCpuState,
) -> Result<(), Status> {
    if out_state.is_null() {
        return Err(Status::INVALID_ARGS);
    }
    let state = psci_get_cpu_state(mpid)?;
    // SAFETY: `out_state` was checked non-null above, and `PdevPowerOps::get_cpu_state` callers
    // supply a pointer valid for writes of `PowerCpuState`.
    unsafe { out_state.write(state) };
    Ok(())
}

/// Used when calling SYSTEM_RESET2 directly.
pub fn psci_system_reset2_raw(reset_type: u32, cookie: u32) -> Result<(), Status> {
    dprintf!(INFO, "PSCI SYSTEM_RESET2: {:#x} {:#x}\n", reset_type, cookie);

    // SAFETY: `PSCI64_SYSTEM_RESET2` either resets the system without returning or returns a PSCI
    // error code.
    let psci_status =
        unsafe { do_psci_call(PSCI64_SYSTEM_RESET2, u64::from(reset_type), u64::from(cookie), 0) };

    dprintf!(INFO, "PSCI SYSTEM_RESET2 returns {}\n", psci_status as i64);

    psci_status_to_zx_status(psci_status)
}

/// Resets the system according to `flags`. Only returns if the call fails.
extern "C" fn psci_system_reset(flags: PowerRebootFlags) -> Result<(), Status> {
    let state = state();
    let [arg0, arg1, arg2] = match flags {
        PowerRebootFlags::Bootloader => state.reboot_bootloader_args,
        PowerRebootFlags::Recovery => state.reboot_recovery_args,
        _ => state.reboot_args,
    };

    let reset_command = state.reset_command;
    dprintf!(INFO, "PSCI reboot: {:#x} {:#x} {:#x} {:#x}\n", reset_command, arg0, arg1, arg2);
    // SAFETY: `reset_command` (`PSCI64_SYSTEM_RESET` or `PSCI64_SYSTEM_RESET2`) with ZBI-configured
    // reset arguments either resets the system without returning or returns a PSCI error code.
    psci_status_to_zx_status(unsafe { do_psci_call(reset_command, arg0, arg1, arg2) })
}

/// Performs a SYSTEM_RESET with no arguments. Only returns if the call fails.
pub fn psci_system_reset_cold() -> Result<(), Status> {
    // SAFETY: `PSCI64_SYSTEM_RESET` with zeroed arguments either resets the system without
    // returning or returns a PSCI error code.
    psci_status_to_zx_status(unsafe { do_psci_call(PSCI64_SYSTEM_RESET, 0, 0, 0) })
}

/// The PSCI CPU_SUSPEND coordination modes (see PSCI_SET_SUSPEND_MODE in DEN0022F.b).
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PsciSuspendMode {
    PlatformCoordinated = 0,
    OsInitiated = 1,
}

/// Sets the PSCI CPU_SUSPEND coordination mode (see PSCI_SET_SUSPEND_MODE in DEN0022F.b).
///
/// Returns `Ok(())` if the mode was set.
///
/// Returns `Status::NOT_SUPPORTED` if PSCI_SET_SUSPEND_MODE or the requested `mode` is not
/// supported.
///
/// Returns `Status::INVALID_ARGS` if `mode` is invalid.
///
/// Returns `Status::ACCESS_DENIED` if the mode cannot be switched in the current system state.
/// Switching modes requires every core to be either running or OFF (through CPU_OFF or never
/// booted), with no power domain in a low-power state.
///
/// Other PSCI results are converted by `psci_status_to_zx_status()` (e.g. PSCI_DISABLED ->
/// `Status::NOT_SUPPORTED`, unrecognized values -> `Status::BAD_STATE`).
pub fn psci_set_suspend_mode(mode: PsciSuspendMode) -> Result<(), Status> {
    // SAFETY: `PSCI64_PSCI_SET_SUSPEND_MODE` configures firmware suspend coordination with a valid
    // `PsciSuspendMode` discriminant and returns a PSCI status code.
    psci_status_to_zx_status(unsafe {
        do_psci_call(PSCI64_PSCI_SET_SUSPEND_MODE, mode as u64, 0, 0)
    })
}

/// Returns true iff PSCI version is 1.0 or better and SET_SUSPEND_MODE is supported.
pub fn psci_is_set_suspend_mode_supported() -> bool {
    state().psci_set_suspend_mode_supported
}

/// Returns true iff PSCI version is 1.0 or better, and CPU_SUSPEND is supported, and we have valid
/// ZBI-supplied power_state configuration.
pub fn psci_is_cpu_suspend_supported() -> bool {
    state().power_states.target_cpu.is_some()
}

/// Returns true iff PSCI version is 1.0 or better and SYSTEM_SUSPEND is supported.
pub fn psci_is_system_suspend_supported() -> bool {
    state().psci_system_suspend_supported
}

/// The power operations that [`psci_init`] registers with the pdev power driver.
static PSCI_OPS: PdevPowerOps = PdevPowerOps {
    reboot: Some(psci_system_reset),
    shutdown: Some(psci_system_off),
    cpu_off: Some(psci_cpu_off),
    cpu_on: Some(psci_cpu_on_op),
    get_cpu_state: Some(psci_get_cpu_state_op),
    opp_set: None,
    opp_get: None,
    opp_get_domain_count: None,
    system_resume: None,
};

/// Initializes the PSCI driver.
///
/// # Safety
///
/// Must be called at most once, on the boot CPU with interrupts disabled, before any secondary CPU
/// is started.
unsafe fn psci_init(
    config: &DcfgArmPsciDriver,
    psci_cpu_suspend_config: &[DcfgArmPsciCpuSuspendState],
) {
    debug_assert!(ints_disabled());

    // Satisfies `PsciState::do_psci_call`'s safety invariant: `psci_hvc_call` is selected only
    // when `arm64_get_boot_el() < 2` (`CurrentEL.EL == 1`).
    let do_call: PsciCallProc =
        if config.use_hvc != 0 && arm64_get_boot_el() < 2 { psci_hvc_call } else { psci_smc_call };

    let mut init_state = PsciState {
        shutdown_args: config.shutdown_args,
        reboot_args: config.reboot_args,
        reboot_bootloader_args: config.reboot_bootloader_args,
        reboot_recovery_args: config.reboot_recovery_args,
        do_psci_call: do_call,
        ..PsciState::DEFAULT
    };

    // read information about the psci implementation
    // SAFETY: `do_call` is `psci_hvc_call` only when `CurrentEL.EL == 1`, and `PSCI64_PSCI_VERSION`
    // is a read-only PSCI query taking no arguments.
    let result = unsafe { do_call(PSCI64_PSCI_VERSION, 0, 0, 0) as u32 };
    let major = (result >> 16) & 0xffff;
    let minor = result & 0xffff;
    dprintf!(INFO, "PSCI version {}.{}\n", major, minor);

    if major >= 1 && major != 0xffff {
        // query features
        dprintf!(INFO, "PSCI supported features:\n");

        // Prints info about the features and returns supported flags or `None` if not supported.
        let probe_feature = |feature: u32, feature_name: &str| -> Option<u32> {
            // SAFETY: `do_call` is `psci_hvc_call` only when `CurrentEL.EL == 1`, and
            // `PSCI64_PSCI_FEATURES` is a read-only PSCI feature query.
            let result = unsafe { do_call(PSCI64_PSCI_FEATURES, u64::from(feature), 0, 0) as u32 };
            if (result as i32) < 0 {
                // Not supported
                return None;
            }
            dprintf!(INFO, "\t{} (0x{:x})\n", feature_name, result);
            Some(result)
        };

        let cpu_suspend_result = probe_feature(PSCI64_CPU_SUSPEND, "CPU_SUSPEND");
        probe_feature(PSCI64_CPU_OFF, "CPU_OFF");
        probe_feature(PSCI64_CPU_ON, "CPU_ON");
        probe_feature(PSCI64_AFFINITY_INFO, "AFFINITY_INFO");
        probe_feature(PSCI64_MIGRATE, "MIGRATE");
        probe_feature(PSCI64_MIGRATE_INFO_TYPE, "MIGRATE_INFO_TYPE");
        probe_feature(PSCI64_MIGRATE_INFO_UP_CPU, "MIGRATE_INFO_UP_CPU");
        probe_feature(PSCI64_SYSTEM_OFF, "SYSTEM_OFF");
        probe_feature(PSCI64_SYSTEM_RESET, "SYSTEM_RESET");
        if probe_feature(PSCI64_SYSTEM_RESET2, "SYSTEM_RESET2").is_some() {
            // Prefer RESET2 if present. It explicitly supports arguments, but some vendors have
            // extended RESET to behave the same way.
            init_state.reset_command = PSCI64_SYSTEM_RESET2;
        }
        probe_feature(PSCI64_CPU_FREEZE, "CPU_FREEZE");
        probe_feature(PSCI64_CPU_DEFAULT_SUSPEND, "CPU_DEFAULT_SUSPEND");
        probe_feature(PSCI64_NODE_HW_STATE, "NODE_HW_STATE");
        init_state.psci_system_suspend_supported =
            probe_feature(PSCI64_SYSTEM_SUSPEND, "SYSTEM_SUSPEND").is_some();
        init_state.psci_set_suspend_mode_supported =
            probe_feature(PSCI64_PSCI_SET_SUSPEND_MODE, "PSCI_SET_SUSPEND_MODE").is_some();
        probe_feature(PSCI64_PSCI_STAT_RESIDENCY, "PSCI_STAT_RESIDENCY");
        probe_feature(PSCI64_PSCI_STAT_COUNT, "PSCI_STAT_COUNT");
        probe_feature(PSCI64_MEM_PROTECT, "MEM_PROTECT");
        probe_feature(PSCI64_MEM_PROTECT_RANGE, "MEM_PROTECT_RANGE");

        probe_feature(PSCI64_SMCCC_VERSION, "PSCI64_SMCCC_VERSION");

        // Print the power_state format and power_states after printing all the supported features.
        if let Some(options) = cpu_suspend_result {
            // Determine and set the power_state_format.
            // If bit-1 is zero, then it's original format.
            let power_state_format = if (options & (1 << 1)) == 0 {
                PowerStateFormat::Original
            } else {
                PowerStateFormat::Extended
            };
            init_state.power_state_format = power_state_format;
            init_state.power_states =
                parse_cpu_suspend_power_states(power_state_format, psci_cpu_suspend_config);
        }
    }

    // SAFETY: The caller guarantees that `psci_init` runs at most once on the boot CPU with
    // interrupts disabled before any secondary CPU starts, and no reference to `PSCI_STATE` is
    // ever formed (all reads are by-value copies via `state()`). Thus nothing else accesses
    // `PSCI_STATE` concurrently.
    unsafe { *PSCI_STATE.as_ptr() = init_state };

    // Register with the pdev power driver.
    pdev_register_power(&PSCI_OPS);
}

/// The `PsciInit` entry point of `<dev/psci.h>`: initializes the PSCI driver with `config` and the
/// `psci_cpu_suspend_config_count` entries at `psci_cpu_suspend_config`.
///
/// # Safety
///
/// If `psci_cpu_suspend_config_count` is non-zero, `psci_cpu_suspend_config` must be non-null,
/// aligned, and point to `psci_cpu_suspend_config_count` consecutive initialized entries in one
/// allocation, valid for reads for the duration of the call. The caller must also meet the
/// requirements of [`psci_init`].
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_psci_init(
    config: &DcfgArmPsciDriver,
    psci_cpu_suspend_config: *const DcfgArmPsciCpuSuspendState,
    psci_cpu_suspend_config_count: usize,
) {
    // SAFETY: The caller guarantees that, if `psci_cpu_suspend_config_count` is non-zero,
    // `psci_cpu_suspend_config` is non-null, aligned, and points to that many initialized entries
    // in one allocation that outlive the call.
    let psci_cpu_suspend_config =
        unsafe { zr::slice_from_raw_parts(psci_cpu_suspend_config, psci_cpu_suspend_config_count) };
    // SAFETY: The caller meets the requirements of `psci_init`.
    unsafe { psci_init(config, psci_cpu_suspend_config) };
}

#[cfg(console_enabled)]
mod console {
    use super::*;
    use crate::arch_rs::arm64::{arm64_mpid, arm64_secondary_start_paddr};
    use crate::console::{CMD_AVAIL_ALWAYS, CmdArgs, static_command};
    use core::ffi::c_int;
    use kprint::kprint;

    /// # Safety
    ///
    /// If `argc > 0`, `argv` must point to `argc` initialized `CmdArgs` whose `arg_str` fields are
    /// null or point to valid NUL-terminated strings.
    unsafe extern "C" fn cmd_psci(argc: c_int, argv: *const CmdArgs, _flags: u32) -> c_int {
        if argc <= 0 || argv.is_null() {
            return -1;
        }
        // SAFETY: `argc > 0` and `argv` is non-null (checked above), and the caller guarantees that
        // `argv` points to `argc` initialized `CmdArgs`.
        let argv = unsafe { core::slice::from_raw_parts(argv, argc as usize) };
        let notenoughargs = || -> c_int {
            kprint!("not enough arguments\n");
            kprint!("{:s} system_reset\n", argv[0].as_str());
            kprint!("{:s} system_off\n", argv[0].as_str());
            kprint!("{:s} cpu_on <mpidr>\n", argv[0].as_str());
            kprint!("{:s} affinity_info <cluster> <cpu>\n", argv[0].as_str());
            kprint!("{:s} <function_id> [arg0] [arg1] [arg2]\n", argv[0].as_str());
            -1
        };

        if argc < 2 {
            return notenoughargs();
        }

        if argv[1].as_str() == "system_reset" {
            let _ = psci_system_reset(PowerRebootFlags::Normal);
        } else if argv[1].as_str() == "system_off" {
            let _ = psci_system_off();
        } else if argv[1].as_str() == "cpu_on" {
            if argc < 3 {
                return notenoughargs();
            }

            let secondary_entry_paddr = u64::from(arm64_secondary_start_paddr());
            // SAFETY: `cmd_psci` is an operator-invoked debug console command;
            // `secondary_entry_paddr` relies on `arm64_secondary_start_paddr`'s safety-usable
            // invariant.
            let ret = Status::result_into_raw(unsafe {
                psci_cpu_on(argv[2].arg_uint, secondary_entry_paddr, 0)
            }) as u32;
            kprint!("psci_cpu_on returns {:u}\n", ret);
        } else if argv[1].as_str() == "affinity_info" {
            if argc < 4 {
                return notenoughargs();
            }

            let ret = psci_get_affinity_info(arm64_mpid(argv[2].arg_uint, argv[3].arg_uint));
            kprint!("affinity info returns {}\n", ret);
        } else {
            let function = argv[1].arg_uint as u32;
            let arg0 = if argc >= 3 { argv[2].arg_uint } else { 0 };
            let arg1 = if argc >= 4 { argv[3].arg_uint } else { 0 };
            let arg2 = if argc >= 5 { argv[4].arg_uint } else { 0 };

            // SAFETY: `cmd_psci` is an operator-invoked debug console command that explicitly
            // permits issuing raw PSCI calls.
            let ret = unsafe { do_psci_call(function, arg0, arg1, arg2) };
            kprint!("do_psci_call returned {:u}\n", ret);
        }
        0
    }

    static_command!(
        CMD_PSCI,
        c"psci".as_ptr(),
        c"execute PSCI command".as_ptr(),
        cmd_psci,
        CMD_AVAIL_ALWAYS
    );
}
