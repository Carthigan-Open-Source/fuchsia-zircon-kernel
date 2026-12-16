// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! AMD SVM Virtual Machine Control Block (VMCB) layout, constants, and RAII guard.
//!
//! Field offsets and bit definitions follow AMD64 Architecture Programmer's Manual,
//! Volume 2: System Programming, Chapter 15 and Appendices B and C.

use core::mem::{align_of, offset_of, size_of};
use core::ptr::NonNull;
use pin_init::Zeroable;
use zr::static_assert;

use super::super::common::regs::has_error_code;
use super::super::common::trap::IoInfo;
use super::state::{SvmState, svm_enter_asm};
#[cfg(ktest)]
use crate::arch_rs::ops::num_spinlocks_held;
use crate::arch_rs::x86::interrupts::{X86_INT_NMI, X86_INT_PLATFORM_BASE};
use crate::arch_rs::{
    InterruptSavedState, arch_interrupt_restore, arch_interrupt_save, blocking_disallowed,
    ints_disabled, set_blocking_disallowed,
};
#[cfg(ktest)]
use crate::hypervisor::page::PagePtr;
use crate::hypervisor::state_invalidator::Invalidate;
use crate::kernel::auto_preempt_disabler::AutoPreemptDisabler;
use crate::kernel::types::PAddr;
use crate::vm::physmap;

// -----------------------------------------------------------------------------
// CR / DR / Exception intercept bitmasks (VMCB offsets 0x000, 0x004, 0x008)
// -----------------------------------------------------------------------------

/// Returns the `intercept_cr` bit for intercepting reads of `CR{cr}` (`0..16`).
#[inline]
pub(super) const fn intercept_cr_read(cr: u8) -> u32 {
    assert!(cr < 16);
    1u32 << (cr as u32)
}

/// Returns the `intercept_cr` bit for intercepting writes to `CR{cr}` (`0..16`).
#[inline]
pub(super) const fn intercept_cr_write(cr: u8) -> u32 {
    assert!(cr < 16);
    1u32 << (16 + cr as u32)
}

/// Returns the `intercept_dr` bit for intercepting reads of `DR{dr}` (`0..16`).
#[inline]
pub(super) const fn intercept_dr_read(dr: u8) -> u32 {
    assert!(dr < 16);
    1u32 << (dr as u32)
}

/// Returns the `intercept_dr` bit for intercepting writes to `DR{dr}` (`0..16`).
#[inline]
pub(super) const fn intercept_dr_write(dr: u8) -> u32 {
    assert!(dr < 16);
    1u32 << (16 + dr as u32)
}

/// Returns the `intercept_exceptions` bit for intercepting exception `vector`
/// (`0..X86_INT_PLATFORM_BASE`).
#[inline]
pub(super) const fn intercept_exception(vector: u8) -> u32 {
    assert!(vector < X86_INT_PLATFORM_BASE.0);
    1u32 << (vector as u32)
}

pub(super) const INTERCEPT_CR0_READ: u32 = intercept_cr_read(0);
pub(super) const INTERCEPT_CR3_READ: u32 = intercept_cr_read(3);
pub(super) const INTERCEPT_CR4_READ: u32 = intercept_cr_read(4);
pub(super) const INTERCEPT_CR8_READ: u32 = intercept_cr_read(8);
pub(super) const INTERCEPT_CR0_WRITE: u32 = intercept_cr_write(0);
pub(super) const INTERCEPT_CR3_WRITE: u32 = intercept_cr_write(3);
pub(super) const INTERCEPT_CR4_WRITE: u32 = intercept_cr_write(4);
pub(super) const INTERCEPT_CR8_WRITE: u32 = intercept_cr_write(8);

// -----------------------------------------------------------------------------
// Miscellaneous intercept vector 1 (VMCB offset 0x00C)
// -----------------------------------------------------------------------------

pub(super) const INTERCEPT_MISC1_INTR: u32 = 1 << 0;
pub(super) const INTERCEPT_MISC1_NMI: u32 = 1 << 1;
pub(super) const INTERCEPT_MISC1_SMI: u32 = 1 << 2;
pub(super) const INTERCEPT_MISC1_INIT: u32 = 1 << 3;
pub(super) const INTERCEPT_MISC1_VINTR: u32 = 1 << 4;
pub(super) const INTERCEPT_MISC1_CR0_SEL_WRITE: u32 = 1 << 5;
pub(super) const INTERCEPT_MISC1_IDTR_READ: u32 = 1 << 6;
pub(super) const INTERCEPT_MISC1_GDTR_READ: u32 = 1 << 7;
pub(super) const INTERCEPT_MISC1_LDTR_READ: u32 = 1 << 8;
pub(super) const INTERCEPT_MISC1_TR_READ: u32 = 1 << 9;
pub(super) const INTERCEPT_MISC1_IDTR_WRITE: u32 = 1 << 10;
pub(super) const INTERCEPT_MISC1_GDTR_WRITE: u32 = 1 << 11;
pub(super) const INTERCEPT_MISC1_LDTR_WRITE: u32 = 1 << 12;
pub(super) const INTERCEPT_MISC1_TR_WRITE: u32 = 1 << 13;
pub(super) const INTERCEPT_MISC1_RDTSC: u32 = 1 << 14;
pub(super) const INTERCEPT_MISC1_RDPMC: u32 = 1 << 15;
pub(super) const INTERCEPT_MISC1_PUSHF: u32 = 1 << 16;
pub(super) const INTERCEPT_MISC1_POPF: u32 = 1 << 17;
pub(super) const INTERCEPT_MISC1_CPUID: u32 = 1 << 18;
pub(super) const INTERCEPT_MISC1_RSM: u32 = 1 << 19;
pub(super) const INTERCEPT_MISC1_IRET: u32 = 1 << 20;
pub(super) const INTERCEPT_MISC1_INTN: u32 = 1 << 21;
pub(super) const INTERCEPT_MISC1_INVD: u32 = 1 << 22;
pub(super) const INTERCEPT_MISC1_PAUSE: u32 = 1 << 23;
pub(super) const INTERCEPT_MISC1_HLT: u32 = 1 << 24;
pub(super) const INTERCEPT_MISC1_INVLPG: u32 = 1 << 25;
pub(super) const INTERCEPT_MISC1_INVLPGA: u32 = 1 << 26;
pub(super) const INTERCEPT_MISC1_IOIO_PROT: u32 = 1 << 27;
pub(super) const INTERCEPT_MISC1_MSR_PROT: u32 = 1 << 28;
pub(super) const INTERCEPT_MISC1_TASK_SWITCH: u32 = 1 << 29;
pub(super) const INTERCEPT_MISC1_FERR_FREEZE: u32 = 1 << 30;
pub(super) const INTERCEPT_MISC1_SHUTDOWN: u32 = 1 << 31;

// -----------------------------------------------------------------------------
// Miscellaneous intercept vector 2 (VMCB offset 0x010)
// -----------------------------------------------------------------------------

/// Intercept `VMRUN` (architecturally required to be set in every valid VMCB).
pub(super) const INTERCEPT_MISC2_VMRUN: u32 = 1 << 0;
pub(super) const INTERCEPT_MISC2_VMMCALL: u32 = 1 << 1;
pub(super) const INTERCEPT_MISC2_VMLOAD: u32 = 1 << 2;
pub(super) const INTERCEPT_MISC2_VMSAVE: u32 = 1 << 3;
pub(super) const INTERCEPT_MISC2_STGI: u32 = 1 << 4;
pub(super) const INTERCEPT_MISC2_CLGI: u32 = 1 << 5;
pub(super) const INTERCEPT_MISC2_SKINIT: u32 = 1 << 6;
pub(super) const INTERCEPT_MISC2_RDTSCP: u32 = 1 << 7;
pub(super) const INTERCEPT_MISC2_ICEBP: u32 = 1 << 8;
pub(super) const INTERCEPT_MISC2_WBINVD: u32 = 1 << 9;
pub(super) const INTERCEPT_MISC2_MONITOR: u32 = 1 << 10;
pub(super) const INTERCEPT_MISC2_MWAIT: u32 = 1 << 11;
pub(super) const INTERCEPT_MISC2_MWAIT_COND: u32 = 1 << 12;
pub(super) const INTERCEPT_MISC2_XSETBV: u32 = 1 << 13;
pub(super) const INTERCEPT_MISC2_RDPRU: u32 = 1 << 14;
pub(super) const INTERCEPT_MISC2_EFER_WRITE_TRAP: u32 = 1 << 15;

// -----------------------------------------------------------------------------
// Miscellaneous intercept vector 3 (VMCB offset 0x014)
// -----------------------------------------------------------------------------

pub(super) const INTERCEPT_MISC3_INVLPGB: u32 = 1 << 0;
pub(super) const INTERCEPT_MISC3_INVLPGB_ILLEGAL: u32 = 1 << 1;
pub(super) const INTERCEPT_MISC3_INVPCID: u32 = 1 << 2;
pub(super) const INTERCEPT_MISC3_MCOMMIT: u32 = 1 << 3;
pub(super) const INTERCEPT_MISC3_TLBSYNC: u32 = 1 << 4;
pub(super) const INTERCEPT_MISC3_BUS_LOCK: u32 = 1 << 5;
pub(super) const INTERCEPT_MISC3_IDLE_HLT: u32 = 1 << 6;

// -----------------------------------------------------------------------------
// Nested paging / interrupt state / VMCB clean bits
// -----------------------------------------------------------------------------

/// `VmcbControlArea::nested_ctl` bit enabling Nested Paging (NPT).
pub(super) const NESTED_CTL_NP_ENABLE: u64 = 1 << 0;

/// `VmcbControlArea::int_state` bit indicating the guest is in an interrupt shadow.
pub(super) const INT_STATE_INTERRUPT_SHADOW: u64 = 1 << 0;

