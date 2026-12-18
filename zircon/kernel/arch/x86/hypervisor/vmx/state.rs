// Copyright 2017 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Register state saved and restored when entering and exiting a guest.
//!
//! `vmx.S` accesses `VmxState` at the offsets defined in `<arch/x86/hypervisor/vmx_state.h>`.

use core::mem::offset_of;
use zr::static_assert;

use super::super::common::regs::{edx_eax, split_edx_eax};

/// Holds the register state used to restore a host.
#[repr(C)]
#[derive(Default)]
pub struct HostState {
    /// Host stack pointer.
    pub rsp: u64,

    /// Extended control registers.
    pub xcr0: u64,
}

/// Holds the register state of a guest that VMX does not save in the VMCS.
///
/// RIP, RSP, and RFLAGS are automatically saved by VMX in the VMCS.
#[repr(C)]
#[derive(Default)]
pub struct GuestState {
    pub rax: u64,
    pub rcx: u64,
    pub rdx: u64,
    pub rbx: u64,
    pub rbp: u64,
    pub rsi: u64,
    pub rdi: u64,
    pub r8: u64,
    pub r9: u64,
    pub r10: u64,
    pub r11: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,

    /// Control registers.
    pub cr2: u64,

    /// Extended control registers.
    pub xcr0: u64,
}

impl GuestState {
    // Convenience getters for accessing low 32-bits of common registers.

    /// Returns the low 32 bits of RAX.
    pub fn eax(&self) -> u32 {
        self.rax as u32
    }

    /// Returns the low 32 bits of RCX.
    pub fn ecx(&self) -> u32 {
        self.rcx as u32
    }

    /// Returns the low 32 bits of RDX.
    pub fn edx(&self) -> u32 {
        self.rdx as u32
    }

    /// Returns the low 32 bits of RBX.
    pub fn ebx(&self) -> u32 {
        self.rbx as u32
    }

    /// Returns the 64-bit value EDX:EAX, used by several x86_64 instructions, such as `rdmsr` and
    /// `wrmsr`.
    ///
    /// The top bits of RAX and RDX are ignored (c.f. Volume 2C, WRMSR).
    pub fn edx_eax(&self) -> u64 {
        edx_eax(self.edx(), self.eax())
    }

    /// Sets EDX:EAX to `value`, clearing the top bits of RAX and RDX to match the behavior of
    /// x86_64 instructions such as `rdmsr` (c.f. Volume 2C, RDMSR).
    pub fn set_edx_eax(&mut self, value: u64) {
        (self.rax, self.rdx) = split_edx_eax(value);
    }
}

/// Holds the register state saved and restored by `vmx_enter_asm`.
#[repr(C)]
#[derive(Default)]
pub struct VmxState {
    pub resume: bool,
    pub host_state: HostState,
    pub guest_state: GuestState,
}

/// Returns the offset of `$field` of `GuestState` within `VmxState`.
macro_rules! gs_offset {
    ($field:ident) => {
        offset_of!(VmxState, guest_state) + offset_of!(GuestState, $field)
    };
}

static_assert!(offset_of!(VmxState, resume) == hypervisor_bindings::VS_RESUME as usize);

static_assert!(
    offset_of!(VmxState, host_state) + offset_of!(HostState, rsp)
        == hypervisor_bindings::HS_RSP as usize
);
static_assert!(
    offset_of!(VmxState, host_state) + offset_of!(HostState, xcr0)
        == hypervisor_bindings::HS_XCR0 as usize
);

static_assert!(gs_offset!(rax) == hypervisor_bindings::GS_RAX as usize);
static_assert!(gs_offset!(rbx) == hypervisor_bindings::GS_RBX as usize);
static_assert!(gs_offset!(rcx) == hypervisor_bindings::GS_RCX as usize);
static_assert!(gs_offset!(rdx) == hypervisor_bindings::GS_RDX as usize);
static_assert!(gs_offset!(rdi) == hypervisor_bindings::GS_RDI as usize);
static_assert!(gs_offset!(rsi) == hypervisor_bindings::GS_RSI as usize);
static_assert!(gs_offset!(rbp) == hypervisor_bindings::GS_RBP as usize);
static_assert!(gs_offset!(r8) == hypervisor_bindings::GS_R8 as usize);
static_assert!(gs_offset!(r9) == hypervisor_bindings::GS_R9 as usize);
static_assert!(gs_offset!(r10) == hypervisor_bindings::GS_R10 as usize);
static_assert!(gs_offset!(r11) == hypervisor_bindings::GS_R11 as usize);
static_assert!(gs_offset!(r12) == hypervisor_bindings::GS_R12 as usize);
static_assert!(gs_offset!(r13) == hypervisor_bindings::GS_R13 as usize);
static_assert!(gs_offset!(r14) == hypervisor_bindings::GS_R14 as usize);
static_assert!(gs_offset!(r15) == hypervisor_bindings::GS_R15 as usize);
static_assert!(gs_offset!(cr2) == hypervisor_bindings::GS_CR2 as usize);
