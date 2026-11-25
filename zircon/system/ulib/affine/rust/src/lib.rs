// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#![no_std]
// TODO(https://fxbug.dev/581987928): Remove `#![cfg_attr(feature = "kernel", ...)]` once compiler
// options can control atomic coverage counter updates.
#![cfg_attr(feature = "kernel", feature(coverage_attribute))]

mod ratio;
mod transform;
mod utils;

pub use ratio::{Exact, Ratio, Round};
pub use transform::{Saturate, Transform};
pub use utils::{clamp_add, clamp_sub};