// VMCB Clean Bits (AMD APM Vol. 2, Table 15-3; offset 0x0C0).
pub(super) const VMCB_CLEAN_INTERCEPTS: u32 = 1 << 0;
pub(super) const VMCB_CLEAN_IOPM: u32 = 1 << 1;
pub(super) const VMCB_CLEAN_ASID: u32 = 1 << 2;
pub(super) const VMCB_CLEAN_TPR: u32 = 1 << 3;
pub(super) const VMCB_CLEAN_NP: u32 = 1 << 4;
pub(super) const VMCB_CLEAN_CRX: u32 = 1 << 5;
pub(super) const VMCB_CLEAN_DRX: u32 = 1 << 6;
pub(super) const VMCB_CLEAN_DT: u32 = 1 << 7;
pub(super) const VMCB_CLEAN_SEG: u32 = 1 << 8;
pub(super) const VMCB_CLEAN_CR2: u32 = 1 << 9;
pub(super) const VMCB_CLEAN_LBR: u32 = 1 << 10;
pub(super) const VMCB_CLEAN_AVIC: u32 = 1 << 11;
pub(super) const VMCB_CLEAN_CET: u32 = 1 << 12;

// -----------------------------------------------------------------------------
// Compact 12-bit SVM segment attribute bits (AMD APM Vol. 2, Section 15.5.1)
// -----------------------------------------------------------------------------

pub(super) const SEG_ATTRIB_TYPE_A: u16 = 1 << 0;
pub(super) const SEG_ATTRIB_TYPE_W: u16 = 1 << 1;
pub(super) const SEG_ATTRIB_TYPE_E: u16 = 1 << 2;
pub(super) const SEG_ATTRIB_TYPE_CODE: u16 = 1 << 3;
pub(super) const SEG_ATTRIB_S: u16 = 1 << 4;
pub(super) const SEG_ATTRIB_DPL_SHIFT: u32 = 5;
pub(super) const SEG_ATTRIB_DPL_MASK: u16 = 3 << SEG_ATTRIB_DPL_SHIFT;
pub(super) const SEG_ATTRIB_P: u16 = 1 << 7;
pub(super) const SEG_ATTRIB_AVL: u16 = 1 << 8;
/// Long mode (64-bit code segment) - bit 9 in SVM compact format (vs bit 13 in VMX).
pub(super) const SEG_ATTRIB_L: u16 = 1 << 9;
/// Default operand size (D/B) - bit 10 in SVM compact format (vs bit 14 in VMX).
pub(super) const SEG_ATTRIB_DB: u16 = 1 << 10;
/// Granularity (G) - bit 11 in SVM compact format (vs bit 15 in VMX).
pub(super) const SEG_ATTRIB_G: u16 = 1 << 11;

/// Busy 64-bit / 32-bit TSS system segment type.
pub(super) const SEG_ATTRIB_TSS_BUSY: u16 = 0x0b;
/// Default present writable data segment attributes (A | W | S | P).
pub(super) const SEG_ATTRIB_DATA_DEFAULT: u16 =
    SEG_ATTRIB_TYPE_A | SEG_ATTRIB_TYPE_W | SEG_ATTRIB_S | SEG_ATTRIB_P;

/// Segment register representation in the VMCB state-save area.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Zeroable)]
pub(super) struct Segment {
    pub(super) selector: u16,
    /// Compact 12-bit segment attribute format (descriptor bits `[55:52, 47:40]`).
    pub(super) attrib: u16,
    pub(super) limit: u32,
    pub(super) base: u64,
}

impl Segment {
    /// Returns whether the Present (`P`) attribute bit is set.
    #[inline]
    pub(super) const fn is_present(self) -> bool {
        (self.attrib & SEG_ATTRIB_P) != 0
    }

    /// Returns whether the Long-mode (`L`) attribute bit is set.
    #[inline]
    pub(super) const fn is_long_mode(self) -> bool {
        (self.attrib & SEG_ATTRIB_L) != 0
    }

    /// Returns whether the Default 32-bit (`D/B`) attribute bit is set.
    #[inline]
    pub(super) const fn is_default_32bit(self) -> bool {
        (self.attrib & SEG_ATTRIB_DB) != 0
    }

    /// Returns the descriptor privilege level (`DPL`, `0..=3`).
    #[inline]
    pub(super) const fn dpl(self) -> u8 {
        ((self.attrib & SEG_ATTRIB_DPL_MASK) >> SEG_ATTRIB_DPL_SHIFT) as u8
    }
}

/// VMCB `TLB_CONTROL` byte (VMCB offset `0x05C`, AMD APM Vol. 2, Section 15.16).
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Zeroable)]
pub(super) struct TlbControl(pub(super) u8);

impl TlbControl {
    /// Do not flush TLB entries on `VMRUN`.
    pub(super) const DO_NOTHING: Self = Self(0x00);
    /// Flush entire TLB (all ASIDs).
    pub(super) const FLUSH_ALL: Self = Self(0x01);
    /// Flush all TLB entries tagged with `VMCB.guest_asid` (requires `FlushByAsid`).
    pub(super) const FLUSH_ASID: Self = Self(0x03);
    /// Flush non-global TLB entries tagged with `VMCB.guest_asid` (requires `FlushByAsid`).
    pub(super) const FLUSH_ASID_NON_GLOBAL: Self = Self(0x07);
}

/// VMCB `EXITCODE` value (VMCB offset `0x070`, AMD APM Vol. 2, Appendix C).
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Zeroable)]
pub(super) struct ExitCode(pub(super) u64);

impl ExitCode {
    pub(super) const CR0_READ: Self = Self(0x000);
    pub(super) const CR3_READ: Self = Self(0x003);
    pub(super) const CR4_READ: Self = Self(0x004);
    pub(super) const CR8_READ: Self = Self(0x008);

    pub(super) const CR0_WRITE: Self = Self(0x010);
    pub(super) const CR3_WRITE: Self = Self(0x013);
    pub(super) const CR4_WRITE: Self = Self(0x014);
    pub(super) const CR8_WRITE: Self = Self(0x018);

    pub(super) const DR0_READ: Self = Self(0x020);
    pub(super) const DR0_WRITE: Self = Self(0x030);

    pub(super) const EXCP_BASE: Self = Self(0x040);
    pub(super) const EXCP_DE: Self = Self(0x040);
    pub(super) const EXCP_DB: Self = Self(0x041);
    pub(super) const EXCP_BP: Self = Self(0x043);
    pub(super) const EXCP_UD: Self = Self(0x046);
    pub(super) const EXCP_NM: Self = Self(0x047);
    pub(super) const EXCP_GP: Self = Self(0x04d);
    pub(super) const EXCP_PF: Self = Self(0x04e);

    pub(super) const INTR: Self = Self(0x060);
    pub(super) const NMI: Self = Self(0x061);
    pub(super) const SMI: Self = Self(0x062);
    pub(super) const INIT: Self = Self(0x063);
    pub(super) const VINTR: Self = Self(0x064);
    pub(super) const CR0_SEL_WRITE: Self = Self(0x065);
    pub(super) const IDTR_READ: Self = Self(0x066);
    pub(super) const GDTR_READ: Self = Self(0x067);
    pub(super) const LDTR_READ: Self = Self(0x068);
    pub(super) const TR_READ: Self = Self(0x069);
    pub(super) const IDTR_WRITE: Self = Self(0x06a);
    pub(super) const GDTR_WRITE: Self = Self(0x06b);
    pub(super) const LDTR_WRITE: Self = Self(0x06c);
    pub(super) const TR_WRITE: Self = Self(0x06d);
    pub(super) const RDTSC: Self = Self(0x06e);
    pub(super) const RDPMC: Self = Self(0x06f);
    pub(super) const PUSHF: Self = Self(0x070);
    pub(super) const POPF: Self = Self(0x071);
    pub(super) const CPUID: Self = Self(0x072);
    pub(super) const RSM: Self = Self(0x073);
    pub(super) const IRET: Self = Self(0x074);
    pub(super) const SWINT: Self = Self(0x075);
    pub(super) const INVD: Self = Self(0x076);
    pub(super) const PAUSE: Self = Self(0x077);
    pub(super) const HLT: Self = Self(0x078);
    pub(super) const INVLPG: Self = Self(0x079);
    pub(super) const INVLPGA: Self = Self(0x07a);
    pub(super) const IOIO: Self = Self(0x07b);
    pub(super) const MSR: Self = Self(0x07c);
    pub(super) const TASK_SWITCH: Self = Self(0x07d);
    pub(super) const FERR_FREEZE: Self = Self(0x07e);
    pub(super) const SHUTDOWN: Self = Self(0x07f);
    pub(super) const VMRUN: Self = Self(0x080);
    pub(super) const VMMCALL: Self = Self(0x081);
    pub(super) const VMLOAD: Self = Self(0x082);
    pub(super) const VMSAVE: Self = Self(0x083);
    pub(super) const STGI: Self = Self(0x084);
    pub(super) const CLGI: Self = Self(0x085);
    pub(super) const SKINIT: Self = Self(0x086);
    pub(super) const RDTSCP: Self = Self(0x087);
    pub(super) const ICEBP: Self = Self(0x088);
    pub(super) const WBINVD: Self = Self(0x089);
    pub(super) const MONITOR: Self = Self(0x08a);
    pub(super) const MWAIT: Self = Self(0x08b);
    pub(super) const MWAIT_COND: Self = Self(0x08c);
    pub(super) const XSETBV: Self = Self(0x08d);
    pub(super) const RDPRU: Self = Self(0x08e);
    pub(super) const EFER_WRITE_TRAP: Self = Self(0x08f);
    pub(super) const CR0_WRITE_TRAP: Self = Self(0x090);
    pub(super) const INVLPGB: Self = Self(0x0a0);
    pub(super) const INVLPGB_ILLEGAL: Self = Self(0x0a1);
    pub(super) const INVPCID: Self = Self(0x0a2);
    pub(super) const MCOMMIT: Self = Self(0x0a3);
    pub(super) const TLBSYNC: Self = Self(0x0a4);
    pub(super) const BUS_LOCK: Self = Self(0x0a5);
    pub(super) const IDLE_HLT: Self = Self(0x0a6);

