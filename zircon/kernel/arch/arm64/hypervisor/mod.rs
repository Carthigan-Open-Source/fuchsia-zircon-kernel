// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! ARM64 hypervisor support.

mod el2_cpu_state_ffi;
pub mod gic;
pub mod guest;
mod guest_ffi;
pub mod vmexit;
mod vmexit_ffi;
