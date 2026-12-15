// Copyright 2023 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Kernel UndefinedBehaviorSanitizer (`ubsan`) custom diagnostic reporting runtime.

use core::ffi::{CStr, VaList, c_void};

use boot_options::{BootOptions, CheckFailAction};
use kprint::kprint;
use libc::stdio::{fprintf, stdout, vfprintf};
use ubsan_custom::{Runtime, SourceLocation};

use crate::crashlog::STDOUT_PANIC_BUFFER;
use crate::platform_rs::power::{
    PlatformHaltAction, ZirconCrashReason, platform_halt, platform_panic_start,
};

fn must_panic() -> bool {
    BootOptions::get().ubsan_action == CheckFailAction::Panic
}

/// The kernel's custom ubsan runtime: how it prints the report of a failed check and what it
/// does about it, per the `kernel.ubsan.action` boot option.
struct KernelUbsan;

impl Runtime for KernelUbsan {
    fn report_start(check: &CStr, loc: &SourceLocation, caller: *mut c_void, frame: *mut c_void) {
        let must_panic = must_panic();
        if must_panic {
            platform_panic_start();
        }

        let stream = if must_panic { STDOUT_PANIC_BUFFER.as_mut_ptr() } else { stdout() };
        let kind = if must_panic { c"PANIC".as_ptr() } else { c"OOPS".as_ptr() };
        // SAFETY: `stream` is a valid `File`, the format string is NUL-terminated, and the
        // arguments match `%s`, `%p`, `%p`.
        unsafe {
            fprintf(
                stream,
                c"\n*** ZIRCON KERNEL %s (caller pc: %p, stack frame: %p):\n*** ".as_ptr(),
                kind,
                caller,
                frame,
            );
        }

        let filename = loc.filename().unwrap_or(c"<unknown>");

        // SAFETY: `STDOUT_PANIC_BUFFER` is a valid `File`, the format string is NUL-terminated,
        // and `filename` and `check` are NUL-terminated C strings for its `%s` conversions.
        unsafe {
            fprintf(
                STDOUT_PANIC_BUFFER.as_mut_ptr(),
                c"UBSAN CHECK FAILED at (%s:%d): %s\n".as_ptr(),
                filename.as_ptr(),
                loc.line,
                check.as_ptr(),
            );
        }
    }

    /// Halts the system on panic.
    fn report_end() {
        if must_panic() {
            // SAFETY: `STDOUT_PANIC_BUFFER` is a valid `File` and the format string is
            // NUL-terminated.
            unsafe {
                fprintf(STDOUT_PANIC_BUFFER.as_mut_ptr(), c"\n".as_ptr());
            }
            platform_halt(PlatformHaltAction::Halt, ZirconCrashReason::Panic);
        } else {
            kprint!("\n");
        }
    }

    unsafe fn vprintf(fmt: &CStr, args: VaList<'_>) {
        let stream = if must_panic() { STDOUT_PANIC_BUFFER.as_mut_ptr() } else { stdout() };
        // SAFETY: `stream` is a valid `File` and caller guarantees `fmt` and `args` are valid for
        // `vfprintf`.
        unsafe {
            vfprintf(stream, fmt.as_ptr(), args);
        }
    }
}

ubsan_custom::runtime!(KernelUbsan);
