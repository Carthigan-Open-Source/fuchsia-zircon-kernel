// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! The types of x86-specific boot options, which are defined on all
//! architectures.

use boot_options_macro::{check_cpp_layout, option_enum};

/// See `kernel.x86.hwp_policy`.
#[check_cpp_layout]
#[option_enum]
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IntelHwpPolicy {
    /// Use BIOS-specified settings if available, falling back to balanced.
    #[default]
    #[value("bios-specified")]
    BiosSpecified,

    /// Use the high performance policy.
    #[value("performance")]
    Performance,

    /// Use the balanced policy.
    #[value("balanced")]
    Balanced,

    /// Use the low-power policy.
    #[value("power-save")]
    PowerSave,

    /// Use settings that give predictable performance, such as is required
    /// for benchmarking.
    #[value("stable-performance")]
    StablePerformance,
}

/// See `kernel.x86.wallclock`.
#[check_cpp_layout]
#[option_enum]
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X86WallclockType {
    #[default]
    #[value("auto")]
    AutoDetect,

    #[value("tsc")]
    Tsc,

    #[value("pit")]
    Pit,

    #[value("hpet")]
    Hpet,
}