    /// Nested Page Fault (NPT violation).
    pub(super) const NPF: Self = Self(0x400);
    pub(super) const AVIC_INCOMPLETE_IPI: Self = Self(0x401);
    pub(super) const AVIC_NOACCEL: Self = Self(0x402);
    pub(super) const VMGEXIT: Self = Self(0x403);

    /// Invalid VMCB guest or control state (`-1`).
    pub(super) const INVALID: Self = Self(u64::MAX);
    /// VMSA busy (`-2`).
    pub(super) const BUSY: Self = Self(u64::MAX - 1);
}

/// VMCB `EVENTINJ` (offset `0x0A8`) and `EXITINTINFO` (offset `0x088`) descriptor.
///
/// Layout (AMD APM Vol. 2, Section 15.20):
///
/// - `[7:0]`: Vector
/// - `[10:8]`: Type (`0` = INTR, `2` = NMI, `3` = Exception, `4` = Software interrupt)
/// - `[11]`: `EV` (error code valid)
/// - `[31]`: `V` (valid)
/// - `[63:32]`: Error code (valid when `V == 1 && EV == 1`)
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Zeroable)]
pub(super) struct EventInj(pub(super) u64);

impl EventInj {
    pub(super) const NONE: Self = Self(0);

    pub(super) const TYPE_INTR: u8 = 0;
    pub(super) const TYPE_NMI: u8 = 2;
    pub(super) const TYPE_EXCEPTION: u8 = 3;
    pub(super) const TYPE_SOFT_INT: u8 = 4;

    pub(super) const VECTOR_MASK: u64 = 0xff;
    pub(super) const TYPE_SHIFT: u32 = 8;
    pub(super) const TYPE_MASK: u64 = 0x7 << Self::TYPE_SHIFT;
    pub(super) const ERROR_CODE_VALID: u64 = 1 << 11;
    pub(super) const VALID: u64 = 1 << 31;
    pub(super) const ERROR_CODE_SHIFT: u32 = 32;

    /// Constructs a valid external/virtual interrupt injection (`TYPE_INTR`).
    #[inline]
    pub(super) const fn interrupt(vector: u8) -> Self {
        Self(Self::VALID | ((Self::TYPE_INTR as u64) << Self::TYPE_SHIFT) | (vector as u64))
    }

    /// Constructs a valid NMI injection (`TYPE_NMI`, vector 2).
    #[inline]
    pub(super) const fn nmi() -> Self {
        Self(Self::VALID | ((Self::TYPE_NMI as u64) << Self::TYPE_SHIFT) | (X86_INT_NMI.0 as u64))
    }

    /// Constructs a valid exception injection (`TYPE_EXCEPTION`), including `#BP` and `#OF`.
    ///
    /// Unlike Intel VMX (which distinguishes software exceptions with type 6), AMD SVM injects
    /// all architectural exceptions (`0..X86_INT_PLATFORM_BASE`, excluding vector 2 / NMI, and
    /// including `#BP` and `#OF`) using `TYPE_EXCEPTION` (`3`).
    #[inline]
    pub(super) const fn exception(vector: u8, error_code: Option<u32>) -> Self {
        assert!(vector < X86_INT_PLATFORM_BASE.0 && vector != X86_INT_NMI.0);
        let mut raw =
            Self::VALID | ((Self::TYPE_EXCEPTION as u64) << Self::TYPE_SHIFT) | (vector as u64);
        if let Some(code) = error_code {
            raw |= Self::ERROR_CODE_VALID | ((code as u64) << Self::ERROR_CODE_SHIFT);
        }
        Self(raw)
    }

    /// Constructs a valid software interrupt injection (`TYPE_SOFT_INT`, `INTn`).
    #[inline]
    pub(super) const fn soft_int(vector: u8) -> Self {
        Self(Self::VALID | ((Self::TYPE_SOFT_INT as u64) << Self::TYPE_SHIFT) | (vector as u64))
    }

    /// Builds an [`EventInj`] from an x86 interrupt/exception vector (`0..=255`).
    pub(super) fn from_vector(vector: u8) -> Self {
        if vector >= X86_INT_PLATFORM_BASE.0 {
            Self::interrupt(vector)
        } else if vector == X86_INT_NMI.0 {
            core::hint::cold_path();
            Self::nmi()
        } else {
            core::hint::cold_path();
            let error_code = has_error_code(u32::from(vector)).then_some(0);
            Self::exception(vector, error_code)
        }
    }

    /// Returns whether the valid bit (`V`) is set.
    #[inline]
    pub(super) const fn is_valid(self) -> bool {
        (self.0 & Self::VALID) != 0
    }

    /// Returns the 8-bit event vector.
    #[inline]
    pub(super) const fn vector(self) -> u8 {
        (self.0 & Self::VECTOR_MASK) as u8
    }

    /// Returns the 3-bit event type (`TYPE_*`).
    #[inline]
    pub(super) const fn event_type(self) -> u8 {
        ((self.0 & Self::TYPE_MASK) >> Self::TYPE_SHIFT) as u8
    }

    /// Returns whether an error code is attached (`EV == 1`).
    #[inline]
    pub(super) const fn has_error_code(self) -> bool {
        (self.0 & Self::ERROR_CODE_VALID) != 0
    }

    /// Returns the 32-bit error code in bits `[63:32]`.
    #[inline]
    pub(super) const fn error_code(self) -> u32 {
        (self.0 >> Self::ERROR_CODE_SHIFT) as u32
    }
}

/// VMCB virtual interrupt control field (`0x060..0x068`, AMD APM Vol. 2, Table B-1).
///
/// Layout:
///
/// - `[3:0]`: `V_TPR` (bits `[7:4]` are MBZ)
/// - `[8]`: `V_IRQ`
/// - `[9]`: `V_GIF`
/// - `[11]`: `V_NMI`
/// - `[12]`: `V_NMI_MASK`
/// - `[19:16]`: `V_INTR_PRIO`
/// - `[20]`: `V_IGN_TPR`
/// - `[24]`: `V_INTR_MASKING`
/// - `[25]`: `V_GIF_ENABLE`
/// - `[26]`: `V_NMI_ENABLE`
/// - `[30]`: `X2AVIC_ENABLE`
/// - `[31]`: `AVIC_ENABLE`
/// - `[39:32]`: `V_INTR_VECTOR`
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Zeroable)]
pub(super) struct IntCtl(pub(super) u64);

impl IntCtl {
    pub(super) const V_TPR_MASK: u64 = 0x0f;
    pub(super) const V_IRQ: u64 = 1 << 8;
    pub(super) const V_GIF: u64 = 1 << 9;
    pub(super) const V_NMI: u64 = 1 << 11;
    pub(super) const V_NMI_MASK: u64 = 1 << 12;
    pub(super) const V_INTR_PRIO_SHIFT: u32 = 16;
    pub(super) const V_INTR_PRIO_MASK: u64 = 0xf << Self::V_INTR_PRIO_SHIFT;
    pub(super) const V_IGN_TPR: u64 = 1 << 20;
    pub(super) const V_INTR_MASKING: u64 = 1 << 24;
    pub(super) const V_GIF_ENABLE: u64 = 1 << 25;
    pub(super) const V_NMI_ENABLE: u64 = 1 << 26;
    pub(super) const X2AVIC_ENABLE: u64 = 1 << 30;
    pub(super) const AVIC_ENABLE: u64 = 1 << 31;
    pub(super) const V_INTR_VECTOR_SHIFT: u32 = 32;
    pub(super) const V_INTR_VECTOR_MASK: u64 = 0xff << Self::V_INTR_VECTOR_SHIFT;

    #[inline]
    pub(super) const fn v_tpr(self) -> u8 {
        (self.0 & Self::V_TPR_MASK) as u8
    }

    #[inline]
    pub(super) fn set_v_tpr(&mut self, tpr: u8) {
        self.0 = (self.0 & !Self::V_TPR_MASK) | (u64::from(tpr) & Self::V_TPR_MASK);
    }

    #[inline]
    pub(super) const fn v_irq(self) -> bool {
        (self.0 & Self::V_IRQ) != 0
    }

    #[inline]
    pub(super) fn set_v_irq(&mut self, enable: bool) {
        if enable {
            self.0 |= Self::V_IRQ;
        } else {
            self.0 &= !Self::V_IRQ;
        }
    }

    #[inline]
    pub(super) const fn v_intr_prio(self) -> u8 {
        ((self.0 & Self::V_INTR_PRIO_MASK) >> Self::V_INTR_PRIO_SHIFT) as u8
    }

    #[inline]
    pub(super) fn set_v_intr_prio(&mut self, prio: u8) {
        self.0 = (self.0 & !Self::V_INTR_PRIO_MASK)
            | ((u64::from(prio) << Self::V_INTR_PRIO_SHIFT) & Self::V_INTR_PRIO_MASK);
    }

    #[inline]
    pub(super) const fn v_ign_tpr(self) -> bool {
        (self.0 & Self::V_IGN_TPR) != 0
    }

    #[inline]
    pub(super) fn set_v_ign_tpr(&mut self, enable: bool) {
        if enable {
            self.0 |= Self::V_IGN_TPR;
        } else {
            self.0 &= !Self::V_IGN_TPR;
        }
    }

