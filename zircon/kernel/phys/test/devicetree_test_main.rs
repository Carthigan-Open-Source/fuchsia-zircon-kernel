// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Crate root for devicetree boot test executables, paired with
//! devicetree-test-main.cc.

#![no_std]
#![no_main]

use core::ffi::c_void;

use phys_runtime::{BootPayload, EarlyTicks};

unsafe extern "C" {
    fn CppPhysMain(ptr: *mut c_void, ticks: EarlyTicks) -> !;
}

phys_runtime::main!(test_main);

fn test_main(payload: BootPayload, ticks: EarlyTicks) -> ! {
    // SAFETY: `BootPayload` guarantees that it wraps live, bootloader-provided
    // data, and `CppPhysMain` never returns.
    unsafe { CppPhysMain(payload.into_raw(), ticks) }
}
