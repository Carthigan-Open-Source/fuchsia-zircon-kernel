// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::pv::{PvClockState, pv_clock_update_system_time};

// TODO(https://fxbug.dev/576430432): Remove once vcpu.cc is ported to Rust.

/// FFI entry point for `pv_clock_update_system_time`.
#[unsafe(no_mangle)]
pub extern "C" fn rust_pv_clock_update_system_time(pv_clock: &mut PvClockState) {
    pv_clock_update_system_time(pv_clock)
}
