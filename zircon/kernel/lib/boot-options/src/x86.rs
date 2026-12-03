// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! The types of x86-specific boot options, which are defined on all
//! architectures.

use boot_options_macro::check_cpp_layout;

use crate::OptionType;

/// See `kernel.x86.hwp_policy`.
#[check_cpp_layout]
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IntelHwpPolicy {
    /// Use BIOS-specified settings if available, falling back to balanced.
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

impl OptionType for IntelHwpPolicy {
    const DEFAULT: Self = Self::BiosSpecified;
}

/// See `kernel.x86.wallclock`.
#[check_cpp_layout]
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X86WallclockType {
    AutoDetect,
    Tsc,
    Pit,
    Hpet,
}

impl OptionType for X86WallclockType {
    const DEFAULT: Self = Self::AutoDetect;
}
