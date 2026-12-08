// Copyright 2021 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Boot options console commands (`showopt`).

use core::ffi::c_int;
use core::fmt::Write as _;
use core::slice;

use boot_options::BootOptions;
use debug::KernelConsoleWriter;

use crate::console::{CMD_AVAIL_NORMAL, CmdArgs, static_command};

/// # Safety
///
/// `argv` must point to a valid array of at least `argc` [`CmdArgs`] elements, where `argc >= 1`
/// and each element's `arg_str` is a valid null-terminated C string.
unsafe extern "C" fn show(argc: c_int, argv: *const CmdArgs, _flags: u32) -> c_int {
    if argc <= 0 || argv.is_null() {
        return -1;
    }
    // SAFETY: `argc > 0` and `argv` is non-null; caller guarantees `argv` is valid for `argc`
    // elements.
    let argv = unsafe { slice::from_raw_parts(argv, argc as usize) };
    let mut out = KernelConsoleWriter;

    // Only the options whose names begin with the prefix are shown, which is
    // all of them if no prefix is given.
    let prefix = match argv {
        [_] => "",
        [_, prefix] => prefix.as_str(),
        _ => {
            let _ = writeln!(out, "usage: showopt [<prefix>]");
            let _ = writeln!(
                out,
                "Shows the options whose names begin with <prefix>, or all if omitted."
            );
            return -1;
        }
    };
    BootOptions::get().for_each_option(&mut |name, value, default| {
        if name.starts_with(prefix) {
            let _ = writeln!(out, "{name}={value} (default {name}={default})");
        }
    });
    0
}

static_command!(
    CMD_SHOWOPT,
    c"showopt".as_ptr(),
    c"Show boot options (from kernel cmdline)".as_ptr(),
    show,
    CMD_AVAIL_NORMAL
);
