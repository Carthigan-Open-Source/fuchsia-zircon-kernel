// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! A smoke test of phys_executable()'s Rust mode.
//!
//! The crate root defines the Rust entry point and immediately hands off to
//! the C++ `CppPhysMain`, which runs the usual hello-world `TestMain`.
//!
//! TODO(https://fxbug.dev/583899526): Remove once every phys executable is a
//! Rust binary crate.

#![no_std]
#![no_main]

use core::ffi::c_void;

use phys_runtime::{BootPayload, EarlyTicks};

unsafe extern "C" {
    /// The C++ entry point, from `<phys/runtime/main.h>`.
    fn CppPhysMain(ptr: *mut c_void, ticks: EarlyTicks) -> !;
}

phys_runtime::main!(phys_main);

fn phys_main(payload: BootPayload, ticks: EarlyTicks) -> ! {
    // Safety: `payload` is the bootloader-provided argument, which is what
    // `CppPhysMain` expects.
    unsafe { CppPhysMain(payload.into_raw(), ticks) }
}
