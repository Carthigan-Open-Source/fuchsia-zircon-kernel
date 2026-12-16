// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

/// Temporary GDT defined in assembly is used during AP/BP setup process.
use super::descriptor::TempGdt;

unsafe extern "C" {
    #[link_name = "_temp_gdt"]
    pub(super) static TEMP_GDT: TempGdt;

    #[link_name = "_temp_gdt_end"]
    pub(super) static TEMP_GDT_END: u8;
}
