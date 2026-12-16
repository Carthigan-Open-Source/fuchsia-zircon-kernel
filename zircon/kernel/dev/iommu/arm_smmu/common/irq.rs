// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Parsed [`IrqDef`] shared by the SMMUv2 and SMMUv3 drivers.

use zbi::{ArmSmmuIrqFlags, DcfgArmSmmuIrq};

use zx_status::Status;

use crate::arm_smmu::common::{InterruptPolarity, InterruptTriggerMode};

// Keep the layout of the configuration struct shared with C++ in sync.
zr::static_assert!(core::mem::size_of::<DcfgArmSmmuIrq>() == 8);
zr::static_assert!(core::mem::align_of::<DcfgArmSmmuIrq>() == 4);

/// Parsed IRQ definition for an SMMU interrupt line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IrqDef {
    /// Interrupt vector number.
    pub num: u32,
    /// Interrupt flags.
    pub flags: ArmSmmuIrqFlags,
}

impl Default for IrqDef {
    fn default() -> Self {
        Self { num: 0, flags: ArmSmmuIrqFlags::empty() }
    }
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
    /// Trigger-mode and polarity bits recognized by [`Self::valid`].
    const TRIGGER_BITS: ArmSmmuIrqFlags = ArmSmmuIrqFlags::RISING_EDGE
        .union(ArmSmmuIrqFlags::FALLING_EDGE)
        .union(ArmSmmuIrqFlags::ACTIVE_HIGH)
        .union(ArmSmmuIrqFlags::ACTIVE_LOW);

    /// Constructs an [`IrqDef`] from a [`DcfgArmSmmuIrq`].
    #[inline]
    pub const fn from_zbi(irq: DcfgArmSmmuIrq) -> Self {
        Self { num: irq.num, flags: irq.flags }
    }

    /// Returns `true` if `self.num` is in the GIC SPI INTID range (`32..1020`; numbers below 32
    /// are SGIs/PPIs/invalid per `DcfgArmSmmuIrq::num`, and `1020..=1023` are special INTIDs) and
    /// `self.flags` has a single valid trigger/polarity bit set and no unknown bits.
    #[inline]
    pub const fn valid(&self) -> bool {
        self.num >= 32
            && self.num < 1020
            && (self.flags.bits() & !Self::TRIGGER_BITS.bits()) == 0
            && self.flags.intersection(Self::TRIGGER_BITS).bits().count_ones() == 1
    }

    /// Returns the [`InterruptTriggerMode`] for this IRQ.
    #[inline]
    pub const fn trigger_mode(&self) -> InterruptTriggerMode {
        if self.flags.intersects(ArmSmmuIrqFlags::RISING_EDGE.union(ArmSmmuIrqFlags::FALLING_EDGE))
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
        if self.flags.intersects(ArmSmmuIrqFlags::RISING_EDGE.union(ArmSmmuIrqFlags::ACTIVE_HIGH)) {
            InterruptPolarity::High
        } else {
            InterruptPolarity::Low
        }
    }
}
