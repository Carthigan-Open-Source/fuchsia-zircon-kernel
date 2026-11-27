// Copyright 2018 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#![cfg(target_arch = "aarch64")]

use super::ktrace::{VcpuExit, ktrace_vcpu_enter, ktrace_vcpu_exit};

/// FFI entry point for recording a VCPU entry ktrace duration begin event.
// SAFETY:
// - `rust_ktrace_vcpu_enter` is a globally unique symbol name in the kernel image, declared only
//   in `<hypervisor/ktrace.h>`.
// - The `extern "C" fn()` signature matches `void rust_ktrace_vcpu_enter()`.
#[unsafe(no_mangle)]
pub extern "C" fn rust_ktrace_vcpu_enter() {
    ktrace_vcpu_enter();
}

/// FFI entry point for recording a VCPU exit ktrace duration end event.
// SAFETY:
// - `rust_ktrace_vcpu_exit` is a globally unique symbol name in the kernel image, declared only
//   in `<hypervisor/ktrace.h>`.
// - The `extern "C" fn(u8, u64)` signature matches
//   `void rust_ktrace_vcpu_exit(uint8_t exit, uint64_t exit_address)`.
#[unsafe(no_mangle)]
pub extern "C" fn rust_ktrace_vcpu_exit(exit: u8, exit_address: u64) {
    let exit = VcpuExit::from_u8(exit).unwrap_or_else(|| {
        debug_assert!(false, "invalid VcpuExit discriminant {exit}");
        VcpuExit::Failure
    });
    ktrace_vcpu_exit(exit, exit_address);
}
