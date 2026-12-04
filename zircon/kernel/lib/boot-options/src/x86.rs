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
    BiosSpecified,

    /// Use the high performance policy.
    Performance,

    /// Use the balanced policy.
    Balanced,

    /// Use the low-power policy.
    PowerSave,

    /// Use settings that give predictable performance, such as is required
    /// for benchmarking.
    StablePerformance,
}

/// See `kernel.x86.wallclock`.
#[check_cpp_layout]
#[option_enum]
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X86WallclockType {
    #[default]
    AutoDetect,
    Tsc,
    Pit,
    Hpet,
}
