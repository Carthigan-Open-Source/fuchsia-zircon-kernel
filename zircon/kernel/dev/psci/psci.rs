// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! The CPU and system suspend interface of `<dev/psci.h>`.

use zx_status::Status;

/// Specifies whether a requested power state can target more than the calling CPU.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PsciCpuSuspendMaxScope {
    CpuOnly = 0,
    CpuAndMore = 1,
}

/// Whether or not the CPU powered down (lost state) during a CPU_SUSPEND operation. See
/// [`psci_cpu_suspend`].
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CpuPoweredDown {
    No = 0,
    Yes = 1,
}

/// `psci_suspend_mode` in `<dev/psci.h>`.
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PsciSuspendMode {
    PlatformCoordinated = 0,
    OsInitiated = 1,
}

unsafe extern "C" {
    /// Returns an appropriate power_state value to be used with [`psci_cpu_suspend`].
    ///
    /// `scope` specifies the maximum topological scope that the selected power state is allowed
    /// to target. `last` indicates whether the calling CPU is the last one to enter suspend.
    ///
    /// # Panics
    ///
    /// If it selects the power state targeting the calling CPU and none was configured, which is
    /// when [`psci_is_cpu_suspend_supported`] returns false.
    pub safe fn psci_select_cpu_suspend_power_state(
        scope: PsciCpuSuspendMaxScope,
        last: bool,
    ) -> u32;

    /// Returns true if a [`psci_cpu_suspend`] might result in a powerdown event for the calling
    /// CPU. This function allows callers to skip saving/restoring some CPU state in the case where
    /// the suspend operation will not powerdown the calling CPU.
    pub safe fn psci_might_powerdown() -> bool;

    /// `psci_cpu_suspend` for Rust: on success, writes whether the CPU powered down to
    /// `out_powered_down`.
    fn cpp_psci_cpu_suspend(
        power_state: u32,
        out_powered_down: &mut CpuPoweredDown,
    ) -> Result<(), Status>;

    /// Enters a PSCI SYSTEM_SUSPEND state.
    ///
    /// # Safety
    ///
    /// All other CPUs must be powered off, interrupts must be disabled, preemption must be
    /// disabled, and the caller must be running on the boot CPU. The calling thread must be a
    /// kernel-only thread.
    pub fn psci_system_suspend() -> Result<(), Status>;

    /// Asks the firmware to switch to `mode`. It rejects a switch it cannot make with an error.
    pub safe fn psci_set_suspend_mode(mode: PsciSuspendMode) -> Result<(), Status>;

    /// Returns true iff PSCI version is 1.0 or better and SET_SUSPEND_MODE is supported.
    pub safe fn psci_is_set_suspend_mode_supported() -> bool;

    /// Returns true iff PSCI version is 1.0 or better, and CPU_SUSPEND is supported, and we have
    /// valid ZBI-supplied power_state configuration.
    pub safe fn psci_is_cpu_suspend_supported() -> bool;

    /// Returns true iff PSCI version is 1.0 or better and SYSTEM_SUSPEND is supported.
    pub safe fn psci_is_system_suspend_supported() -> bool;
}

/// Enters a PSCI CPU_SUSPEND state on the calling CPU with `power_state`, returning whether the
/// CPU actually powered down during the operation.
///
/// # Safety
///
/// Interrupts and preemption must be disabled, the caller must be pinned to the calling CPU, and
/// the calling thread must be a kernel-only thread.
pub unsafe fn psci_cpu_suspend(power_state: u32) -> Result<CpuPoweredDown, Status> {
    let mut powered_down = CpuPoweredDown::No;
    // SAFETY: The caller meets `psci_cpu_suspend`'s requirements, and `powered_down` is a live
    // local that the callee writes on success.
    unsafe { cpp_psci_cpu_suspend(power_state, &mut powered_down) }?;
    Ok(powered_down)
}
