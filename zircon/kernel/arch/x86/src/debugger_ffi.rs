// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

// TODO(https://fxbug.dev/540178114): Remove once `zircon/kernel/kernel/thread.cc` is ported to
// Rust.

use core::ffi::c_void;

use zx_status::Status;

use super::{GeneralRegsSource, debugger};

/// Returns the instruction pointer from `gregs` according to `source`
/// (`arch_get_instruction_pointer`).
///
/// # Safety
///
/// The caller must ensure that `source` is a valid [`GeneralRegsSource`] discriminant (`None`,
/// `Iframe`, or `Syscall`), and when `source` is [`GeneralRegsSource::Iframe`] (respectively
/// [`GeneralRegsSource::Syscall`]), `gregs` is non-null, aligned for, and points to a valid,
/// initialized [`super::Iframe`] (respectively [`super::SyscallRegs`]) that is not mutated during
/// the call.
// SAFETY: Unique symbol name and C ABI signature matches zircon/kernel/include/arch/debugger.h.
#[unsafe(no_mangle)]
unsafe extern "C" fn arch_get_instruction_pointer(
    source: GeneralRegsSource,
    gregs: *mut c_void,
) -> usize {
    // SAFETY: Caller guarantees `gregs` matches `source` and is valid for reads.
    unsafe { debugger::get_instruction_pointer(source, gregs) }
}

/// Sets the return instruction pointer in `gregs` to `ip` (`arch_set_return_instruction_pointer`).
///
/// # Safety
///
/// The caller must ensure that `source` is a valid [`GeneralRegsSource`] discriminant (`None`,
/// `Iframe`, or `Syscall`), and when `source` is [`GeneralRegsSource::Iframe`] (respectively
/// [`GeneralRegsSource::Syscall`]), `gregs` is non-null, aligned for, and points to a valid,
/// uniquely writable [`super::Iframe`] (respectively [`super::SyscallRegs`]) for the duration of
/// the call.
// SAFETY: Unique symbol name and C ABI signature matches zircon/kernel/include/arch/debugger.h
// (`Result<(), Status>` is niche-optimized to match `zx_status_t`).
#[unsafe(no_mangle)]
unsafe extern "C" fn arch_set_return_instruction_pointer(
    source: GeneralRegsSource,
    gregs: *mut c_void,
    ip: usize,
) -> Result<(), Status> {
    // SAFETY: Caller guarantees `gregs` matches `source` and is uniquely writable.
    unsafe { debugger::set_return_instruction_pointer(source, gregs, ip) }
}
