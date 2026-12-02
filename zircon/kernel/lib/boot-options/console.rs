// Copyright 2021 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Boot options console commands (`showopt`).

use core::ffi::c_int;

use boot_options::BootOptions;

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
    let argv = unsafe { core::slice::from_raw_parts(argv, argc as usize) };
    if argc > 1 {
        let mut result: c_int = 0;
        for arg in &argv[1..] {
            result |= BootOptions::get().show_key(arg.as_str());
        }
        return result;
    }

    BootOptions::get().show();
    0
}

static_command!(
    CMD_SHOWOPT,
    c"showopt".as_ptr(),
    c"Show boot options (from kernel cmdline)".as_ptr(),
    show,
    CMD_AVAIL_NORMAL
);
