// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Backend-agnostic x86 guest register helpers.

use core::mem::size_of;
use debug::dprintf;
use zr::static_assert;
use zx_status::Status;
use zx_types::zx_vcpu_io_t;

use crate::arch_rs::x86::interrupts::{
    X86_INT_ALIGNMENT_CHECK, X86_INT_DOUBLE_FAULT, X86_INT_GP_FAULT, X86_INT_INVALID_TSS,
    X86_INT_PAGE_FAULT, X86_INT_SEGMENT_NOT_PRESENT, X86_INT_STACK_FAULT, X86InterruptVector,
};
use crate::arch_rs::x86::registers::{
    X86_CR0_CD, X86_CR0_NW, X86_EFER_LMA, X86_FLAGS_RESERVED_ONES, X86_FLAGS_USER,
};
use crate::kernel::bits::bits_shift;

/// Copies all 15 general-purpose registers other than RSP between two structs with matching fields
/// (such as `GuestState` and `zx_vcpu_state_t`).
macro_rules! register_copy {
    ($out:expr, $in:expr) => {{
        let out = $out;
        let r#in = $in;
        out.rax = r#in.rax;
        out.rcx = r#in.rcx;
        out.rdx = r#in.rdx;
        out.rbx = r#in.rbx;
        out.rbp = r#in.rbp;
        out.rsi = r#in.rsi;
        out.rdi = r#in.rdi;
        out.r8 = r#in.r8;
        out.r9 = r#in.r9;
        out.r10 = r#in.r10;
        out.r11 = r#in.r11;
        out.r12 = r#in.r12;
        out.r13 = r#in.r13;
        out.r14 = r#in.r14;
        out.r15 = r#in.r15;
    }};
}
pub(in super::super) use register_copy;

/// Stores `value` in the low 32 bits of `reg`, preserving the upper 32 bits.
#[inline]
pub(super) fn set_low32(reg: &mut u64, value: u32) {
    *reg = (*reg & !u64::from(u32::MAX)) | u64::from(value);
}

/// Returns the 64-bit value `EDX:EAX`, used by x86_64 instructions such as `rdmsr`, `wrmsr`, and
/// `xsetbv`.
///
/// The top 32 bits of RAX and RDX are ignored (c.f. Intel SDM Vol. 2C, WRMSR).
#[inline]
pub(in super::super) fn edx_eax(edx: u32, eax: u32) -> u64 {
    (u64::from(edx) << 32) | u64::from(eax)
}

/// Splits `value` into `(rax, rdx)` representing `EDX:EAX`, clearing the top 32 bits of both
/// registers to match the behavior of x86_64 instructions such as `rdmsr` (c.f. Intel SDM Vol. 2C,
/// RDMSR).
#[inline]
pub(in super::super) fn split_edx_eax(value: u64) -> (u64, u64) {
    (bits_shift(value, 31, 0), bits_shift(value, 63, 32))
}

/// Returns the default operand size (in bytes) for a guest code segment given `IA32_EFER`, CS.L,
/// and CS.D/B.
#[inline]
pub(in super::super) fn default_operand_size(
    efer: u64,
    cs_long_mode: bool,
    cs_default_32bit: bool,
) -> u8 {
    // See Intel SDM Vol. 3, Section 5.2.1.
    if (efer & X86_EFER_LMA) != 0 && cs_long_mode {
        // IA32-e 64-bit mode.
        4
    } else if cs_default_32bit {
        // CS.D set (and not 64-bit mode).
        4
    } else {
        // CS.D clear (and not 64-bit mode).
        2
    }
}

/// Extracts the user-visible RFLAGS bits reported by `zx_vcpu_read_state`.
#[inline]
pub(in super::super) fn read_user_rflags(guest_rflags: u64) -> u64 {
    guest_rflags & X86_FLAGS_USER
}

/// Applies user-visible RFLAGS bits from `requested_rflags` onto `current_rflags()` if bit 1
/// (`X86_FLAGS_RESERVED_ONES`) is set in `requested_rflags`.
///
/// `current_rflags` is evaluated lazily only when `X86_FLAGS_RESERVED_ONES` is set.
#[inline]
pub(in super::super) fn apply_user_rflags(
    current_rflags: impl FnOnce() -> u64,
    requested_rflags: u64,
) -> Option<u64> {
    if requested_rflags & X86_FLAGS_RESERVED_ONES != 0 {
        Some((current_rflags() & !X86_FLAGS_USER) | (requested_rflags & X86_FLAGS_USER))
    } else {
        None
    }
}

