// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! ZBI interrupt descriptors and the parsed [`IrqDef`] shared by the SMMUv2 and SMMUv3 drivers.

use zx_status::Status;

use crate::arm_smmu::common::{InterruptPolarity, InterruptTriggerMode};

/// ZBI ARM SMMU IRQ flag indicating rising-edge trigger (`ZBI_ARM_SMMU_IRQ_FLAGS_RISING_EDGE`).
pub const ZBI_ARM_SMMU_IRQ_FLAGS_RISING_EDGE: u32 = zbi::ArmSmmuIrqFlags::RISING_EDGE.bits();

/// ZBI ARM SMMU IRQ flag indicating falling-edge trigger (`ZBI_ARM_SMMU_IRQ_FLAGS_FALLING_EDGE`).
pub const ZBI_ARM_SMMU_IRQ_FLAGS_FALLING_EDGE: u32 = zbi::ArmSmmuIrqFlags::FALLING_EDGE.bits();

/// ZBI ARM SMMU IRQ flag indicating active-high level polarity
/// (`ZBI_ARM_SMMU_IRQ_FLAGS_ACTIVE_HIGH`).
pub const ZBI_ARM_SMMU_IRQ_FLAGS_ACTIVE_HIGH: u32 = zbi::ArmSmmuIrqFlags::ACTIVE_HIGH.bits();

/// ZBI ARM SMMU IRQ flag indicating active-low level polarity
/// (`ZBI_ARM_SMMU_IRQ_FLAGS_ACTIVE_LOW`).
pub const ZBI_ARM_SMMU_IRQ_FLAGS_ACTIVE_LOW: u32 = zbi::ArmSmmuIrqFlags::ACTIVE_LOW.bits();

/// ZBI IRQ descriptor for an ARM SMMU interrupt line.
pub type ZbiDcfgArmSmmuIrq = zbi::DcfgArmSmmuIrq;

/// Parsed IRQ definition for an SMMU interrupt line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IrqDef {
    /// Interrupt vector number.
    pub num: u32,
    /// Interrupt flags (`ZBI_ARM_SMMU_IRQ_FLAGS_*`).
    pub flags: u32,
}

/// Returns the suffix for a log line when `configure_interrupt` fails.
///
/// Active-low and falling-edge are both "low", and an interrupt controller need not take them:
/// Zircon's GIC drivers (v2 and v3) refuse any polarity but high (`ZX_ERR_NOT_SUPPORTED` from
/// `configure_interrupt`), since a GIC only senses active-high levels and rising edges and a line
/// of the other sense is inverted before it gets there. Boot data which describes an SMMU
/// interrupt as active-low or falling-edge therefore makes that SMMU fail to initialize, and it is
/// not created. The flags are passed on as given rather than "corrected": whether the line really
/// is inverted on the way is the boot data's to say, and not something to guess.
///
/// Only `Status::NOT_SUPPORTED` gets the trigger-mode/polarity explanation; other errors (such as
/// `Status::INVALID_ARGS` for a bad vector) just report that the SMMU will not be used.
pub fn configure_failure_hint(status: Status) -> &'static str {
    if status == Status::NOT_SUPPORTED {
        "The interrupt controller did not accept its trigger mode or polarity \
        (a GIC takes active-high and rising-edge only; check the flags in the boot data). \
        This SMMU will not be used."
    } else {
        "This SMMU will not be used."
    }
}

impl IrqDef {
    /// Constructs an [`IrqDef`] from a [`ZbiDcfgArmSmmuIrq`].
    #[inline]
    pub const fn from_zbi(irq: ZbiDcfgArmSmmuIrq) -> Self {
        Self { num: irq.num, flags: irq.flags.bits() }
    }

    /// Returns `true` if exactly one valid trigger/polarity bit is set in `self.flags`.
    #[inline]
    pub const fn valid(&self) -> bool {
        const VALID_BITS: u32 = ZBI_ARM_SMMU_IRQ_FLAGS_RISING_EDGE
            | ZBI_ARM_SMMU_IRQ_FLAGS_FALLING_EDGE
            | ZBI_ARM_SMMU_IRQ_FLAGS_ACTIVE_HIGH
            | ZBI_ARM_SMMU_IRQ_FLAGS_ACTIVE_LOW;
        (self.flags & VALID_BITS).count_ones() == 1
    }

    /// Returns the [`InterruptTriggerMode`] for this IRQ.
    #[inline]
    pub const fn trigger_mode(&self) -> InterruptTriggerMode {
        if (self.flags & (ZBI_ARM_SMMU_IRQ_FLAGS_RISING_EDGE | ZBI_ARM_SMMU_IRQ_FLAGS_FALLING_EDGE))
            != 0
        {
            InterruptTriggerMode::Edge
        } else {
            InterruptTriggerMode::Level
        }
    }

    /// Returns the [`InterruptPolarity`] for this IRQ: [`InterruptPolarity::High`] for
    /// rising-edge or active-high, and [`InterruptPolarity::Low`] otherwise.
    #[inline]
    pub const fn polarity(&self) -> InterruptPolarity {
        if (self.flags & (ZBI_ARM_SMMU_IRQ_FLAGS_RISING_EDGE | ZBI_ARM_SMMU_IRQ_FLAGS_ACTIVE_HIGH))
            != 0
        {
            InterruptPolarity::High
        } else {
            InterruptPolarity::Low
        }
    }
}
