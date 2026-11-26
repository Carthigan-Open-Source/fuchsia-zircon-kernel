// Copyright 2018 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! ARM Secure Monitor Call Calling Convention (SMCCC)
//!
//! <http://infocenter.arm.com/help/index.jsp?topic=/com.arm.doc.den0028b/index.html>

/// Low-level result structure from ARM SMCCC calls.
///
/// Layout matches the AAPCS64 indirect result buffer written by `smccc_call` in `smccc.S`.
#[repr(C)]
#[derive(Debug, Copy, Clone, Default, Eq, PartialEq)]
pub struct ArmSmcccResult {
    pub x0: u64,
    pub x1: u64,
    pub x2: u64,
    pub x3: u64,
    /// At least one implementation uses it as a way to return session_id.
    pub x6: u64,
}

zr::static_assert!(core::mem::size_of::<ArmSmcccResult>() == 40);
zr::static_assert!(core::mem::align_of::<ArmSmcccResult>() == 8);
zr::static_assert!(core::mem::offset_of!(ArmSmcccResult, x0) == 0);
zr::static_assert!(core::mem::offset_of!(ArmSmcccResult, x1) == 8);
zr::static_assert!(core::mem::offset_of!(ArmSmcccResult, x2) == 16);
zr::static_assert!(core::mem::offset_of!(ArmSmcccResult, x3) == 24);
zr::static_assert!(core::mem::offset_of!(ArmSmcccResult, x6) == 32);

pub(super) use libarch::arm64::ArmSmcccFunction;

unsafe extern "C" {
    /// Calls the low-level SMC assembly routine (`arm_smccc_smc_internal`).
    ///
    /// # Safety
    ///
    /// The caller must ensure that the function ID and argument registers conform to the ARM SMCCC
    /// specification for the current platform's EL3 firmware and that executing the call at EL3
    /// preserves Rust memory safety. (Executing `smc` when EL3 is absent or SMC is disabled traps
    /// synchronously.)
    fn arm_smccc_smc_internal(
        w0: u32,
        x1: u64,
        x2: u64,
        x3: u64,
        x4: u64,
        x5: u64,
        x6: u64,
        w7: u32,
    ) -> ArmSmcccResult;

    /// This is defined in assembly (`smccc.S`), through the code-patched conduit instruction.
    /// The first argument is the Function Identifier and the other arguments vary by function.
    ///
    /// # Safety
    ///
    /// The call and its arguments must be safe for the firmware to execute.
    pub(super) fn ArmSmcccCall(function: ArmSmcccFunction, arg1: u64, arg2: u64, arg3: u64) -> u64;
}

/// Calls the low-level SMC function.
///
/// # Safety
///
/// The caller must ensure that `w0`, `x1..=x6`, and `w7` conform to the ARM SMCCC specification
/// for the current platform's EL3 firmware and that executing the call at the secure monitor level
/// preserves Rust memory safety. (Executing `smc` when EL3 is absent or SMC is disabled traps
/// synchronously.)
#[inline]
#[allow(clippy::too_many_arguments)]
pub unsafe fn arm_smccc_smc(
    w0: u32, // Function Identifier
    x1: u64, // x1-x6: Parameters
    x2: u64,
    x3: u64,
    x4: u64,
    x5: u64,
    x6: u64,
    w7: u32, // Client ID[15:0], Secure OS ID[31:16]
) -> ArmSmcccResult {
    // SAFETY: Direct call to the assembly SMC routine, which obeys AAPCS64 and returns results in
    // `x0-x3, x6` via `x8`. The caller guarantees that the function ID and arguments conform to
    // SMCCC for the current platform's EL3 firmware and are safe to execute at EL3.
    unsafe { arm_smccc_smc_internal(w0, x1, x2, x3, x4, x5, x6, w7) }
}

unsafe extern "C" {
    /// Calls the low-level HVC assembly routine (`arm_smccc_hvc_internal`).
    ///
    /// # Safety
    ///
    /// The caller must ensure that the calling CPU is executing at EL1 (`CurrentEL.EL == 1`) and
    /// that the function ID and argument registers conform to the ARM SMCCC specification and are
    /// safe to execute at the hypervisor level.
    fn arm_smccc_hvc_internal(
        w0: u32,
        x1: u64,
        x2: u64,
        x3: u64,
        x4: u64,
        x5: u64,
        x6: u64,
        w7: u32,
    ) -> ArmSmcccResult;
}

/// Calls the low-level HVC function.
///
/// # Safety
///
/// The caller must ensure that:
/// - The calling CPU is executing at EL1 (`CurrentEL.EL == 1`), so that `hvc` traps to the
///   hypervisor rather than into the kernel's own `VBAR_EL2` when running at EL2 (`FEAT_VHE`).
/// - `w0`, `x1..=x6`, and `w7` conform to the ARM SMCCC specification and executing the hypercall
///   at the hypervisor level preserves Rust memory safety.
#[inline]
#[allow(clippy::too_many_arguments)]
pub unsafe fn arm_smccc_hvc(
    w0: u32, // Function Identifier
    x1: u64, // x1-x6: Parameters
    x2: u64,
    x3: u64,
    x4: u64,
    x5: u64,
    x6: u64,
    w7: u32, // Secure OS ID[31:16]
) -> ArmSmcccResult {
    // SAFETY: Direct call to the assembly HVC routine, whose calling convention preserves the
    // required registers and returns results in x0-x3, x6. The caller guarantees `CurrentEL == EL1`
    // and that the function ID and arguments are SMCCC-conformant and safe to execute at the
    // hypervisor level.
    unsafe { arm_smccc_hvc_internal(w0, x1, x2, x3, x4, x5, x6, w7) }
}
