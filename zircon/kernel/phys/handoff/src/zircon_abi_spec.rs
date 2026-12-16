// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Rust counterparts of the definitions in `<phys/handoff/zircon-abi-spec.h>`.

use crate::sys::{ZirconAbiSpec, ZirconAbiSpec_kMagic};

impl ZirconAbiSpec {
    /// The expected value of `magic`.
    pub const MAGIC: u64 = ZirconAbiSpec_kMagic;
}
