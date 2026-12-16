// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Nulled-out RISC-V hypervisor stubs.
//!
//! There is currently no hypervisor support for RISC-V, so this module provides the minimum
//! `Guest` and `Vcpu` stubs needed for the layers above to compile cleanly.

pub mod guest;
pub mod vcpu;
