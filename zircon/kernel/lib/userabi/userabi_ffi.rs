// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use libc::stdio::FILE;

pub fn boot_options_show(defaults: bool, out: &FILE) {
    // SAFETY: `out` points to a valid `FILE` for the duration of the call.
    unsafe { cpp_boot_options_show(defaults, out) }
}

unsafe extern "C" {
    fn cpp_boot_options_show(defaults: bool, out: *const FILE);
}
