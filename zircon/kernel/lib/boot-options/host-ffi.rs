// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Temporary static library re-exporting `rust_boot_options_set` for host test callers of
//! `BootOptions::SetMany()`.

pub use boot_options::rust_boot_options_set;
