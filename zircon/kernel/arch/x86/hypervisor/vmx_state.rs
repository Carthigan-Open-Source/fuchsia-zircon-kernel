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

use crate::kernel::bits::bits_shift;

// LINT.IfChange(vmx_state_offsets)
const VS_RESUME: usize = 0;

const HS_RSP: usize = VS_RESUME + 8;
const HS_XCR0: usize = HS_RSP + 8;

const GS_RAX: usize = HS_XCR0 + 8;
const GS_RCX: usize = GS_RAX + 8;
const GS_RDX: usize = GS_RCX + 8;
const GS_RBX: usize = GS_RDX + 8;
const GS_RBP: usize = GS_RBX + 8;
const GS_RSI: usize = GS_RBP + 8;
const GS_RDI: usize = GS_RSI + 8;
const GS_R8: usize = GS_RDI + 8;
const GS_R9: usize = GS_R8 + 8;
const GS_R10: usize = GS_R9 + 8;
const GS_R11: usize = GS_R10 + 8;
const GS_R12: usize = GS_R11 + 8;
const GS_R13: usize = GS_R12 + 8;
const GS_R14: usize = GS_R13 + 8;
const GS_R15: usize = GS_R14 + 8;
const GS_CR2: usize = GS_R15 + 8;
// LINT.ThenChange(
//   //zircon/kernel/arch/x86/include/arch/x86/hypervisor/vmx_state.h:vmx_state_offsets
// )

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
        (u64::from(self.edx()) << 32) | u64::from(self.eax())
    }

    /// Sets EDX:EAX to `value`, clearing the top bits of RAX and RDX to match the behavior of
    /// x86_64 instructions such as `rdmsr` (c.f. Volume 2C, RDMSR).
    pub fn set_edx_eax(&mut self, value: u64) {
        self.rax = bits_shift(value, 31, 0);
        self.rdx = bits_shift(value, 63, 32);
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

static_assert!(offset_of!(VmxState, resume) == VS_RESUME);

static_assert!(offset_of!(VmxState, host_state) + offset_of!(HostState, rsp) == HS_RSP);
static_assert!(offset_of!(VmxState, host_state) + offset_of!(HostState, xcr0) == HS_XCR0);

static_assert!(gs_offset!(rax) == GS_RAX);
static_assert!(gs_offset!(rbx) == GS_RBX);
static_assert!(gs_offset!(rcx) == GS_RCX);
static_assert!(gs_offset!(rdx) == GS_RDX);
static_assert!(gs_offset!(rdi) == GS_RDI);
static_assert!(gs_offset!(rsi) == GS_RSI);
static_assert!(gs_offset!(rbp) == GS_RBP);
static_assert!(gs_offset!(r8) == GS_R8);
static_assert!(gs_offset!(r9) == GS_R9);
static_assert!(gs_offset!(r10) == GS_R10);
static_assert!(gs_offset!(r11) == GS_R11);
static_assert!(gs_offset!(r12) == GS_R12);
static_assert!(gs_offset!(r13) == GS_R13);
static_assert!(gs_offset!(r14) == GS_R14);
static_assert!(gs_offset!(r15) == GS_R15);
static_assert!(gs_offset!(cr2) == GS_CR2);
