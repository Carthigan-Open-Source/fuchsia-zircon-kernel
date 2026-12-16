// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Backend-agnostic x86 hypervisor logic shared across hardware virtualization backends.

pub(super) mod cpuid;
pub(super) mod hypercall;
pub(super) mod local_apic;
pub(super) mod msr;
pub(super) mod pv;
pub(super) mod regs;
pub(super) mod trap;
pub(super) mod vcpu_common;
pub(super) mod xcr;
