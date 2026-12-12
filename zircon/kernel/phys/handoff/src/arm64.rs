// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Rust counterparts of the definitions in `<phys/handoff/arm64/handoff.h>`.

use boot_options::Arm64AlternateVbar;
use stdbind::Optional;

use crate::ptr::PhysHandoffSpan;
use crate::sys::PhysHandoffTemporaryLifetime;

/// This holds (or points to) all arm64-specific data that is handed off from physboot to the
/// kernel proper at boot time.
#[repr(C)]
pub struct ArchPhysHandoff {
    /// (`ZBI_TYPE_KERNEL_DRIVER`, `ZBI_KERNEL_DRIVER_AMLOGIC_HDCP`) payload.
    pub amlogic_hdcp_driver: Optional<zbi::DcfgAmlogicHdcpDriver>,

    /// (`ZBI_TYPE_KERNEL_DRIVER`, `ZBI_KERNEL_DRIVER_QCOM_RNG`) payload.
    pub qcom_rng_driver: Optional<zbi::DcfgQcomRng>,

    /// (`ZBI_TYPE_KERNEL_DRIVER`, `ZBI_KERNEL_DRIVER_AMLOGIC_RNG`) payload.
    pub amlogic_rng_driver: Optional<zbi::DcfgAmlogicRngDriver>,

    /// (`ZBI_TYPE_KERNEL_DRIVER`, `ZBI_KERNEL_DRIVER_ARM_GENERIC_TIMER`) payload.
    pub generic_timer_driver: Optional<zbi::DcfgArmGenericTimerDriver>,

    /// (`ZBI_TYPE_KERNEL_DRIVER`, `ZBI_KERNEL_DRIVER_ARM_GENERIC_TIMER_MMIO`) payload.
    pub generic_timer_mmio_driver: Optional<zbi::DcfgArmGenericTimerMmioDriver>,

    /// (`ZBI_TYPE_KERNEL_DRIVER`, `ZBI_KERNEL_DRIVER_SST_TIMER`) payload.
    pub sst_timer_driver: Optional<zbi::DcfgSstTimerDriver>,

    /// (`ZBI_TYPE_KERNEL_DRIVER`, `ZBI_KERNEL_DRIVER_ARM_GIC_V2`) payload.
    ///
    /// At most one of `gic_v2_driver` and `gic_v3_driver` is set; physboot prefers v3 when the ZBI
    /// contains both.
    pub gic_v2_driver: Optional<zbi::DcfgArmGicV2Driver>,

    /// (`ZBI_TYPE_KERNEL_DRIVER`, `ZBI_KERNEL_DRIVER_ARM_GIC_V3`) payload.
    pub gic_v3_driver: Optional<zbi::DcfgArmGicV3Driver>,

    /// (`ZBI_TYPE_KERNEL_DRIVER`, `ZBI_KERNEL_DRIVER_ARM_PSCI`) payload.
    pub psci_driver: Optional<zbi::DcfgArmPsciDriver>,

    /// (`ZBI_TYPE_KERNEL_DRIVER`, `ZBI_KERNEL_DRIVER_ARM_PSCI_CPU_SUSPEND_DRIVER`) payload.
    pub psci_cpu_suspend_driver:
        PhysHandoffSpan<zbi::DcfgArmPsciCpuSuspendState, PhysHandoffTemporaryLifetime>,

    /// (`ZBI_TYPE_KERNEL_DRIVER`, `ZBI_KERNEL_DRIVER_GENERIC32_WATCHDOG`) payload.
    pub generic32_watchdog_driver: Optional<zbi::DcfgGeneric32Watchdog>,

    /// (`ZBI_TYPE_KERNEL_DRIVER`, `ZBI_KERNEL_DRIVER_ARM_SMMU_V2`) payload.
    pub arm_smmu_drivers: PhysHandoffSpan<zbi::DcfgArmSmmuV2Driver, PhysHandoffTemporaryLifetime>,

    /// (`ZBI_TYPE_KERNEL_DRIVER`, `ZBI_KERNEL_DRIVER_ARM_SMMU_V3`) payload.
    pub arm_smmu_v3_drivers:
        PhysHandoffSpan<zbi::DcfgArmSmmuV3Driver, PhysHandoffTemporaryLifetime>,

    /// (`ZBI_TYPE_KERNEL_DRIVER`, `ZBI_KERNEL_DRIVER_MOTMOT_POWER`) payload.
    pub motmot_power_driver: bool,

    /// (`ZBI_TYPE_KERNEL_DRIVER`, `ZBI_KERNEL_DRIVER_MOONFLOWER_POWER`) payload.
    pub moonflower_power_driver: bool,

    /// (`ZBI_TYPE_KERNEL_DRIVER`, `ZBI_KERNEL_DRIVER_IRIS_POWER`) payload.
    pub iris_power_driver: PhysHandoffSpan<zbi::CpuEnergyModelDomain, PhysHandoffTemporaryLifetime>,

