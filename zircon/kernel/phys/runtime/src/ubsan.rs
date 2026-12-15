// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! The custom UndefinedBehaviorSanitizer (`ubsan`) runtime for phys
//! executables: how to print the report of a failed check and how to panic.

use core::ffi::{CStr, VaList, c_char, c_void};

use boot_options::{BootOptions, CheckFailAction};
use libc::stdio::{fprintf, stdout, vfprintf};
use ubsan_custom::{Runtime, SourceLocation};

use crate::panic::{CppFinishPanic, CppPreparePanic};

unsafe extern "C" {
    /// The name of the current program, from `<phys/runtime/main.h>`.
    safe fn ProgramName() -> *const c_char;
}

struct PhysUbsan;

impl Runtime for PhysUbsan {
    fn report_start(check: &CStr, loc: &SourceLocation, caller: *mut c_void, frame: *mut c_void) {
        let filename = loc.filename().unwrap_or(c"<unknown>");

        // SAFETY: `stdout()` is a valid `FILE`, the format strings are
        // NUL-terminated, and the arguments match their conversions:
        // `ProgramName()` returns a valid NUL-terminated C string, as
        // `filename` and `check` are.
        unsafe {
            if loc.column == 0 {
                fprintf(
                    stdout(),
                    c"%s: %s:%u: *** UndefinedBehaviorSanitizer CHECK FAILED *** %s (PC=%p, FP=%p)\n"
                        .as_ptr(),
                    ProgramName(),
                    filename.as_ptr(),
                    loc.line,
                    check.as_ptr(),
                    caller,
                    frame,
                );
            } else {
                fprintf(
                    stdout(),
                    c"%s: %s:%u:%u: *** UndefinedBehaviorSanitizer CHECK FAILED *** %s (PC=%p, FP=%p)\n"
                        .as_ptr(),
                    ProgramName(),
                    filename.as_ptr(),
                    loc.line,
                    loc.column,
                    check.as_ptr(),
                    caller,
                    frame,
                );
            }
        }
    }

    // **Note:** //tools/testing/tefmocheck/check-configs.yaml matches the
    // exact fragment "SUMMARY: UndefinedBehaviorSanitizer" in console logs to
    // flag reports that should not be ignored.  So however these messages
    // change, make sure that this fragment remains identical to the precise
    // string tefmocheck matches.
    fn report_end() {
        if BootOptions::get().ubsan_action == CheckFailAction::Panic {
            // SAFETY: These are the steps of a phys panic, in order, with the
            // panic message printed in between: `stdout()` is a valid `FILE`,
            // the format string is NUL-terminated, and `ProgramName()`
            // returns a valid NUL-terminated C string for its `%s`.
            unsafe {
                CppPreparePanic();
                fprintf(
                    stdout(),
                    c"%s: *** SUMMARY: UndefinedBehaviorSanitizer ERRORS! Emergency crash! ***\n"
                        .as_ptr(),
                    ProgramName(),
                );
                CppFinishPanic()
            }
        }

        // SAFETY: `stdout()` is a valid `FILE`, the format string is
        // NUL-terminated, and `ProgramName()` returns a valid NUL-terminated
        // C string for its `%s`.
        unsafe {
            fprintf(
                stdout(),
                c"%s: *** SUMMARY: UndefinedBehaviorSanitizer ERRORS! Continuing per kernel.ubsan.panic=false... ***\n"
                    .as_ptr(),
                ProgramName(),
            );
        }
    }

    // This just prefixes each line with the program name and *** to look
    // similar to the header and footer messages.
    unsafe fn vprintf(fmt: &CStr, args: VaList<'_>) {
        // SAFETY: `stdout()` is a valid `FILE`, the first format string is
        // NUL-terminated with `ProgramName()` returning a valid
        // NUL-terminated C string for its `%s`, and the caller guarantees
        // that `fmt` and `args` are valid for `vfprintf`.
        unsafe {
            fprintf(stdout(), c"%s: *** ".as_ptr(), ProgramName());
            vfprintf(stdout(), fmt.as_ptr(), args);
        }
    }
}

ubsan_custom::runtime!(PhysUbsan);
