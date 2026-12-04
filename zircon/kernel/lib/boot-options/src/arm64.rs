// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! The types of arm64-specific boot options, which are defined on all
//! architectures.

use boot_options_macro::{check_cpp_layout, option_enum};

/// See `kernel.arm64.alternate-vbar`.
#[check_cpp_layout]
#[option_enum]
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Arm64AlternateVbar {
    #[value("none")]
    None,

    #[default]
    #[value("auto")]
    Auto,

    #[value("arch3")]
    ArchWorkaround3,

    #[value("arch1")]
    ArchWorkaround1,

    #[value("psci")]
    PsciVersion,

    #[value("smccc10")]
    Smccc10,
}

/// See `kernel.arm64.atomics`.
#[check_cpp_layout]
#[option_enum]
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Arm64Atomics {
    #[default]
    #[value("auto")]
    Auto,

    #[value("llsc")]
    Llsc,

    #[value("lse")]
    Lse,

    #[value("lse-a55")]
    LseA55,
}

/// See `kernel.arm64.phys.psci-reset`.
#[check_cpp_layout]
#[option_enum]
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Arm64PhysPsciReset {
    #[value("disabled")]
    Disabled,

    #[value("shutdown")]
    Shutdown,

    #[default]
    #[value("reboot")]
    Reboot,

    #[value("reboot-bootloader")]
    RebootBootloader,

    #[value("reboot-recovery")]
    RebootRecovery,
}
