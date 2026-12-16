// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Intel VMX hardware virtualization backend.

pub(in super::super) mod cpu_state;
pub(super) mod guest;
pub(in super::super) mod invalidate;
mod state;
pub(super) mod vcpu;
mod vmcs;
mod vmexit;
