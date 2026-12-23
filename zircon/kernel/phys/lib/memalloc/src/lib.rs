// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#![cfg_attr(not(test), no_std)]

#[cfg_attr(not(test), expect(dead_code, reason = "not yet wired into Pool::init"))]
mod algorithm;
mod list;
mod pool;
mod range;
pub mod testing;

pub use pool::*;
pub use range::*;
