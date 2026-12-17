// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Rust counterparts of the definitions in `<phys/handoff/x86/handoff.h>`.

use core::mem::MaybeUninit;

use crate::bindings;

/// This holds (or points to) all x86-specific data that is handed off from physboot to the kernel
/// proper at boot time.
#[repr(C)]
pub struct ArchHandoff {
    // The C++ struct is empty, and so occupies a single byte of padding.
    _empty: MaybeUninit<u8>,
}

check_cpp_layout!(struct ArchHandoff as bindings::ArchPhysHandoff {
    _empty => _address,
});