    #[inline]
    pub(super) const fn v_intr_masking(self) -> bool {
        (self.0 & Self::V_INTR_MASKING) != 0
    }

    #[inline]
    pub(super) fn set_v_intr_masking(&mut self, enable: bool) {
        if enable {
            self.0 |= Self::V_INTR_MASKING;
        } else {
            self.0 &= !Self::V_INTR_MASKING;
        }
    }

    #[inline]
    pub(super) const fn v_intr_vector(self) -> u8 {
        ((self.0 & Self::V_INTR_VECTOR_MASK) >> Self::V_INTR_VECTOR_SHIFT) as u8
    }

    #[inline]
    pub(super) fn set_v_intr_vector(&mut self, vector: u8) {
        self.0 =
            (self.0 & !Self::V_INTR_VECTOR_MASK) | (u64::from(vector) << Self::V_INTR_VECTOR_SHIFT);
    }
}

// -----------------------------------------------------------------------------
// Exit info decoders (IOIO, NPF, CR, MSR)
// -----------------------------------------------------------------------------

/// Decodes `VMEXIT_IOIO` `EXITINFO1` into [`IoInfo`] (AMD APM Vol. 2, Section 15.10.2).
///
/// Returns `access_size == 0` if none of the `SZ8`/`SZ16`/`SZ32` bits are set.
#[inline]
pub(super) const fn io_info_from_exit_info(exit_info_1: u64) -> IoInfo {
    const TYPE_IN: u64 = 1 << 0;
    const STR: u64 = 1 << 2;
    const REP: u64 = 1 << 3;
    const SZ8: u64 = 1 << 4;
    const SZ16: u64 = 1 << 5;
    const SZ32: u64 = 1 << 6;
    const PORT_SHIFT: u32 = 16;

    let access_size = if (exit_info_1 & SZ32) != 0 {
        4
    } else if (exit_info_1 & SZ16) != 0 {
        2
    } else if (exit_info_1 & SZ8) != 0 {
        1
    } else {
        0
    };
    IoInfo {
        access_size,
        input: (exit_info_1 & TYPE_IN) != 0,
        string: (exit_info_1 & STR) != 0,
        repeat: (exit_info_1 & REP) != 0,
        port: ((exit_info_1 >> PORT_SHIFT) & 0xffff) as u16,
    }
}

/// Decoded `VMEXIT_NPF` (Nested Page Fault) exit information (AMD APM Vol. 2, Section 15.25.6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct NpfExitInfo {
    exit_info_1: u64,
    exit_info_2: u64,
}

impl NpfExitInfo {
    const PRESENT: u64 = 1 << 0;
    const WRITE: u64 = 1 << 1;
    const USER: u64 = 1 << 2;
    const RESERVED_BIT: u64 = 1 << 3;
    const INSN_FETCH: u64 = 1 << 4;
    const FINAL_TRANSLATION: u64 = 1 << 32;
    const GUEST_PT_WALK: u64 = 1 << 33;

    #[inline]
    pub(super) const fn from_exit_info(exit_info_1: u64, exit_info_2: u64) -> Self {
        Self { exit_info_1, exit_info_2 }
    }

    /// Returns the raw nested page fault error code (`EXITINFO1`).
    #[inline]
    pub(super) const fn error_code(self) -> u64 {
        self.exit_info_1
    }

    /// Returns the faulting guest physical address (`EXITINFO2`).
    #[inline]
    pub(super) const fn guest_paddr(self) -> u64 {
        self.exit_info_2
    }

    /// Returns `true` for a page-level protection violation, `false` for a non-present page.
    #[inline]
    pub(super) const fn is_present(self) -> bool {
        (self.exit_info_1 & Self::PRESENT) != 0
    }

    /// Returns `true` if the faulting access was a write.
    #[inline]
    pub(super) const fn is_write(self) -> bool {
        (self.exit_info_1 & Self::WRITE) != 0
    }

    /// Returns `true` if the `U` (user) bit is set in the error code.
    #[inline]
    pub(super) const fn is_user(self) -> bool {
        (self.exit_info_1 & Self::USER) != 0
    }

    /// Returns `true` if a reserved bit violation occurred in the nested page tables.
    #[inline]
    pub(super) const fn is_reserved_bit(self) -> bool {
        (self.exit_info_1 & Self::RESERVED_BIT) != 0
    }

    /// Returns `true` if the faulting access was an instruction fetch.
    #[inline]
    pub(super) const fn is_insn_fetch(self) -> bool {
        (self.exit_info_1 & Self::INSN_FETCH) != 0
    }

    /// Returns `true` if the fault occurred on the final GPA translation.
    #[inline]
    pub(super) const fn is_final_translation(self) -> bool {
        (self.exit_info_1 & Self::FINAL_TRANSLATION) != 0
    }

    /// Returns `true` if the fault occurred while walking guest page tables.
    #[inline]
    pub(super) const fn is_guest_pt_walk(self) -> bool {
        (self.exit_info_1 & Self::GUEST_PT_WALK) != 0
    }
}

/// Decoded `VMEXIT_CR*_READ` / `VMEXIT_CR*_WRITE` exit information with Decode Assists
/// (AMD APM Vol. 2, Section 15.9).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct CrExitInfo {
    exit_info_1: u64,
}

impl CrExitInfo {
    const GPR_MASK: u64 = 0xf;
    const IS_MOV_CR: u64 = 1 << 63;

    #[inline]
    pub(super) const fn from_exit_info(exit_info_1: u64) -> Self {
        Self { exit_info_1 }
    }

    /// Returns `true` if the intercept was caused by `MOV to/from CRn` (vs `LMSW`/`CLTS`/`SMSW`).
    #[inline]
    pub(super) const fn is_mov_cr(self) -> bool {
        (self.exit_info_1 & Self::IS_MOV_CR) != 0
    }

    /// Returns the architectural GPR encoding (`0=RAX .. 15=R15`) when `is_mov_cr()` is `true`.
    #[inline]
    pub(super) const fn gpr(self) -> u8 {
        (self.exit_info_1 & Self::GPR_MASK) as u8
    }
}

/// Returns `true` if a `VMEXIT_MSR` intercept was a `WRMSR` (`EXITINFO1 != 0`), or `false` for
/// `RDMSR` (`EXITINFO1 == 0`).
#[inline]
pub(super) const fn is_msr_write(exit_info_1: u64) -> bool {
    exit_info_1 != 0
}

// -----------------------------------------------------------------------------
// VMCB Control Area (0x000..0x400) & State Save Area (0x400..0x1000)
// -----------------------------------------------------------------------------

/// VMCB Control Area (offsets `0x000..0x400`, AMD APM Vol. 2, Appendix B, Table B-1).
#[repr(C)]
#[derive(Zeroable)]
pub(super) struct VmcbControlArea {
    pub(super) intercept_cr: u32,
    pub(super) intercept_dr: u32,
    pub(super) intercept_exceptions: u32,
    pub(super) intercept_misc1: u32,
    pub(super) intercept_misc2: u32,
    pub(super) intercept_misc3: u32,
    _reserved0: [u8; 0x24],
    pub(super) pause_filter_thresh: u16,
    pub(super) pause_filter_count: u16,
    pub(super) iopm_base_pa: u64,
    pub(super) msrpm_base_pa: u64,
    pub(super) tsc_offset: u64,
    pub(super) guest_asid: u32,
    pub(super) tlb_control: TlbControl,
    _reserved_tlb: [u8; 3],
    pub(super) int_ctl: IntCtl,
    pub(super) int_state: u64,
    pub(super) exit_code: ExitCode,
    pub(super) exit_info_1: u64,
    pub(super) exit_info_2: u64,
    pub(super) exit_int_info: EventInj,
    pub(super) nested_ctl: u64,
    pub(super) avic_apic_bar: u64,
    pub(super) ghcb_gpa: u64,
    pub(super) event_inj: EventInj,
    pub(super) n_cr3: u64,
    pub(super) virt_ext: u64,
    pub(super) clean: u32,
    _reserved_clean: u32,
    pub(super) next_rip: u64,
    pub(super) num_bytes_fetched: u8,
    pub(super) guest_insn_bytes: [u8; 15],
    pub(super) avic_backing_page: u64,
    _reserved1: u64,
    pub(super) avic_logical_table: u64,
    pub(super) avic_physical_table: u64,
    _reserved2: u64,
    pub(super) vmsa_pa: u64,
    _reserved3: [u8; 0x2f0],
}

/// VMCB State Save Area (offsets `0x400..0x1000`, AMD APM Vol. 2, Appendix B, Table B-2).
#[repr(C)]
#[derive(Zeroable)]
pub(super) struct VmcbSaveStateArea {
    pub(super) es: Segment,
    pub(super) cs: Segment,
    pub(super) ss: Segment,
    pub(super) ds: Segment,
    pub(super) fs: Segment,
    pub(super) gs: Segment,
    pub(super) gdtr: Segment,
    pub(super) ldtr: Segment,
    pub(super) idtr: Segment,
    pub(super) tr: Segment,
    _reserved0: [u8; 0x2b],
    pub(super) cpl: u8,
    _reserved1: [u8; 4],
    pub(super) efer: u64,
    _reserved2: [u8; 0x70],
    pub(super) cr4: u64,
    pub(super) cr3: u64,
    pub(super) cr0: u64,
    pub(super) dr7: u64,
    pub(super) dr6: u64,
    pub(super) rflags: u64,
    pub(super) rip: u64,
    _reserved3: [u8; 0x58],
    pub(super) rsp: u64,
    pub(super) s_cet: u64,
    pub(super) ssp: u64,
    pub(super) isst_addr: u64,
    pub(super) rax: u64,
    pub(super) star: u64,
    pub(super) lstar: u64,
    pub(super) cstar: u64,
    pub(super) sfmask: u64,
    pub(super) kernel_gs_base: u64,
    pub(super) sysenter_cs: u64,
    pub(super) sysenter_esp: u64,
    pub(super) sysenter_eip: u64,
    pub(super) cr2: u64,
    _reserved4: [u8; 0x20],
    pub(super) g_pat: u64,
    pub(super) dbgctl: u64,
    pub(super) br_from: u64,
    pub(super) br_to: u64,
    pub(super) last_excp_from: u64,
    pub(super) last_excp_to: u64,
    _reserved5: [u8; 0x968],
}

