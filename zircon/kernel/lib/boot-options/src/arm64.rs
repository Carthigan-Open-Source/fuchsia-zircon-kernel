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
    None,
    #[default]
    Auto,
    ArchWorkaround3,
    ArchWorkaround1,
    PsciVersion,
    Smccc10,
}

/// See `kernel.arm64.atomics`.
#[check_cpp_layout]
#[option_enum]
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Arm64Atomics {
    #[default]
    Auto,
    Llsc,
    Lse,
    LseA55,
}

/// See `kernel.arm64.phys.psci-reset`.
#[check_cpp_layout]
#[option_enum]
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Arm64PhysPsciReset {
    Disabled,
    Shutdown,
    #[default]
    Reboot,
    RebootBootloader,
    RebootRecovery,
}
