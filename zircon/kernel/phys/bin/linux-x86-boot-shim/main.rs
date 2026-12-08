// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Crate root for the Linux/x86 boot shims.

#![no_std]
#![no_main]

use core::ffi::c_void;

use phys_runtime::{BootPayload, EarlyTicks};

unsafe extern "C" {
    fn CppPhysMain(ptr: *mut c_void, ticks: EarlyTicks) -> !;
}

phys_runtime::main!(shim_main);

fn shim_main(payload: BootPayload, ticks: EarlyTicks) -> ! {
    // SAFETY: `BootPayload` guarantees that it wraps live, bootloader-provided
    // data, and `CppPhysMain` never returns.
    unsafe { CppPhysMain(payload.into_raw(), ticks) }
}