/// Full 4-KiB AMD SVM Virtual Machine Control Block (VMCB).
#[repr(C, align(4096))]
#[derive(Zeroable)]
pub(super) struct Vmcb {
    pub(super) control: VmcbControlArea,
    pub(super) save: VmcbSaveStateArea,
}

// Compile-time layout and intercept-helper assertions against AMD APM Vol. 2, Appendix B.
static_assert!(size_of::<Segment>() == 16);
static_assert!(size_of::<VmcbControlArea>() == 0x400);
static_assert!(size_of::<VmcbSaveStateArea>() == 0xc00);
static_assert!(size_of::<Vmcb>() == 4096);
static_assert!(align_of::<Vmcb>() == 4096);
static_assert!(offset_of!(Vmcb, control) == 0x000);
static_assert!(offset_of!(Vmcb, save) == 0x400);
static_assert!(intercept_cr_read(15) == (1u32 << 15));
static_assert!(intercept_cr_write(15) == (1u32 << 31));
static_assert!(intercept_dr_read(15) == (1u32 << 15));
static_assert!(intercept_dr_write(15) == (1u32 << 31));
static_assert!(intercept_exception(X86_INT_PLATFORM_BASE.0 - 1) == (1u32 << 31));

// Control Area field offsets (Table B-1).
static_assert!(offset_of!(VmcbControlArea, intercept_cr) == 0x000);
static_assert!(offset_of!(VmcbControlArea, intercept_dr) == 0x004);
static_assert!(offset_of!(VmcbControlArea, intercept_exceptions) == 0x008);
static_assert!(offset_of!(VmcbControlArea, intercept_misc1) == 0x00c);
static_assert!(offset_of!(VmcbControlArea, intercept_misc2) == 0x010);
static_assert!(offset_of!(VmcbControlArea, intercept_misc3) == 0x014);
static_assert!(offset_of!(VmcbControlArea, pause_filter_thresh) == 0x03c);
static_assert!(offset_of!(VmcbControlArea, pause_filter_count) == 0x03e);
static_assert!(offset_of!(VmcbControlArea, iopm_base_pa) == 0x040);
static_assert!(offset_of!(VmcbControlArea, msrpm_base_pa) == 0x048);
static_assert!(offset_of!(VmcbControlArea, tsc_offset) == 0x050);
static_assert!(offset_of!(VmcbControlArea, guest_asid) == 0x058);
static_assert!(offset_of!(VmcbControlArea, tlb_control) == 0x05c);
static_assert!(offset_of!(VmcbControlArea, int_ctl) == 0x060);
static_assert!(offset_of!(VmcbControlArea, int_state) == 0x068);
static_assert!(offset_of!(VmcbControlArea, exit_code) == 0x070);
static_assert!(offset_of!(VmcbControlArea, exit_info_1) == 0x078);
static_assert!(offset_of!(VmcbControlArea, exit_info_2) == 0x080);
static_assert!(offset_of!(VmcbControlArea, exit_int_info) == 0x088);
static_assert!(offset_of!(VmcbControlArea, nested_ctl) == 0x090);
static_assert!(offset_of!(VmcbControlArea, avic_apic_bar) == 0x098);
static_assert!(offset_of!(VmcbControlArea, ghcb_gpa) == 0x0a0);
static_assert!(offset_of!(VmcbControlArea, event_inj) == 0x0a8);
static_assert!(offset_of!(VmcbControlArea, n_cr3) == 0x0b0);
static_assert!(offset_of!(VmcbControlArea, virt_ext) == 0x0b8);
static_assert!(offset_of!(VmcbControlArea, clean) == 0x0c0);
static_assert!(offset_of!(VmcbControlArea, next_rip) == 0x0c8);
static_assert!(offset_of!(VmcbControlArea, num_bytes_fetched) == 0x0d0);
static_assert!(offset_of!(VmcbControlArea, guest_insn_bytes) == 0x0d1);
static_assert!(offset_of!(VmcbControlArea, avic_backing_page) == 0x0e0);
static_assert!(offset_of!(VmcbControlArea, avic_logical_table) == 0x0f0);
static_assert!(offset_of!(VmcbControlArea, avic_physical_table) == 0x0f8);
static_assert!(offset_of!(VmcbControlArea, vmsa_pa) == 0x108);

// State Save Area field offsets (Table B-2, verified against absolute VMCB offset `0x400 + ...`).
static_assert!(offset_of!(Vmcb, save.es) == 0x400);
static_assert!(offset_of!(Vmcb, save.cs) == 0x410);
static_assert!(offset_of!(Vmcb, save.ss) == 0x420);
static_assert!(offset_of!(Vmcb, save.ds) == 0x430);
static_assert!(offset_of!(Vmcb, save.fs) == 0x440);
static_assert!(offset_of!(Vmcb, save.gs) == 0x450);
static_assert!(offset_of!(Vmcb, save.gdtr) == 0x460);
static_assert!(offset_of!(Vmcb, save.ldtr) == 0x470);
static_assert!(offset_of!(Vmcb, save.idtr) == 0x480);
static_assert!(offset_of!(Vmcb, save.tr) == 0x490);
static_assert!(offset_of!(Vmcb, save.cpl) == 0x4cb);
static_assert!(offset_of!(Vmcb, save.efer) == 0x4d0);
static_assert!(offset_of!(Vmcb, save.cr4) == 0x548);
static_assert!(offset_of!(Vmcb, save.cr3) == 0x550);
static_assert!(offset_of!(Vmcb, save.cr0) == 0x558);
static_assert!(offset_of!(Vmcb, save.dr7) == 0x560);
static_assert!(offset_of!(Vmcb, save.dr6) == 0x568);
static_assert!(offset_of!(Vmcb, save.rflags) == 0x570);
static_assert!(offset_of!(Vmcb, save.rip) == 0x578);
static_assert!(offset_of!(Vmcb, save.rsp) == 0x5d8);
static_assert!(offset_of!(Vmcb, save.s_cet) == 0x5e0);
static_assert!(offset_of!(Vmcb, save.ssp) == 0x5e8);
static_assert!(offset_of!(Vmcb, save.isst_addr) == 0x5f0);
static_assert!(offset_of!(Vmcb, save.rax) == 0x5f8);
static_assert!(offset_of!(Vmcb, save.star) == 0x600);
static_assert!(offset_of!(Vmcb, save.lstar) == 0x608);
static_assert!(offset_of!(Vmcb, save.cstar) == 0x610);
static_assert!(offset_of!(Vmcb, save.sfmask) == 0x618);
static_assert!(offset_of!(Vmcb, save.kernel_gs_base) == 0x620);
static_assert!(offset_of!(Vmcb, save.sysenter_cs) == 0x628);
static_assert!(offset_of!(Vmcb, save.sysenter_esp) == 0x630);
static_assert!(offset_of!(Vmcb, save.sysenter_eip) == 0x638);
static_assert!(offset_of!(Vmcb, save.cr2) == 0x640);
static_assert!(offset_of!(Vmcb, save.g_pat) == 0x668);
static_assert!(offset_of!(Vmcb, save.dbgctl) == 0x670);
static_assert!(offset_of!(Vmcb, save.br_from) == 0x678);
static_assert!(offset_of!(Vmcb, save.br_to) == 0x680);
static_assert!(offset_of!(Vmcb, save.last_excp_from) == 0x688);
static_assert!(offset_of!(Vmcb, save.last_excp_to) == 0x690);

// -----------------------------------------------------------------------------
// AutoVmcb RAII guard
// -----------------------------------------------------------------------------

/// RAII guard for accessing a guest [`Vmcb`] with interrupts and preemption disabled.
///
/// Mirrors [`crate::arch_rs::x86::hypervisor::vmx::vmcs::AutoVmcs`]: constructing an `AutoVmcb`
/// disables interrupts, disables preemption, and marks blocking as disallowed. Calling
/// [`Invalidate::invalidate`] restores blocking and preemption early while keeping interrupts
/// disabled until drop, and dropping restores interrupts and preemption.
///
/// The VMCB pointer is derived from its physical address via `paddr_to_physmap_mut` (preserving
/// exposed root physmap provenance) and stored as `NonNull<Vmcb>` rather than a live `&mut Vmcb`
/// so hardware writes to the VMCB during `svm_enter_asm` never alias or invalidate a Rust
/// reference.
///
/// `AutoVmcb` is neither `Send` nor `Sync` (via `AutoPreemptDisabler` and `NonNull`).
#[must_use]
pub(super) struct AutoVmcb {
    apd: AutoPreemptDisabler,
    /// Active VMCB pointer (root physmap provenance) and physical address, or `None` once
    /// invalidated.
    ///
    /// Safety invariant: While `Some((ptr, pa))`, `pa` is a non-zero, page-aligned physmap
    /// physical address of a live, wired 4-KiB `Vmcb` page whose 4,096 bytes are all initialized;
    /// no other CPU, thread, or asynchronous hardware accesses `pa` and no other `&Vmcb`/`&mut
    /// Vmcb` references exist (synchronous on-CPU hardware access via [`Self::enter`] /
    /// [`svm_enter_asm`] is permitted only while no `&Vmcb`/`&mut Vmcb` returned by `self` is
    /// live, and preserves initialization); interrupts, preemption, and blocking are disabled; and
    /// `ptr` is `paddr_to_physmap_mut::<Vmcb>(pa)` (non-null, aligned to `align_of::<Vmcb>()`, with
    /// root physmap provenance).
    active: Option<(NonNull<Vmcb>, PAddr)>,
    int_state: InterruptSavedState,
}