/// Applies a pending I/O read result from `io_state` into the low bytes of guest `rax`.
#[inline]
pub(in super::super) fn write_io_rax(rax: &mut u64, io_state: &zx_vcpu_io_t) -> Result<(), Status> {
    if (io_state.access_size != 1) && (io_state.access_size != 2) && (io_state.access_size != 4) {
        core::hint::cold_path();
        return Err(Status::INVALID_ARGS);
    }
    static_assert!(size_of::<u64>() >= 4);
    let mut bytes = rax.to_ne_bytes();
    let access_size = usize::from(io_state.access_size);
    bytes[..access_size].copy_from_slice(&io_state.data[..access_size]);
    *rax = u64::from_ne_bytes(bytes);
    Ok(())
}

/// Returns whether the CR0 cache control bits are invalid (`CD=0` and `NW=1`), which must generate
/// `#GP(0)` per Intel SDM Vol. 3, Table 11-5 and AMD APM Vol. 2.
#[inline]
pub(in super::super) fn cr0_cache_bits_invalid(cr0: u64) -> bool {
    (cr0 & X86_CR0_CD) == 0 && (cr0 & X86_CR0_NW) != 0
}

/// Returns whether the x86 exception `vector` pushes an error code onto the stack.
#[inline]
pub(in super::super) fn has_error_code(vector: u32) -> bool {
    let Ok(vector) = u8::try_from(vector) else {
        core::hint::cold_path();
        return false;
    };
    matches!(
        X86InterruptVector(vector),
        X86_INT_DOUBLE_FAULT
            | X86_INT_INVALID_TSS
            | X86_INT_SEGMENT_NOT_PRESENT
            | X86_INT_STACK_FAULT
            | X86_INT_GP_FAULT
            | X86_INT_PAGE_FAULT
            | X86_INT_ALIGNMENT_CHECK
    )
}

/// Snapshot of guest registers for diagnostic logging on unhandled VM exits.
pub(in super::super) struct GuestRegDump {
    pub(in super::super) rax: u64,
    pub(in super::super) rcx: u64,
    pub(in super::super) rdx: u64,
    pub(in super::super) rbx: u64,
    pub(in super::super) rbp: u64,
    pub(in super::super) rsi: u64,
    pub(in super::super) rdi: u64,
    pub(in super::super) r8: u64,
    pub(in super::super) r9: u64,
    pub(in super::super) r10: u64,
    pub(in super::super) r11: u64,
    pub(in super::super) r12: u64,
    pub(in super::super) r13: u64,
    pub(in super::super) r14: u64,
    pub(in super::super) r15: u64,
    pub(in super::super) rip: u64,
    pub(in super::super) cr2: u64,
    pub(in super::super) xcr0: u64,
}

/// Logs a guest's GPRs, RIP, CR2, and XCR0 for diagnostics.
#[cold]
#[inline(never)]
pub(in super::super) fn dump_guest_regs(regs: &GuestRegDump) {
    dprintf!(
        INFO,
        " RAX: {:#18x}  RCX: {:#18x}  RDX: {:#18x}  RBX: {:#18x}\n",
        regs.rax,
        regs.rcx,
        regs.rdx,
        regs.rbx
    );
    dprintf!(
        INFO,
        " RSP:  xxxxxxxx xxxxxxxx  RBP: {:#18x}  RSI: {:#18x}  RDI: {:#18x}\n",
        regs.rbp,
        regs.rsi,
        regs.rdi
    );
    dprintf!(
        INFO,
        "  R8: {:#18x}   R9: {:#18x}  R10: {:#18x}  R11: {:#18x}\n",
        regs.r8,
        regs.r9,
        regs.r10,
        regs.r11
    );
    dprintf!(
        INFO,
        " R12: {:#18x}  R13: {:#18x}  R14: {:#18x}  R15: {:#18x}\n",
        regs.r12,
        regs.r13,
        regs.r14,
        regs.r15
    );
    dprintf!(INFO, " RIP: {:#18x}  CR2: {:#18x} XCR0: {:#18x}\n", regs.rip, regs.cr2, regs.xcr0);
}