    /// The alternate exception vector table selected by physboot.
    pub alternate_vbar: Arm64AlternateVbar,
}

/// The ARM GIC driver configuration handed off from physboot, if any.
#[derive(Clone, Copy, Debug)]
pub enum ArmGicDriver<'a> {
    /// GICv2 driver configuration (`ZBI_KERNEL_DRIVER_ARM_GIC_V2`).
    V2(&'a zbi::DcfgArmGicV2Driver),
    /// GICv3 driver configuration (`ZBI_KERNEL_DRIVER_ARM_GIC_V3`).
    V3(&'a zbi::DcfgArmGicV3Driver),
}

impl ArchPhysHandoff {
    /// Returns the handed-off ARM GIC driver configuration, if any.
    #[inline]
    pub fn gic_driver(&self) -> Option<ArmGicDriver<'_>> {
        match (&self.gic_v3_driver, &self.gic_v2_driver) {
            (Optional::Some(v3), v2) => {
                debug_assert!(matches!(v2, Optional::None));
                Some(ArmGicDriver::V3(v3))
            }
            (Optional::None, Optional::Some(v2)) => Some(ArmGicDriver::V2(v2)),
            (Optional::None, Optional::None) => None,
        }
    }

    /// Returns the handed-off PSCI CPU suspend state configurations.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `self` is a valid `ArchPhysHandoff` initialized by `physboot`,
    /// no concurrent write to `gPhysHandoff` (such as from `post_handoff_bootstrap` or
    /// `end_handoff`) occurs, and temporary hand-off memory backing `self.psci_cpu_suspend_driver`
    /// remains mapped and unmodified for the lifetime of the returned slice.
    #[inline]
    pub unsafe fn psci_cpu_suspend_driver(&self) -> &[zbi::DcfgArmPsciCpuSuspendState] {
        // SAFETY: Caller guarantees `self` is a valid `ArchPhysHandoff` initialized by `physboot`,
        // no concurrent write to `gPhysHandoff` occurs, and temporary hand-off memory backing
        // `self.psci_cpu_suspend_driver` remains mapped and unmodified for the lifetime of the
        // returned slice.
        unsafe { self.psci_cpu_suspend_driver.as_slice() }
    }

    /// Returns the handed-off ARM SMMUv2 driver configurations.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `self` is a valid `ArchPhysHandoff` initialized by `physboot`,
    /// no concurrent write to `gPhysHandoff` (such as from `post_handoff_bootstrap` or
    /// `end_handoff`) occurs, and temporary hand-off memory backing `self.arm_smmu_drivers`
    /// remains mapped and unmodified for the lifetime of the returned slice.
    #[inline]
    pub unsafe fn arm_smmu_drivers(&self) -> &[zbi::DcfgArmSmmuV2Driver] {
        // SAFETY: Caller guarantees `self` is a valid `ArchPhysHandoff` initialized by `physboot`,
        // no concurrent write to `gPhysHandoff` occurs, and temporary hand-off memory backing
        // `self.arm_smmu_drivers` remains mapped and unmodified for the lifetime of the returned
        // slice.
        unsafe { self.arm_smmu_drivers.as_slice() }
    }

    /// Returns the handed-off ARM SMMUv3 driver configurations.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `self` is a valid `ArchPhysHandoff` initialized by `physboot`,
    /// no concurrent write to `gPhysHandoff` (such as from `post_handoff_bootstrap` or
    /// `end_handoff`) occurs, and temporary hand-off memory backing `self.arm_smmu_v3_drivers`
    /// remains mapped and unmodified for the lifetime of the returned slice.
    #[inline]
    pub unsafe fn arm_smmu_v3_drivers(&self) -> &[zbi::DcfgArmSmmuV3Driver] {
        // SAFETY: Caller guarantees `self` is a valid `ArchPhysHandoff` initialized by `physboot`,
        // no concurrent write to `gPhysHandoff` occurs, and temporary hand-off memory backing
        // `self.arm_smmu_v3_drivers` remains mapped and unmodified for the lifetime of the
        // returned slice.
        unsafe { self.arm_smmu_v3_drivers.as_slice() }
    }

    /// Returns the handed-off Iris power CPU energy model domains.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `self` is a valid `ArchPhysHandoff` initialized by `physboot`,
    /// no concurrent write to `gPhysHandoff` (such as from `post_handoff_bootstrap` or
    /// `end_handoff`) occurs, and temporary hand-off memory backing `self.iris_power_driver`
    /// remains mapped and unmodified for the lifetime of the returned slice.
    #[inline]
    pub unsafe fn iris_power_driver(&self) -> &[zbi::CpuEnergyModelDomain] {
        // SAFETY: Caller guarantees `self` is a valid `ArchPhysHandoff` initialized by `physboot`,
        // no concurrent write to `gPhysHandoff` occurs, and temporary hand-off memory backing
        // `self.iris_power_driver` remains mapped and unmodified for the lifetime of the returned
        // slice.
        unsafe { self.iris_power_driver.as_slice() }
    }
}