static_assert!(size_of::<Vmcb>() == page::SIZE && align_of::<Vmcb>() == page::SIZE);
static_assert!(size_of::<Option<(NonNull<Vmcb>, PAddr)>>() == 16);

impl AutoVmcb {
    /// Enters a VMCB critical section for the guest [`Vmcb`] at physical address `vmcb_pa`.
    ///
    /// # Safety
    ///
    /// - `vmcb_pa` must be the non-zero, page-aligned physmap physical address of a live, wired
    ///   4-KiB RAM page backing a [`Vmcb`] whose 4,096 bytes are all initialized (not
    ///   uninitialized PMM bytes) and remain live and initialized until this `AutoVmcb` is
    ///   invalidated or dropped.
    /// - Until this `AutoVmcb` is invalidated or dropped, no other CPU, thread, or asynchronous
    ///   hardware may access `vmcb_pa` and no other Rust `&Vmcb` or `&mut Vmcb` references to that
    ///   page may exist. Synchronous on-CPU hardware access via [`Self::enter`] /
    ///   [`svm_enter_asm`] is permitted while this `AutoVmcb` is live **only** when no `&Vmcb` or
    ///   `&mut Vmcb` borrow returned by `self` is live (and preserves page initialization).
    /// - On entry, interrupts must be enabled (`!ints_disabled()`) and blocking must be allowed
    ///   (`!blocking_disallowed()`) on the calling thread (in particular, no other `AutoVmcb`,
    ///   even an invalidated one, may still be live on the calling thread), and no spinlocks or
    ///   active `ChainLockTransaction` may be held when the returned `AutoVmcb` is invalidated or
    ///   dropped.
    /// - Until the returned `AutoVmcb` is invalidated or dropped, the calling thread must not
    ///   block and preemption must remain disabled; interrupts must remain disabled until the
    ///   returned `AutoVmcb` is **dropped** (not merely invalidated), except during the controlled
    ///   interrupt window inside [`Self::dispatch_pending_interrupt_and_invalidate`].
    /// - The returned `AutoVmcb` must be dropped on the calling thread (not leaked) so that
    ///   interrupt, preemption, and blocking states are restored.
    #[inline]
    pub(super) unsafe fn new(vmcb_pa: PAddr) -> Self {
        assert!(vmcb_pa.0 != 0 && page::is_aligned(vmcb_pa.0));
        assert!(
            physmap::is_physmap_phys_addr(vmcb_pa)
                && vmcb_pa
                    .0
                    .checked_add(page::SIZE - 1)
                    .is_some_and(|end| physmap::is_physmap_phys_addr(PAddr(end)))
        );
        let ptr = NonNull::new(physmap::paddr_to_physmap_mut::<Vmcb>(vmcb_pa))
            .expect("physmap pointer for VMCB must be non-null");
        assert!(ptr.is_aligned());
        debug_assert!(!ints_disabled());
        debug_assert!(!blocking_disallowed());
        let mut apd = AutoPreemptDisabler::new_deferred();
        let int_state = arch_interrupt_save();
        set_blocking_disallowed(true);
        apd.disable();
        Self { apd, active: Some((ptr, vmcb_pa)), int_state }
    }

    /// Returns whether this `AutoVmcb` has not been invalidated.
    #[inline]
    pub(super) fn is_valid(&self) -> bool {
        self.active.is_some()
    }

    /// Returns the physical address of the VMCB.
    ///
    /// # Panics
    ///
    /// Panics if called after [`Invalidate::invalidate`].
    #[inline]
    pub(super) fn physical_address(&self) -> PAddr {
        self.active.expect("AutoVmcb accessed after invalidate").1
    }

    /// Returns a shared reference to the underlying [`Vmcb`].
    ///
    /// # Panics
    ///
    /// Panics if called after [`Invalidate::invalidate`].
    #[inline]
    pub(super) fn vmcb(&self) -> &Vmcb {
        let (ptr, _) = self.active.expect("AutoVmcb accessed after invalidate");
        // SAFETY: By `self.active`'s safety invariant, `ptr` is non-null, aligned to
        // `align_of::<Vmcb>()`, and points to a live, wired 4-KiB (`size_of::<Vmcb>()`) RAM page
        // whose 4,096 bytes are all initialized for the lifetime of `&self` (bounded before
        // `invalidate`/`drop`). Every initialized bit pattern is valid for `Vmcb` because all
        // fields of `Vmcb`, `VmcbControlArea`, `VmcbSaveStateArea`, and `Segment` are primitive
        // integers, fixed-size byte arrays, or `#[repr(transparent)]` wrappers over primitive
        // integers (`TlbControl`, `IntCtl`, `ExitCode`, `EventInj`), and `!Send + !Sync` plus
        // `AutoVmcb::new` guarantees no other CPU/thread/async hardware writes or `svm_enter_asm`
        // execution while this borrow is live.
        unsafe { ptr.as_ref() }
    }

    /// Returns an exclusive reference to the underlying [`Vmcb`].
    ///
    /// # Panics
    ///
    /// Panics if called after [`Invalidate::invalidate`].
    #[inline]
    pub(super) fn vmcb_mut(&mut self) -> &mut Vmcb {
        let (mut ptr, _) = self.active.expect("AutoVmcb accessed after invalidate");
        // SAFETY: By `self.active`'s safety invariant, `ptr` is non-null, aligned to
        // `align_of::<Vmcb>()`, and points to a live, wired 4-KiB (`size_of::<Vmcb>()`) RAM page
        // whose 4,096 bytes are all initialized and valid for reads and writes for the lifetime of
        // `&mut self` (bounded before `invalidate`/`drop`). Every initialized bit pattern is valid
        // for `Vmcb` because all fields of `Vmcb`, `VmcbControlArea`, `VmcbSaveStateArea`, and
        // `Segment` are primitive integers, fixed-size byte arrays, or `#[repr(transparent)]`
        // wrappers over primitive integers (`TlbControl`, `IntCtl`, `ExitCode`, `EventInj`), and
        // `&mut self` plus `!Send + !Sync` and `AutoVmcb::new` guarantees exclusive access with no
        // aliasing references, concurrent writes, or `svm_enter_asm` execution while live.
        unsafe { ptr.as_mut() }
    }

    /// Enters the SVM guest using `self`'s active VMCB and returns upon `#VMEXIT`.
    ///
    /// Sets `state.guest_state.vmcb_pa` from `self.physical_address()` and calls [`svm_enter_asm`].
    /// Taking `&mut self` statically guarantees that no `&Vmcb` or `&mut Vmcb` borrow returned by
    /// `self` is live across `VMRUN` and that `guest_state.vmcb_pa` matches this `AutoVmcb`.
    ///
    /// # Safety
    ///
    /// Caller must uphold all preconditions of [`svm_enter_asm`] except the active `Vmcb` borrow
    /// and `guest_state.vmcb_pa` consistency invariants statically enforced by `&mut self`:
    /// - `state.host_state.vmcb_pa` must be the current CPU's dedicated host VMCB physical address
    ///   (`host_vmcb_pa()`), fetched inside this same `AutoVmcb` interrupts-disabled critical
    ///   section.
    /// - `state` must be unaliased and not concurrently accessed, and calling-thread state must
    ///   satisfy `CPL == 0`, `GIF == 1`, `RFLAGS.DF == 0`, `EFER.SVME == 1`, `VM_HSAVE_PA`
    ///   configured, and at least 328 bytes of kernel stack headroom when `fill_ras` is `true`.
    /// - The active VMCB must satisfy [`svm_enter_asm`]'s valid-guest-VMCB (including the
    ///   ASID/TLB/clean-bit and `INTERCEPT_MISC1_{INTR,NMI}`/`V_INTR_MASKING` protocol) or
    ///   guaranteed-`ExitCode::INVALID` clause.
    ///
    /// # Panics
    ///
    /// Panics if called after [`Invalidate::invalidate`].
    #[inline]
    pub(super) unsafe fn enter(&mut self, state: &mut SvmState, fill_ras: bool) {
        let pa = self.physical_address();
        state.guest_state.vmcb_pa = pa.0 as u64;
        // SAFETY: `self.physical_address()` verifies `self.active` is `Some`, guaranteeing that
        // `pa` is a non-zero, 4-KiB-aligned wired RAM VMCB page with no other CPU/thread/async
        // accesses and interrupts/preemption disabled under `AutoVmcb`. Taking `&mut self`
        // statically ensures no `&Vmcb`/`&mut Vmcb` borrow from `self` is live across this call,
        // and `state.guest_state.vmcb_pa` is set directly to `pa`. Caller guarantees all remaining
        // `svm_enter_asm` preconditions.
        unsafe { svm_enter_asm(state, fill_ras) };
    }

    /// Injects `vector` (`0..=255`) into the guest on the next `VMRUN` via `EVENTINJ`.
    ///
    /// # Panics
    ///
    /// Panics if called after [`Invalidate::invalidate`] or if `vector > u32::from(u8::MAX)`.
    pub(super) fn issue_interrupt(&mut self, vector: u32) {
        let vector = u8::try_from(vector).expect("interrupt vector out of range");
        let vmcb = self.vmcb_mut();
        debug_assert!(!vmcb.control.event_inj.is_valid());
        vmcb.control.event_inj = EventInj::from_vector(vector);
    }

