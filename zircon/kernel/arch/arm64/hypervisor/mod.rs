// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! ARM64 hypervisor support.

mod el2_cpu_state;
pub mod el2_state;
pub mod gic;
pub mod guest;
pub mod vcpu;
pub mod vmexit;

/// Virtual timer interrupt vector (PPI). See CoreLink GIC-400, Section 2.3.2 PPIs.
pub const TIMER_VECTOR: u32 = 27;
/// Number of virtual interrupt vectors tracked per VCPU.
pub const NUM_INTERRUPTS: usize = 256;
zr::static_assert!((TIMER_VECTOR as usize) < NUM_INTERRUPTS);
