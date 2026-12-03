// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! The types of arm64-specific boot options, which are defined on all
//! architectures.

use boot_options_macro::check_cpp_layout;

use crate::OptionType;

/// See `kernel.arm64.alternate-vbar`.
#[check_cpp_layout]
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Arm64AlternateVbar {
    None,
    Auto,
    ArchWorkaround3,
    ArchWorkaround1,
    PsciVersion,
    Smccc10,
}

impl OptionType for Arm64AlternateVbar {
    const DEFAULT: Self = Self::Auto;
}

/// See `kernel.arm64.atomics`.
#[check_cpp_layout]
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Arm64Atomics {
    Auto,
    Llsc,
    Lse,
    LseA55,
}

impl OptionType for Arm64Atomics {
    const DEFAULT: Self = Self::Auto;
}

/// See `kernel.arm64.phys.psci-reset`.
#[check_cpp_layout]
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Arm64PhysPsciReset {
    Disabled,
    Shutdown,
    Reboot,
    RebootBootloader,
    RebootRecovery,
}

impl OptionType for Arm64PhysPsciReset {
    const DEFAULT: Self = Self::Reboot;
}