    /// Enables or disables virtual-interrupt window exiting (`VMEXIT_VINTR`).
    ///
    /// When enabled, requests a synthetic virtual interrupt (`V_IRQ = 1`, `V_IGN_TPR = 1`) with
    /// `INTERCEPT_MISC1_VINTR` set so hardware immediately takes `#VMEXIT(VINTR)` as soon as the
    /// guest becomes interruptible (`RFLAGS.IF == 1` and no interrupt shadow).
    ///
    /// # Panics
    ///
    /// Panics if called after [`Invalidate::invalidate`].
    pub(super) fn interrupt_window_exiting(&mut self, enable: bool) {
        let vmcb = self.vmcb_mut();
        if enable {
            vmcb.control.intercept_misc1 |= INTERCEPT_MISC1_VINTR;
            vmcb.control.int_ctl.set_v_irq(true);
            vmcb.control.int_ctl.set_v_ign_tpr(true);
            vmcb.control.int_ctl.set_v_intr_prio(0);
            vmcb.control.int_ctl.set_v_intr_vector(0);
        } else {
            vmcb.control.intercept_misc1 &= !INTERCEPT_MISC1_VINTR;
            vmcb.control.int_ctl.set_v_irq(false);
            vmcb.control.int_ctl.set_v_ign_tpr(false);
        }
        vmcb.control.clean &= !(VMCB_CLEAN_INTERCEPTS | VMCB_CLEAN_TPR);
    }

    /// Dispatches a pending physical external interrupt after `VMEXIT_INTR` through a controlled
    /// 1-instruction host interrupt window (`sti; nop; cli`) and invalidates this `AutoVmcb`.
    ///
    /// Unlike Intel VMX with `ACK_INT_ON_EXIT`, AMD SVM leaves the external interrupt pending in
    /// the Local APIC. This method clears `self.active` and `blocking_disallowed` (which Zircon's
    /// interrupt handler asserts), opens a 1-instruction `sti; nop; cli` window while `self.apd`
    /// keeps preemption disabled, and then re-enables preemption to flush any pending reschedule.
    ///
    /// # Safety
    ///
    /// - `self` must not have been invalidated (interrupts, preemption, and blocking are currently
    ///   disabled by `self`).
    /// - CPL must be 0, `RFLAGS.DF == 0`, `DR7.GD == 0`, the host IDT must be installed, and
    ///   `%gs.base` must point to this CPU's initialized `x86_percpu` (with `PerCpu`, the local
    ///   APIC, and `current_thread` in `THREAD_RUNNING` state with unaliased `KernelStack`
    ///   metadata and rescheduling permitted once preemption is re-enabled).
    /// - No spinlocks, thread lock, or active `ChainLockTransaction` may be held.
    ///
    /// # Panics
    ///
    /// Panics if called after [`Invalidate::invalidate`].
    pub(super) unsafe fn dispatch_pending_interrupt_and_invalidate(&mut self) {
        assert!(self.active.is_some(), "AutoVmcb accessed after invalidate");
        debug_assert!(ints_disabled());
        debug_assert!(blocking_disallowed());
        self.active = None;
        set_blocking_disallowed(false);
        // SAFETY: Caller guarantees CPL 0, `RFLAGS.DF == 0`, `DR7.GD == 0`, installed host IDT,
        // initialized `%gs.base`/`PerCpu`/local APIC/`current_thread` (`THREAD_RUNNING`, unaliased
        // `KernelStack`), and no held spinlocks, thread lock, or active `ChainLockTransaction`.
        // `&mut self` ensures no `&Vmcb`/`&mut Vmcb` reference is live, `blocking_disallowed` was
        // just cleared as asserted by Zircon's interrupt handler, `self.apd` keeps preemption
        // disabled across `sti; nop; cli`, and `cli` restores `RFLAGS.IF = 0` before
        // `self.apd.enable()` and `Drop`.
        unsafe {
            core::arch::asm!("sti", "nop", "cli");
        }
        self.apd.enable();
    }
}

impl Invalidate for AutoVmcb {
    #[inline]
    fn invalidate(&mut self) {
        if self.active.take().is_some() {
            set_blocking_disallowed(false);
            self.apd.enable();
        }
    }
}

impl Drop for AutoVmcb {
    #[inline]
    fn drop(&mut self) {
        debug_assert!(ints_disabled());
        if self.active.take().is_some() {
            debug_assert!(blocking_disallowed());
            set_blocking_disallowed(false);
        }
        arch_interrupt_restore(self.int_state);
    }
}

/// Runs `f` with a scoped [`AutoVmcb`] backed by the allocated `vmcb_page` (for `#[cfg(ktest)]`
/// unit tests).
///
/// Asserts normal ktest thread entry preconditions (`!ints_disabled()`, `!blocking_disallowed()`,
/// and `num_spinlocks_held() == 0`) and derives the physical address from `vmcb_page` without
/// creating a `&mut Vmcb` reference so physmap provenance remains intact even if `f` runs
/// `svm_enter_asm`.
///
/// # Safety
///
/// `f` must uphold [`AutoVmcb::new`]'s post-entry invariants for the entire duration of the call:
/// while the [`AutoVmcb`] remains active (before calling `vmcb.invalidate()`), `f` must not
/// re-enable interrupts, clear `blocking_disallowed`, call blocking helpers, or leak a spinlock /
/// `ChainLockTransaction` guard past `f`'s return.
#[cfg(ktest)]
pub(super) unsafe fn with_vmcb<R>(
    vmcb_page: &mut PagePtr<Vmcb>,
    f: impl FnOnce(&mut AutoVmcb) -> R,
) -> R {
    assert!(!ints_disabled() && !blocking_disallowed() && num_spinlocks_held() == 0);
    let vmcb_pa = vmcb_page.physical_address();
    // SAFETY: The assertion above guarantees `!ints_disabled()`, `!blocking_disallowed()`, and
    // `num_spinlocks_held() == 0` (ruling out any active `ChainLockTransaction` or live outer
    // `AutoVmcb` on this thread); `vmcb_page` is a live, wired 4-KiB `PagePtr<Vmcb>` whose `&mut`
    // borrow guarantees exclusive access for this scope with no live `&Vmcb`/`&mut Vmcb` aliases
    // (`AutoVmcb::new` also asserts `vmcb_pa` is non-zero, 4-KiB-aligned, and within the physmap);
    // `f` receives only `&mut AutoVmcb`, so `vmcb` cannot be leaked and always drops on the
    // calling thread; and caller guarantees `f` upholds `AutoVmcb::new`'s post-entry invariants.
    let mut vmcb = unsafe { AutoVmcb::new(vmcb_pa) };
    f(&mut vmcb)
}

/// Unit tests for AMD SVM VMCB layout, encodings, decoders, and [`AutoVmcb`].
#[cfg(ktest)]
#[unittest::suite(name = "x86_svm_vmcb")]
mod tests {
    use unittest::{assert_ok, expect_eq, expect_false, expect_true};

    use super::{
        AutoVmcb, CrExitInfo, EventInj, INTERCEPT_MISC1_VINTR, IntCtl, NpfExitInfo, SEG_ATTRIB_DB,
        SEG_ATTRIB_DPL_SHIFT, SEG_ATTRIB_L, SEG_ATTRIB_P, Segment, VMCB_CLEAN_INTERCEPTS,
        VMCB_CLEAN_TPR, Vmcb, io_info_from_exit_info, is_msr_write,
    };
    use crate::arch_rs::x86::hypervisor::common::regs::has_error_code;
    use crate::arch_rs::x86::interrupts::{
        X86_INT_BREAKPOINT, X86_INT_GP_FAULT, X86_INT_NMI, X86_INT_OVERFLOW, X86_INT_PAGE_FAULT,
        X86_INT_PLATFORM_BASE,
    };
    use crate::arch_rs::{blocking_disallowed, ints_disabled};
    use crate::hypervisor::page::PagePtr;
    use crate::hypervisor::state_invalidator::Invalidate;

    /// Verifies `Segment` attribute helpers use the compact 12-bit SVM format.
    #[test]
    fn segment_attrib_helpers() {
        let seg = Segment {
            selector: 0x08,
            attrib: SEG_ATTRIB_P | SEG_ATTRIB_L | (3 << SEG_ATTRIB_DPL_SHIFT),
            limit: 0xffff_ffff,
            base: 0,
        };
        expect_true!(seg.is_present());
        expect_true!(seg.is_long_mode());
        expect_false!(seg.is_default_32bit());
        expect_eq!(seg.dpl(), 3);

        let seg32 = Segment { attrib: SEG_ATTRIB_DB, ..Segment::default() };
        expect_false!(seg32.is_present());
        expect_false!(seg32.is_long_mode());
        expect_true!(seg32.is_default_32bit());
        expect_eq!(seg32.dpl(), 0);
    }

