// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! The Rust side of the phys runtime.
//!
//! Every phys executable is a Rust binary crate that depends on this crate
//! and invokes [`main!`] once in its crate root.  That defines the
//! `phys_entry` entry point that the assembly `_start` calls, which performs
//! the common set-up and then calls the executable's main function.  This
//! crate also defines the panic handler.

#![no_std]

// kernel.phys always compiles with assert_level_2 so Rust debug assertions
// remain enabled regardless of the build-wide zx_assert_level.
#[cfg(not(debug_assertions))]
compile_error!("kernel.phys must always enable debug_assertions");

mod panic;

/// Re-exported since it appears in the signature of every phys executable's
/// main function (see [`main!`]).
pub use libarch::EarlyTicks;

use core::ffi::c_void;

// TODO(https://fxbug.dev/570645527): Remove when phys executables can
// transitively depend on boot-options solely through Rust.
use boot_options as _;

/// The bootloader-provided argument to `_start` (e.g., a pointer to a ZBI or
/// a flattened devicetree).
///
/// The only instance is minted at entry and handed to the executable's main
/// function. It deliberately does not implement `Clone`: there is exactly one
/// such argument, and whichever runtime layer interprets it consumes it.
pub struct BootPayload(*mut c_void);

impl BootPayload {
    /// Wraps the raw pointer passed to `_start`.
    ///
    /// # Safety
    ///
    /// `ptr` must be the bootloader-provided argument to `_start`, pointing to
    /// readable boot data of the format the executable expects.  Only
    /// [`main!`] should call this: it mints the one instance.
    pub unsafe fn from_raw(ptr: *mut c_void) -> Self {
        Self(ptr)
    }

    /// Consumes the payload, yielding the raw pointer passed to `_start`.
    pub fn into_raw(self) -> *mut c_void {
        self.0
    }
}

/// Defines the phys executable's entry point.
///
/// `$main` is the executable's main function, of type
/// `fn(BootPayload, EarlyTicks) -> !`.  This must be invoked exactly once, in
/// the crate root.
///
/// ```ignore
/// use phys_runtime::{BootPayload, EarlyTicks};
///
/// phys_runtime::main!(phys_main);
///
/// fn phys_main(payload: BootPayload, ticks: EarlyTicks) -> ! { ... }
/// ```
#[macro_export]
macro_rules! main {
    ($main:path) => {
        /// The entry point called by `_start` once the full compiler ABI is
        /// installed. The first argument is passed along from the bootloader
        /// and the second is the earliest possible time sample at entry.
        ///
        /// # Safety
        ///
        /// `ptr` must be the bootloader-provided argument, pointing to
        /// readable boot data of the format this executable expects.
        #[unsafe(no_mangle)]
        unsafe extern "C" fn phys_entry(
            ptr: *mut ::core::ffi::c_void,
            ticks: $crate::EarlyTicks,
        ) -> ! {
            let main: fn($crate::BootPayload, $crate::EarlyTicks) -> ! = $main;
            // SAFETY: `ptr` is the bootloader-provided argument to `_start`,
            // per this function's own safety contract, and this is the only
            // place a `BootPayload` is minted.
            let payload = unsafe { $crate::BootPayload::from_raw(ptr) };
            main(payload, ticks)
        }
    };
}
