// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use boot_options::BootOptions;
use fuzz::fuzz;

#[fuzz]
fn boot_options_basic_fuzzer(input: &[u8]) {
    let mut cmdline = String::from_utf8_lossy(input).into_owned();
    let mut options = BootOptions::new();
    let mut complaints = String::new();
    options.set(&mut cmdline, &mut complaints);
}