    /// Verifies `EventInj` constructors and `from_vector` across all 256 vectors.
    #[test]
    fn event_inj_encoding() {
        expect_false!(EventInj::NONE.is_valid());

        let irq = EventInj::interrupt(0x42);
        expect_true!(irq.is_valid());
        expect_eq!(irq.vector(), 0x42);
        expect_eq!(irq.event_type(), EventInj::TYPE_INTR);
        expect_false!(irq.has_error_code());

        let nmi = EventInj::nmi();
        expect_true!(nmi.is_valid());
        expect_eq!(nmi.vector(), X86_INT_NMI.0);
        expect_eq!(nmi.event_type(), EventInj::TYPE_NMI);
        expect_false!(nmi.has_error_code());

        let pf = EventInj::exception(X86_INT_PAGE_FAULT.0, Some(0xdead_beef));
        expect_true!(pf.is_valid());
        expect_eq!(pf.vector(), X86_INT_PAGE_FAULT.0);
        expect_eq!(pf.event_type(), EventInj::TYPE_EXCEPTION);
        expect_true!(pf.has_error_code());
        expect_eq!(pf.error_code(), 0xdead_beef);

        let soft = EventInj::soft_int(0x80);
        expect_true!(soft.is_valid());
        expect_eq!(soft.vector(), 0x80);
        expect_eq!(soft.event_type(), EventInj::TYPE_SOFT_INT);
        expect_false!(soft.has_error_code());

        // `#BP` and `#OF` use TYPE_EXCEPTION (3) on AMD SVM, unlike Intel VMX.
        let bp = EventInj::from_vector(X86_INT_BREAKPOINT.0);
        expect_eq!(bp.event_type(), EventInj::TYPE_EXCEPTION);
        expect_false!(bp.has_error_code());
        let of = EventInj::from_vector(X86_INT_OVERFLOW.0);
        expect_eq!(of.event_type(), EventInj::TYPE_EXCEPTION);
        expect_false!(of.has_error_code());

        for v in 0u8..=u8::MAX {
            let inj = EventInj::from_vector(v);
            expect_true!(inj.is_valid());
            expect_eq!(inj.vector(), v);
            if v == X86_INT_NMI.0 {
                expect_eq!(inj.event_type(), EventInj::TYPE_NMI);
                expect_false!(inj.has_error_code());
            } else if v < X86_INT_PLATFORM_BASE.0 {
                expect_eq!(inj.event_type(), EventInj::TYPE_EXCEPTION);
                expect_eq!(inj.has_error_code(), has_error_code(u32::from(v)));
            } else {
                expect_eq!(inj.event_type(), EventInj::TYPE_INTR);
                expect_false!(inj.has_error_code());
            }
        }
    }

    /// Verifies `IntCtl` bitfield getters and setters mask MBZ bits without clobbering neighbors.
    #[test]
    fn int_ctl_bitfields() {
        let mut ctl = IntCtl::default();
        // High bits `[7:4]` of `V_TPR` are MBZ and must be masked off.
        ctl.set_v_tpr(0xfa);
        expect_eq!(ctl.v_tpr(), 0x0a);
        expect_eq!(ctl.0 & 0xf0, 0);

        ctl.set_v_tpr(0x0f);
        ctl.set_v_irq(true);
        ctl.set_v_intr_prio(0x0a);
        ctl.set_v_ign_tpr(true);
        ctl.set_v_intr_masking(true);
        ctl.set_v_intr_vector(0xef);

        expect_eq!(ctl.v_tpr(), 0x0f);
        expect_true!(ctl.v_irq());
        expect_eq!(ctl.v_intr_prio(), 0x0a);
        expect_true!(ctl.v_ign_tpr());
        expect_true!(ctl.v_intr_masking());
        expect_eq!(ctl.v_intr_vector(), 0xef);

        ctl.set_v_irq(false);
        ctl.set_v_ign_tpr(false);
        expect_false!(ctl.v_irq());
        expect_false!(ctl.v_ign_tpr());
        expect_eq!(ctl.v_tpr(), 0x0f);
        expect_eq!(ctl.v_intr_prio(), 0x0a);
        expect_true!(ctl.v_intr_masking());
        expect_eq!(ctl.v_intr_vector(), 0xef);
    }

    /// Verifies IOIO, NPF, CR, and MSR exit information decoders.
    #[test]
    fn exit_info_decoders() {
        // IN 32-bit from port 0x3f8, non-string, non-rep.
        let io_in = io_info_from_exit_info((0x03f8u64 << 16) | (1 << 6) | (1 << 0));
        expect_eq!(io_in.port, 0x03f8);
        expect_true!(io_in.input);
        expect_false!(io_in.string);
        expect_false!(io_in.repeat);
        expect_eq!(io_in.access_size, 4);

        // REP OUTS 16-bit to port 0x64.
        let io_out = io_info_from_exit_info((0x0064u64 << 16) | (1 << 5) | (1 << 3) | (1 << 2));
        expect_eq!(io_out.port, 0x0064);
        expect_false!(io_out.input);
        expect_true!(io_out.string);
        expect_true!(io_out.repeat);
        expect_eq!(io_out.access_size, 2);

        // 8-bit OUT to port 0x80.
        let io_byte = io_info_from_exit_info((0x0080u64 << 16) | (1 << 4));
        expect_eq!(io_byte.access_size, 1);
        expect_false!(io_byte.input);

        // Malformed IOIO with no size bits returns access_size == 0.
        let io_bad = io_info_from_exit_info(0x0080u64 << 16);
        expect_eq!(io_bad.access_size, 0);

        // NPF: present write user fault on final translation at GPA 0xfee0_0000.
        let npf = NpfExitInfo::from_exit_info((1 << 32) | (1 << 2) | (1 << 1) | 1, 0xfee0_0000);
        expect_true!(npf.is_present());
        expect_true!(npf.is_write());
        expect_true!(npf.is_user());
        expect_false!(npf.is_reserved_bit());
        expect_false!(npf.is_insn_fetch());
        expect_true!(npf.is_final_translation());
        expect_false!(npf.is_guest_pt_walk());
        expect_eq!(npf.guest_paddr(), 0xfee0_0000);

        // NPF: reserved-bit + instruction-fetch + guest-page-table-walk flags.
        let npf_flags = NpfExitInfo::from_exit_info((1 << 33) | (1 << 4) | (1 << 3), 0x2000);
        expect_true!(npf_flags.is_reserved_bit());
        expect_true!(npf_flags.is_insn_fetch());
        expect_true!(npf_flags.is_guest_pt_walk());
        expect_false!(npf_flags.is_present());
        expect_false!(npf_flags.is_final_translation());
        expect_eq!(npf_flags.guest_paddr(), 0x2000);

        // CR write via MOV CR0, R11.
        let cr = CrExitInfo::from_exit_info((1u64 << 63) | 11);
        expect_true!(cr.is_mov_cr());
        expect_eq!(cr.gpr(), 11);
        expect_false!(CrExitInfo::from_exit_info(0).is_mov_cr());

        expect_false!(is_msr_write(0));
        expect_true!(is_msr_write(1));
    }

    /// Verifies `AutoVmcb` guards interrupts/blocking, mutates VMCB, invalidates, and restores.
    #[test]
    fn auto_vmcb_lifecycle() {
        let mut vmcb_page = PagePtr::<Vmcb>::new();
        assert_ok!(vmcb_page.alloc());
        let pa = vmcb_page.physical_address();

        expect_false!(ints_disabled());
        expect_false!(blocking_disallowed());

        {
            // SAFETY: `vmcb_page` owns a live, zero-initialized (all 4,096 bytes initialized)
            // wired 4-KiB VMCB page at `pa` with no live `&Vmcb`/`&mut Vmcb` aliases or concurrent
            // accesses; interrupts are enabled, blocking is allowed, no other `AutoVmcb`,
            // spinlocks, or active `ChainLockTransaction` are held; this block neither blocks nor
            // re-enables interrupts or preemption early, and `guard` drops on this thread before
            // returning.
            let mut guard = unsafe { AutoVmcb::new(pa) };
            expect_true!(guard.is_valid());
            expect_true!(ints_disabled());
            expect_true!(blocking_disallowed());
            expect_eq!(guard.physical_address().0, pa.0);

            guard.vmcb_mut().control.clean = VMCB_CLEAN_INTERCEPTS | VMCB_CLEAN_TPR;
            guard.vmcb_mut().control.int_ctl.set_v_intr_masking(true);
            guard.interrupt_window_exiting(true);
            expect_true!((guard.vmcb().control.intercept_misc1 & INTERCEPT_MISC1_VINTR) != 0);
            expect_true!(guard.vmcb().control.int_ctl.v_irq());
            expect_true!(guard.vmcb().control.int_ctl.v_ign_tpr());
            expect_true!(guard.vmcb().control.int_ctl.v_intr_masking());
            expect_eq!(guard.vmcb().control.clean, 0);

            guard.interrupt_window_exiting(false);
            expect_eq!(guard.vmcb().control.intercept_misc1 & INTERCEPT_MISC1_VINTR, 0);
            expect_false!(guard.vmcb().control.int_ctl.v_irq());
            expect_false!(guard.vmcb().control.int_ctl.v_ign_tpr());
            expect_true!(guard.vmcb().control.int_ctl.v_intr_masking());

            guard.issue_interrupt(u32::from(X86_INT_GP_FAULT.0));
            expect_true!(guard.vmcb().control.event_inj.is_valid());
            expect_eq!(guard.vmcb().control.event_inj.vector(), X86_INT_GP_FAULT.0);
            expect_true!(guard.vmcb().control.event_inj.has_error_code());

            guard.invalidate();
            expect_false!(guard.is_valid());
            expect_false!(blocking_disallowed());
            expect_true!(ints_disabled());
        }

        expect_false!(ints_disabled());
        expect_false!(blocking_disallowed());

        // Dropping `AutoVmcb` without calling `invalidate()` must also restore interrupts and
        // blocking state.
        {
            // SAFETY: `vmcb_page` owns a live, initialized (all 4,096 bytes initialized) wired
            // 4-KiB VMCB page at `pa` with no aliases or concurrent accesses; interrupts are
            // enabled, blocking is allowed, no other `AutoVmcb`, spinlocks, or active
            // `ChainLockTransaction` are held; this block neither blocks nor re-enables interrupts
            // or preemption early, and `guard` drops on this thread.
            let guard = unsafe { AutoVmcb::new(pa) };
            expect_true!(guard.is_valid());
            expect_true!(ints_disabled());
            expect_true!(blocking_disallowed());
        }

        expect_false!(ints_disabled());
        expect_false!(blocking_disallowed());
    }
}
