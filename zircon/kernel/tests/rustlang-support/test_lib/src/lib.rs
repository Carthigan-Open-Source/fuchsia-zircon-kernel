// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#![no_std]

use core::cell::Cell;

pub const TEST_CONST: i32 = 41;

pub const DEBUG_ASSERTIONS_ENABLED: bool = cfg!(debug_assertions);

pub fn debug_assert_evaluated() -> bool {
    let evaluated = Cell::new(false);
    debug_assert!({
        evaluated.set(true);
        evaluated.get()
    });
    evaluated.get()
}
