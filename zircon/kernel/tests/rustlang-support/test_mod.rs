// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

pub mod test_dep_pub_mod;
#[path = "test_dep_was_renamed_mod.rs"]
mod test_dep_renamed_mod;
mod test_submod;

use core::cell::Cell;

use test_submod::*;

#[unsafe(no_mangle)]
pub extern "C" fn rust_mod_fn() -> i32 {
    test_fn()
}

#[unsafe(no_mangle)]
pub extern "C" fn rust_mod_debug_assertions() -> bool {
    cfg!(debug_assertions)
}

#[unsafe(no_mangle)]
pub extern "C" fn rust_mod_debug_assert_evaluated() -> bool {
    let evaluated = Cell::new(false);
    debug_assert!({
        evaluated.set(true);
        evaluated.get()
    });
    evaluated.get()
}

#[unsafe(no_mangle)]
pub extern "C" fn rust_dep_lib_debug_assertions() -> bool {
    test_dep_pub_mod::TEST_DEP_DEBUG_ASSERTIONS
}

#[unsafe(no_mangle)]
pub extern "C" fn rust_dep_lib_debug_assert_evaluated() -> bool {
    test_dep_pub_mod::test_dep_debug_assert_evaluated()
}
