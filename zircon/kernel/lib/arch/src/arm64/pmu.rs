// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use bitrs::layout;
use regio::arm64::{SysReg, spec};

/// [arm/sysreg]/pmcr_el0: Performance Monitors Control Register
pub const PMCR_EL0: SysReg<spec::PMCR_EL0, PerformanceMonitorsControlRegister> = SysReg::new();

layout!({
    /// The layout of [`PMCR_EL0`].
    pub struct PerformanceMonitorsControlRegister(u64);
    {
        let __ @ 63..32;
        let imp @ 31..24; // Implementer code
        let idcode @ 23..16; // Identification code
        let n @ 15..11; // Number of event counters implemented
        let __ @ 10..7;
        let lc @ 6; // Long cycle counter enable
        let dp @ 5; // Disable cycle counter when event counting is prohibited
        let x @ 4; // Export enable
        let d @ 3; // Clock divider (0: every cycle, 1: every 64 cycles)
        let c @ 2; // Cycle counter reset (WO, RAZ)
        let p @ 1; // Event counter reset (WO, RAZ)
        let e @ 0; // Enable
    }
});

/// [arm/sysreg]/pmcntenset_el0: Performance Monitors Count Enable Set register
pub const PMCNTENSET_EL0: SysReg<spec::PMCNTENSET_EL0, PerformanceMonitorsCountEnableRegister> =
    SysReg::new();

/// [arm/sysreg]/pmcntenclr_el0: Performance Monitors Count Enable Clear register
pub const PMCNTENCLR_EL0: SysReg<spec::PMCNTENCLR_EL0, PerformanceMonitorsCountEnableRegister> =
    SysReg::new();

layout!({
    /// The layout of [`PMCNTENSET_EL0`] and [`PMCNTENCLR_EL0`].
    pub struct PerformanceMonitorsCountEnableRegister(u64);
    {
        let __ @ 63..32;
        let c @ 31; // PMCCNTR_EL0 enable bit
        let p @ 30..0; // Event counter enable bits
    }
});

/// [arm/sysreg]/pmccfiltr_el0: Performance Monitors Cycle Count Filter Register
pub const PMCCFILTR_EL0: SysReg<spec::PMCCFILTR_EL0, PerformanceMonitorsCycleCountFilterRegister> =
    SysReg::new();

layout!({
    /// The layout of [`PMCCFILTR_EL0`].
    pub struct PerformanceMonitorsCycleCountFilterRegister(u64);
    {
        let __ @ 63..32;
        let p @ 31; // EL1 cycle counting filter (0: count, 1: prohibit)
        let u @ 30; // EL0 cycle counting filter (0: count, 1: prohibit)
        let nsk @ 29; // Non-secure EL1 cycle counting filter
        let nsu @ 28; // Non-secure EL0 cycle counting filter
        let nsh @ 27; // Non-secure EL2 cycle counting enable (0: prohibit, 1: count)
        let m @ 26; // Secure EL3 cycle counting filter
        let __ @ 25..0;
    }
});

/// [arm/sysreg]/pmuserenr_el0: Performance Monitors User Enable Register
pub const PMUSERENR_EL0: SysReg<spec::PMUSERENR_EL0, PerformanceMonitorsUserEnableRegister> =
    SysReg::new();

layout!({
    /// The layout of [`PMUSERENR_EL0`].
    pub struct PerformanceMonitorsUserEnableRegister(u64);
    {
        let __ @ 63..4;
        let er @ 3; // Event counter read enable
        let cr @ 2; // Cycle counter read enable
        let sw @ 1; // Software increment write enable
        let en @ 0; // User mode enable
    }
});
