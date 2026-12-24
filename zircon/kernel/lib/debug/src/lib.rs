// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#![cfg_attr(not(test), no_std)]

#[cfg(test)]
use kprint as _;

// For use in `kernel_oops!`.
#[doc(hidden)]
pub use kprint::kprint as __kprint;

pub mod dprintf;
pub mod ltrace;

/// Banner which starts every `DRIVER OOPS` message (`tefmocheck` looks for this in logs).
// LINT.IfChange
pub const DRIVER_OOPS_BANNER: &str = "\nDRIVER OOPS\n";
// LINT.ThenChange(//tools/testing/tefmocheck/check-configs.yaml)

/// Banner which starts every `DRIVER WARNING` message.
pub const DRIVER_WARN_BANNER: &str = "\nDRIVER WARNING\n";

/// Zero-sized [`core::fmt::Write`] adapter that writes directly to the kernel console.
pub struct KernelConsoleWriter;

impl core::fmt::Write for KernelConsoleWriter {
    #[cfg(not(test))]
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        kprint::kprint!("{:s}", s);
        Ok(())
    }

    #[cfg(test)]
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        std::print!("{}", s);
        Ok(())
    }
}

#[doc(hidden)]
#[cold]
#[inline(never)]
pub fn print_with_banner(banner: &str, args: core::fmt::Arguments<'_>) {
    use core::fmt::Write as _;
    let mut writer = KernelConsoleWriter;
    let _ = writer.write_str(banner);
    let _ = writer.write_fmt(args);
}

/// A [`kprint`]-like macro which prepend's the user's message with the special
/// "ZIRCON KERNEL OOPS" tag. Automated builds look for tags like this and
/// consider their presence to indicate test failures, even if the higher level
/// test framework code thinks the test passed.
///
/// A kernel OOPS indicates the presence of a bug, however, the bug may not be
/// in the kernel itself.
///
/// # Examples
/// ```rust
/// kernel_oops!("value {} is out of range", val);
/// ```
#[macro_export]
macro_rules! kernel_oops {
    ($fmt:literal $(, $($arg:tt)*)?) => {
        $crate::__kprint!(concat!("\nZIRCON KERNEL OOPS\n", $fmt) $(, $($arg)*)?)
    };
}

/// Prints a message prefixed with [`DRIVER_OOPS_BANNER`]. The console prints line by line and
/// splits long lines, so output from other CPUs can appear inside the message.
#[macro_export]
macro_rules! driver_oops {
    ($($arg:tt)*) => {
        $crate::print_with_banner($crate::DRIVER_OOPS_BANNER, core::format_args!($($arg)*))
    };
}

/// Prints a message prefixed with [`DRIVER_WARN_BANNER`].
#[macro_export]
macro_rules! driver_warn {
    ($($arg:tt)*) => {
        $crate::print_with_banner($crate::DRIVER_WARN_BANNER, core::format_args!($($arg)*))
    };
}

#[cfg(test)]
mod tests {
    #[test]
    fn test_driver_oops_and_warn() {
        driver_oops!("test oops {}\n", 42);
        driver_warn!("test warn {}\n", "msg");
    }
}
