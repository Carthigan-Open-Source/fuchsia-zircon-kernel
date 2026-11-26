// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! [arm/smccc] SMCCC is the SMC (Secure Monitor Call) Calling Convention.
//!
//! The 32-bit Function identifier is passed in w0, with arguments in
//! consecutive registers from x1/w1 up.  Each different function uses a
//! specified number of argument registers and a specified number of return
//! value registers.
//!
//! The SMC implementation is required to preserve all registers except for
//! x0, x1, x2, and x3, which may be clobbered by any SMC call.  Most calls
//! don't use more than those for arguments or return values.  Specific
//! calls may be documented to use more registers for return values.

/// [arm/smccc] 2.5.3: Conduits
///
/// An SMCCC call is invoked using one of two "conduit" instructions:
#[repr(u32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ArmSmcccConduit {
    /// `smc #0` conduit instruction.
    Smc = 0xd4000003,
    /// `hvc #0` conduit instruction.
    Hvc = 0xd4000002,
}

// [arm/smccc] 2.5: Function Identifiers
// Each function is assigned a specific 32-bit value, but some bits have
// uniform meaning across all assigned function identifiers.

/// This bit is set in all "fast" (vs "yielding") calls.
pub const ARM_SMCCC_FUNCTION_FAST: u32 = 0x8000_0000;

/// If this bit is set, the call uses 64-bit argument and result values.
/// These calls can use registers up to x17 for results, while the 32-bit
/// calls use only up to x7.
pub const ARM_SMCCC_FUNCTION_64: u32 = 0x4000_0000;

/// [arm/smccc] 6: Function Identifier Ranges
///
/// - 0x8000_0000 - 0x8000_ffff: Arm Architecture Calls
/// - 0x8100_0000 - 0x8100_ffff: CPU Service Calls
/// - 0x8200_0000 - 0x8200_ffff: SIP Service Calls
/// - 0x8300_0000 - 0x8300_ffff: OEM Service Calls
/// - 0x8400_0000 - 0x8400_ffff: Standard Secure Service Calls
#[repr(u32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[allow(clippy::enum_variant_names)]
pub enum ArmSmcccFunction {
    // [arm/smccc] 7: Arm Architecture Calls
    SmcccVersion = 0x8000_0000,
    SmcccArchFeatures = 0x8000_0001,
    SmcccArchSocId = 0x8000_0002,
    SmcccArchWorkaround1 = 0x8000_8000,
    SmcccArchWorkaround2 = 0x8000_7fff,
    SmcccArchWorkaround3 = 0x8000_3fff,

    // [arm/psci] 5.1: Function prototypes
    // 0x8400_0000 - 0x8400_001f and their SMC64 counterparts at
    // 0xc400_0000 - 0xc400_001f are reserved by [arm/smccc] for PSCI.
    //
    // These are the SMC64 versions when both SMC32 and SMC64 versions are
    // defined.
    PsciPsciVersion = 0x8400_0000,
    PsciCpuSuspend = 0xc400_0001,
    PsciCpuOff = 0x8400_0002,
    PsciCpuOn = 0xc400_0003,
    PsciAffinityInfo = 0xc400_0004,
    PsciMigrate = 0xc400_0005,
    PsciMigrateInfoType = 0x8400_0006,
    PsciMigrateInfoUpCpu = 0xc400_0007,
    PsciSystemOff = 0x8400_0008,
    PsciSystemReset = 0x8400_0009,
    PsciSystemReset2 = 0xc400_0012,
    PsciMemProtect = 0x8400_0013,
    PsciMemProtectCheckRange = 0xc400_0014,
    PsciPsciFeatures = 0x8400_000a,
    PsciCpuFreeze = 0x8400_000b,
    PsciCpuDefaultSuspend = 0x8400_000c,
    PsciNodeHwState = 0x8400_000d,
    PsciSystemSuspend = 0xc400_000e,
    PsciPsciSetSuspendMode = 0x8400_000f,
    PsciPsciStatResidency = 0xc400_0010,
    PsciPsciStatCount = 0xc400_0011,
}

/// [arm/smccc] 7.1: Return Codes
///
/// These are the standard values for the Arm Architecture Calls' return
/// values in w0. Some calls return other values, hence this does not use
/// a closed enum.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ArmSmcccReturnCode(pub u32);

impl ArmSmcccReturnCode {
    /// Call completed successfully (`0`).
    pub const SUCCESS: Self = Self(0);
    /// Call is not supported by the implementation (`-1`).
    pub const NOT_SUPPORTED: Self = Self((-1i32) as u32);
    /// Call is deemed not required by the implementation (`-2`).
    pub const NOT_REQUIRED: Self = Self((-2i32) as u32);
    /// One of the call parameters is non-supported (`-3`).
    pub const INVALID_PARAMETER: Self = Self((-3i32) as u32);
}

/// SMCCC return code for a successful call (`0`).
pub const ARM_SMCCC_SUCCESS: ArmSmcccReturnCode = ArmSmcccReturnCode::SUCCESS;
/// SMCCC return code when the function is not supported (`-1`).
pub const ARM_SMCCC_NOT_SUPPORTED: ArmSmcccReturnCode = ArmSmcccReturnCode::NOT_SUPPORTED;
/// SMCCC return code when the function is not required (`-2`).
pub const ARM_SMCCC_NOT_REQUIRED: ArmSmcccReturnCode = ArmSmcccReturnCode::NOT_REQUIRED;
/// SMCCC return code when a parameter is invalid (`-3`).
pub const ARM_SMCCC_INVALID_PARAMETER: ArmSmcccReturnCode = ArmSmcccReturnCode::INVALID_PARAMETER;

