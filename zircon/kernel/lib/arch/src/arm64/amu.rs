// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use bitrs::layout;
use regio::arm64::{SysReg, spec};

/// [arm/sysreg]/amcfgr_el0: AMCFGR_EL0, Activity Monitors Configuration Register
pub const AMCFGR_EL0: SysReg<spec::AMCFGR_EL0, ActivityMonitorsConfigurationRegister> =
    SysReg::new();

layout!({
    /// The layout of [`AMCFGR_EL0`].
    pub struct ActivityMonitorsConfigurationRegister(u64);
    {
        let __ @ 63..32;
        let ncg @ 31..28; // Number of counter groups, minus 1
        let __ @ 27..25;
        let hdbg @ 24; // Halt-on-debug supported
        let __ @ 23..14;
        let size @ 13..8; // Counter size in bits, minus 1
        let n @ 7..0; // Number of counters, minus 1
    }
});

impl ActivityMonitorsConfigurationRegister {
    /// Returns the total number of activity monitor counters implemented.
    pub const fn counters(&self) -> u32 {
        self.n() as u32 + 1
    }

    /// Returns the size of the activity monitor counters in bits.
    pub const fn counter_bits(&self) -> u32 {
        self.size() as u32 + 1
    }

    /// Returns the number of counter groups implemented.
    pub const fn counter_groups(&self) -> u32 {
        self.ncg() as u32 + 1
    }
}

/// [arm/sysreg]/amcgcr_el0: AMCGCR_EL0, Activity Monitors Counter Group
/// Configuration Register
pub const AMCGCR_EL0: SysReg<spec::AMCGCR_EL0, ActivityMonitorsCounterGroupConfigurationRegister> =
    SysReg::new();

layout!({
    /// The layout of [`AMCGCR_EL0`].
    pub struct ActivityMonitorsCounterGroupConfigurationRegister(u64);
    {
        let __ @ 63..16;
        let cg1nc @ 15..8; // Number of auxiliary (group 1) counters
        let cg0nc @ 7..0; // Number of architected (group 0) counters
    }
});

/// [arm/sysreg]/amcg1idr_el0: AMCG1IDR_EL0, Activity Monitors Counter Group 1
/// Identification Register
///
/// Only present with FEAT_AMUv1p1.
pub const AMCG1IDR_EL0: SysReg<spec::AMCG1IDR_EL0, ActivityMonitorsCounterGroup1IdRegister> =
    SysReg::new();

layout!({
    /// The layout of [`AMCG1IDR_EL0`].
    pub struct ActivityMonitorsCounterGroup1IdRegister(u64);
    {
        let __ @ 63..32;
        /// Bit n is set if `AMEVCNTVOFF1<n>_EL2` is implemented.
        let amevcntoff1 @ 31..16;
        /// Bit n is set if `AMEVCNTR1<n>_EL0` is implemented.
        let amevcntr1 @ 15..0;
    }
});

#[cfg(test)]
mod tests {
    use super::*;

    /// Tests `AMCFGR_EL0` decoding across minimal, typical, and maximum field values.
    #[test]
    fn test_decode_amcfgr() {
        let min = ActivityMonitorsConfigurationRegister::from(0);
        assert_eq!(min.counters(), 1);
        assert_eq!(min.counter_bits(), 1);
        assert_eq!(min.counter_groups(), 1);
        assert!(!min.hdbg());

        let typ = ActivityMonitorsConfigurationRegister::from(0x1100_3f06);
        assert_eq!(typ.counters(), 7);
        assert_eq!(typ.counter_bits(), 64);
        assert_eq!(typ.counter_groups(), 2);
        assert!(typ.hdbg());

        let max = ActivityMonitorsConfigurationRegister::from(0xf100_3fff);
        assert_eq!(max.counters(), 256);
        assert_eq!(max.counter_bits(), 64);
        assert_eq!(max.counter_groups(), 16);
        assert!(max.hdbg());

        assert!(!ActivityMonitorsConfigurationRegister::from(0x1000_3f03).hdbg());

        // Bits outside the defined fields do not leak into them.
        let noisy = ActivityMonitorsConfigurationRegister::from(0xffff_ffff_0eff_c000);
        assert_eq!(noisy.counters(), 1);
        assert_eq!(noisy.counter_bits(), 1);
        assert_eq!(noisy.counter_groups(), 1);
        assert!(!noisy.hdbg());
    }

    /// Tests `AMCGCR_EL0` decoding of both counter counts and that upper bits are ignored.
    #[test]
    fn test_decode_amcgcr() {
        let amcgcr = ActivityMonitorsCounterGroupConfigurationRegister::from(0x0304);
        assert_eq!(amcgcr.cg0nc(), 4);
        assert_eq!(amcgcr.cg1nc(), 3);

        let amcgcr = ActivityMonitorsCounterGroupConfigurationRegister::from(0x0004);
        assert_eq!(amcgcr.cg0nc(), 4);
        assert_eq!(amcgcr.cg1nc(), 0);

        let amcgcr = ActivityMonitorsCounterGroupConfigurationRegister::from(0x1000);
        assert_eq!(amcgcr.cg0nc(), 0);
        assert_eq!(amcgcr.cg1nc(), 16);

        let amcgcr = ActivityMonitorsCounterGroupConfigurationRegister::from(0xffff_0304);
        assert_eq!(amcgcr.cg0nc(), 4);
        assert_eq!(amcgcr.cg1nc(), 3);
    }

    /// Tests `AMCG1IDR_EL0` decoding of the two implemented-register bitmaps.
    #[test]
    fn test_decode_amcg1idr() {
        let none = ActivityMonitorsCounterGroup1IdRegister::from(0);
        assert_eq!(none.amevcntr1(), 0);
        assert_eq!(none.amevcntoff1(), 0);

        let gaps = ActivityMonitorsCounterGroup1IdRegister::from(0xffff_ffff_8001_0005);
        assert_eq!(gaps.amevcntr1(), 0x0005);
        assert_eq!(gaps.amevcntoff1(), 0x8001);
    }
}