/// This takes a 64-bit result in x0 and gets the 32-bit standard return code.
#[inline]
pub const fn arm_smccc_get_return_code(x0: u64) -> ArmSmcccReturnCode {
    ArmSmcccReturnCode(x0 as u32)
}

/// Both SMCCC_VERSION and PSCI_VERSION calls return a major/minor version.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct ArmSmcccVersion {
    /// Major version number.
    pub major: u16,
    /// Minor version number.
    pub minor: u16,
}

impl ArmSmcccVersion {
    /// Creates an [`ArmSmcccVersion`] from major and minor version numbers.
    #[inline]
    pub const fn new(major: u16, minor: u16) -> Self {
        Self { major, minor }
    }

    /// Returns a 32-bit value suitable for lexicographical version comparison.
    #[inline]
    pub const fn comparison_value(self) -> u32 {
        ((self.major as u32) << 16) | (self.minor as u32)
    }
}

const _: () = assert!(size_of::<ArmSmcccVersion>() == 4);
const _: () = assert!(align_of::<ArmSmcccVersion>() == 2);
const _: () = assert!(core::mem::offset_of!(ArmSmcccVersion, major) == 0);
const _: () = assert!(core::mem::offset_of!(ArmSmcccVersion, minor) == 2);

/// [arm/smccc] 7.2: SMCCC_VERSION
///
/// This interprets the return value from `SMCCC_VERSION`, treating negative
/// (`ARM_SMCCC_NOT_SUPPORTED`) results as v1.0 (where the call is optional).
#[inline]
pub const fn arm_smccc_version_result(x0: u64) -> ArmSmcccVersion {
    arm_smccc_version_result_or(x0, ArmSmcccVersion::new(1, 0))
}

/// [arm/smccc] 7.2: SMCCC_VERSION
///
/// This interprets the return value from `SMCCC_VERSION` or `PSCI_VERSION`,
/// returning `not_supported` when the signed 32-bit return code is negative
/// (presumably `ARM_SMCCC_NOT_SUPPORTED`).
#[inline]
pub const fn arm_smccc_version_result_or(
    x0: u64,
    not_supported: ArmSmcccVersion,
) -> ArmSmcccVersion {
    let result = x0 as i32;
    if result < 0 {
        return not_supported;
    }
    ArmSmcccVersion { major: (result >> 16) as u16, minor: (result & 0xffff) as u16 }
}

/// [arm/psci] 5.2.1: Register usage in arguments and return values
///
/// The function ID is passed in x0, with arguments in x1, x2, and x3.
/// A value is returned in x0.
pub const ARM_PSCI_REGISTERS: usize = 4;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arm_smccc_version() {
        let default_constructed = ArmSmcccVersion::default();
        assert_eq!(default_constructed.major, 0);
        assert_eq!(default_constructed.minor, 0);

        const K_1P0: ArmSmcccVersion = ArmSmcccVersion { major: 1, minor: 0 };
        const K_0P1: ArmSmcccVersion = ArmSmcccVersion { major: 0, minor: 1 };

        let mut version = K_1P0;
        assert_eq!(version, K_1P0);
        version = K_0P1;

        assert_eq!(version, K_0P1);
        assert_ne!(version, K_1P0);

        assert!(version < K_1P0);
        assert!(K_0P1 < K_1P0);

        assert!(version <= K_0P1);
        assert!(version <= K_1P0);
        assert!(K_0P1 <= K_1P0);

        assert!(version > default_constructed);
        assert!(K_1P0 > K_0P1);

        assert!(version >= default_constructed);
        assert!(K_0P1 >= version);
        assert!(K_1P0 >= K_0P1);

        assert_eq!(K_1P0.comparison_value(), 0x0001_0000);
        assert_eq!(K_0P1.comparison_value(), 0x0000_0001);
        assert!(K_0P1.comparison_value() < K_1P0.comparison_value());
    }

    #[test]
    fn arm_smccc_version_and_return_code() {
        assert_eq!(arm_smccc_get_return_code(0), ARM_SMCCC_SUCCESS);
        assert_eq!(arm_smccc_get_return_code(u64::MAX), ARM_SMCCC_NOT_SUPPORTED);
        assert_eq!(arm_smccc_get_return_code((-2i64) as u64), ARM_SMCCC_NOT_REQUIRED);
        assert_eq!(arm_smccc_get_return_code((-3i64) as u64), ARM_SMCCC_INVALID_PARAMETER);

        assert_eq!(arm_smccc_version_result(0x0001_0002), ArmSmcccVersion::new(1, 2));
        assert_eq!(arm_smccc_version_result(u64::MAX), ArmSmcccVersion::new(1, 0));
        assert_eq!(
            arm_smccc_version_result_or(u64::MAX, ArmSmcccVersion::new(0, 0)),
            ArmSmcccVersion::new(0, 0)
        );
        assert_eq!(
            arm_smccc_version_result_or(0x0001_0001, ArmSmcccVersion::new(0, 0)),
            ArmSmcccVersion::new(1, 1)
        );
    }
}
