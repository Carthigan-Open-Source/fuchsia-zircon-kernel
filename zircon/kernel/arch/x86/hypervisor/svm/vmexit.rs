// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Handling of AMD SVM `#VMEXIT` intercepts.

use core::mem::{MaybeUninit, size_of};
use debug::{dprintf, ltracef};
use zr::static_assert;
use zx_status::Status;
use zx_types::{ZX_GUEST_TRAP_BELL, zx_gpaddr_t, zx_port_packet_t, zx_vaddr_t};

use super::super::common::cpuid::{CpuidRegs, emulate_cpuid, mask_xsave_cpuid, xsave_cpuid_bounds};
use super::super::common::hypercall::{VmCallInfo, handle_hypercall};
use super::super::common::local_apic::LocalApicState;
use super::super::common::msr::{CommonRdmsr, handle_common_rdmsr, handle_common_wrmsr};
use super::super::common::pv::PvClockState;
use super::super::common::regs::{
    GuestRegDump, cr0_cache_bits_invalid, default_operand_size as common_default_operand_size,
    dump_guest_regs, edx_eax,
};
use super::super::common::trap::{
    MAX_INSTRUCTION_SIZE, MemTrapInfo, dispatch_mem_trap, handle_gpa_page_fault, handle_io_trap,
};
use super::super::common::vcpu_common::VcpuCommon;
use super::super::common::xcr::emulate_xsetbv;
use super::state::SvmGuestState;
use super::vcpu::{INTERCEPT_DR_LAZY_MASK, NMI_IRET_STEP_EXCP_MASK, NmiState, SoftwareNmiState};
use super::vmcb::{
    AutoVmcb, CrExitInfo, EventInj, ExitCode, INT_STATE_INTERRUPT_SHADOW, INTERCEPT_MISC1_IRET,
    IntCtl, NpfExitInfo, Vmcb, io_info_from_exit_info, is_msr_write,
};
use crate::arch_rs::x86::feature::{
    MAX_SUPPORTED_CPUID, MAX_SUPPORTED_CPUID_EXT, X86_FEATURE_AMD_TOPO, X86_FEATURE_FSGSBASE,
    X86_FEATURE_INVLPGB, X86_FEATURE_INVPCID, X86_FEATURE_PCID, X86_FEATURE_PKU, X86_FEATURE_SMAP,
    X86_FEATURE_SMEP, X86_FEATURE_SVM, X86_FEATURE_SVM_DECODE_ASSISTS, X86_FEATURE_UMIP,
    X86CpuidLeafNum, x86_feature_test,
};
use crate::arch_rs::x86::interrupts::{
    X86_INT_ALIGNMENT_CHECK, X86_INT_DEBUG, X86_INT_GP_FAULT, X86_INT_INVALID_OP,
    X86_INT_INVALID_TSS, X86_INT_PAGE_FAULT, X86_INT_SEGMENT_NOT_PRESENT, X86_INT_STACK_FAULT,
};
use crate::arch_rs::x86::mmu::{
    ADDR_OFFSET, NO_OF_PT_ENTRIES, PD_SHIFT, PDP_SHIFT, PML4_SHIFT, PT_SHIFT, X86_HUGE_PAGE_FRAME,
    X86_LARGE_PAGE_FRAME, X86_MMU_PG_P, X86_MMU_PG_PS, X86_PDPT_ADDR_MASK, X86_PG_FRAME,
};
use crate::arch_rs::x86::registers::{
    X86_CR0_CD, X86_CR0_EM, X86_CR0_ET, X86_CR0_MP, X86_CR0_NE, X86_CR0_NW, X86_CR0_PE, X86_CR0_PG,
    X86_CR0_TS, X86_CR0_WP, X86_CR4_FSGSBASE, X86_CR4_LA57, X86_CR4_OSFXSR, X86_CR4_OSXMMEXPT,
    X86_CR4_OSXSAVE, X86_CR4_PAE, X86_CR4_PCIDE, X86_CR4_PGE, X86_CR4_SMAP, X86_CR4_SMEP,
    X86_CR4_UMIP, X86_DR6_BS, X86_DR6_USER_MASK, X86_EFER_LMA, X86_EFER_LME, X86_EFER_NXE,
    X86_EFER_SCE, X86_EFER_SVME, X86_FLAGS_TF, X86_MSR_AMD_F10_DE_CFG,
    X86_MSR_AMD_F10_DE_CFG_LFENCE_SERIALIZE, X86_MSR_AMD_LS_CFG, X86_MSR_AMD_SYSCFG,
    X86_MSR_AMD_TOP_MEM, X86_MSR_AMD_TOP_MEM2, X86_MSR_AMD_VIRT_SPEC_CTRL, X86_MSR_AMD_VM_CR,
    X86_MSR_AMD_VM_HSAVE_PA, X86_MSR_IA32_EFER, X86_MSR_IA32_MISC_ENABLE, X86_MSR_K7_HWCR,
    xsave_supported,
};
use crate::arch_rs::x86::vm::is_vaddr_canonical;
use crate::hypervisor::aspace::GuestPhysicalAspace;
use crate::hypervisor::ktrace::{VcpuExit, ktrace_vcpu_exit};
use crate::hypervisor::state_invalidator::Invalidate;
use crate::hypervisor::trap_map::{Trap, TrapMap};
use crate::kernel::thread::ZX_ERR_INTERNAL_INTR_KILLED;

const LOCAL_TRACE: u32 = 0;

/// Exception exit codes temporarily intercepted alongside `#DB`/`#GP`/`#PF` during software NMI
/// `IRET` single-step completion (`NMI_IRET_STEP_EXCP_MASK`).
const EXCP_TS: ExitCode = ExitCode(ExitCode::EXCP_BASE.0 + X86_INT_INVALID_TSS.0 as u64);
const EXCP_NP: ExitCode = ExitCode(ExitCode::EXCP_BASE.0 + X86_INT_SEGMENT_NOT_PRESENT.0 as u64);
const EXCP_SS: ExitCode = ExitCode(ExitCode::EXCP_BASE.0 + X86_INT_STACK_FAULT.0 as u64);
const EXCP_AC: ExitCode = ExitCode(ExitCode::EXCP_BASE.0 + X86_INT_ALIGNMENT_CHECK.0 as u64);

/// Architectural `CR0` Alignment Mask (`AM`) bit (not defined in `registers.rs`).
const CR0_AM: u64 = 1 << 18;

/// Defined architectural bits in `CR0[31:0]` (`PE | MP | EM | TS | ET | NE | WP | AM | NW | CD |
/// PG`). Reserved MBZ bits (`6..=15`, `17`, `19..=28`) are ignored on `MOV to CR0` and read back
/// as `0`.
const CR0_DEFINED_BITS: u64 = X86_CR0_PE
    | X86_CR0_MP
    | X86_CR0_EM
    | X86_CR0_TS
    | X86_CR0_ET
    | X86_CR0_NE
    | X86_CR0_WP
    | CR0_AM
    | X86_CR0_NW
    | X86_CR0_CD
    | X86_CR0_PG;

/// Architectural `CR4` feature bits that do not have named constants in `registers.rs`.
const CR4_VME: u64 = 1 << 0;
const CR4_PVI: u64 = 1 << 1;
const CR4_TSD: u64 = 1 << 2;
const CR4_DE: u64 = 1 << 3;
const CR4_PSE_BIT: u64 = 1 << 4;
const CR4_MCE: u64 = 1 << 6;
const CR4_PCE: u64 = 1 << 8;

/// Guest-writable architectural `IA32_EFER` bits (excludes `SVME` and reserved bits).
const GUEST_ALLOWED_EFER_BITS: u64 = X86_EFER_SCE | X86_EFER_LME | X86_EFER_LMA | X86_EFER_NXE;

/// AMD CPUID leaf `0x8000_001F` (Encrypted Memory Capabilities / SME / SEV).
const X86_CPUID_AMD_ENCRYPTED_MEMORY: u32 = 0x8000_001f;

/// AMD CPUID leaf `0x8000_0021` (Extended Feature Identification 2).
const X86_CPUID_AMD_EXT_FEATURE_ID_2: u32 = 0x8000_0021;

/// Safe informational bits allowlisted in AMD CPUID leaf `0x8000_0021` EAX:
/// NoNestedDataBp (0), LFenceAlwaysSerializing (2), NullSelectClearsBase (6).
/// All other bits (including UpperAddressIgnore [7], AutomaticIBRS [8], PrefetchCtlMsr [13],
/// and CpuidUserDis [17]) are cleared.
const AMD_EXT_FEATURE_ID_2_EAX_ALLOW_MASK: u32 = (1 << 0) | (1 << 2) | (1 << 6);

/// Unvirtualized PQOS features cleared from `CPUID.(0x7, 0)` EBX: PQM (12), PQE (15).
const AMD_LEAF7_SUBLEAF0_EBX_CLEAR_MASK: u32 = (1 << 12) | (1 << 15);

/// Unvirtualized protection-key and shadow-stack features cleared from `CPUID.(0x7, 0)` ECX:
/// PKU (3), OSPKE (4), CET_SS (7).
const AMD_LEAF7_SUBLEAF0_ECX_CLEAR_MASK: u32 = (1u32 << X86_FEATURE_PKU.bit) | (1 << 4) | (1 << 7);

/// Unvirtualized indirect-branch tracking feature cleared from `CPUID.(0x7, 0)` EDX: CET_IBT (20).
const AMD_LEAF7_SUBLEAF0_EDX_CLEAR_MASK: u32 = 1 << 20;

/// Unvirtualized AMD features cleared from CPUID leaf `0x8000_0001` ECX:
/// SVM (2), OSVW (9), IBS (10), SKINIT (12), WDT (13), LWP (15), TCE (17), NodeId (19),
/// TopologyExtensions (22), PerfCtrExtCore (23), PerfCtrExtNB (24), DataBkptExt (26),
/// PerfTsc (27), PerfCtrExtL2I (28), MwaitX (29).
const AMD_EXT_ECX_CLEAR_MASK: u32 = (1u32 << X86_FEATURE_SVM.bit)
    | (1u32 << X86_FEATURE_AMD_TOPO.bit)
    | (1 << 9)
    | (1 << 10)
    | (1 << 12)
    | (1 << 13)
    | (1 << 15)
    | (1 << 17)
    | (1 << 19)
    | (1 << 23)
    | (1 << 24)
    | (1 << 26)
    | (1 << 27)
    | (1 << 28)
    | (1 << 29);

/// Unvirtualized AMD feature cleared from CPUID leaf `0x8000_0001` EDX: FFXSR (25).
const AMD_EXT_EDX_CLEAR_MASK: u32 = 1 << 25;

/// Unvirtualized AMD features cleared from CPUID leaf `0x8000_0008` EBX:
/// InstRetCntMsr (1), INVLPGB (3), RDPRU (4), IBPB (12), IBRS (14), STIBP (15),
/// IbrsAlwaysOn (16), StibpAlwaysOn (17), IbrsPreferred (18), IbrsSameMode (19),
/// INVLPGBnestedPages (21), PPIN (23), SSBD (24), VirtSsbd (25), CPPC (27), PSFD (28),
/// IBPB_RET (30).
const AMD_ADDR_SIZES_EBX_CLEAR_MASK: u32 = (1u32 << X86_FEATURE_INVLPGB.bit)
    | (1 << 1)
    | (1 << 4)
    | (1 << 12)
    | (1 << 14)
    | (1 << 15)
    | (1 << 16)
    | (1 << 17)
    | (1 << 18)
    | (1 << 19)
    | (1 << 21)
    | (1 << 23)
    | (1 << 24)
    | (1 << 25)
    | (1 << 27)
    | (1 << 28)
    | (1 << 30);

/// Increments the guest statistic `$name` of the current CPU.
macro_rules! guest_stats_inc {
    ($name:ident) => {
        // Relaxed: the statistics are independent counters that do not synchronize any other
        // memory.
        $crate::kernel::percpu::PerCpu::get_current()
            .gstats
            .arch
            .$name
            .fetch_add(1, core::sync::atomic::Ordering::Relaxed)
    };
}

/// Immediate operand encoding for supported MMIO opcodes in [`mmio_insn_len`].
#[derive(Clone, Copy)]
enum ImmKind {
    None,
    Imm8,
    Imm16Or32,
    Group3Byte,
}

/// Architectural 32-bit non-PAE guest page-table address masks for software instruction fetches
/// when AMD SVM Decode Assists is unavailable (`CPUID[0x8000_000A].EDX[7] == 0`) or returns zero
/// bytes (PAE and 64-bit entry bits and frame masks come from `arch_rs::x86::mmu`).
const PT_ADDR_MASK_32: u64 = 0xffff_f000;
const PT_PSE_4M_LO_MASK: u64 = 0xffc0_0000;

/// Decoded instruction variant intercepted by `INTERCEPT_CR0_WRITE` or `INTERCEPT_CR4_WRITE`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CrWriteKind {
    MovCr(u8),
    Clts,
}

/// Decoded `CR0`/`CR4` write instruction and its encoded byte length.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DecodedCrWrite {
    kind: CrWriteKind,
    len: u8,
}

/// Decodes a `MOV CRn, gpr` (`0F 22 /r`) or `CLTS` (`0F 06`) instruction from `bytes` when AMD
/// SVM Decode Assists is unavailable to populate `EXITINFO1`.
///
/// Matching [`mmio_insn_len`], accepts legacy prefixes followed by an optional single canonical
/// `REX` prefix immediately before `0x0F` (safely rejecting multiple or interleaved `REX` prefixes
/// with `Status::NOT_SUPPORTED`). Rejects `LOCK` (`0xF0`), which aliases `MOV CR0` to `CR8` on
/// AMD64, rejects `LMSW` (`0F 01 /6`) with `Status::NOT_SUPPORTED`, accepts prefixed `CLTS` when
/// `expected_cr == TargetCr::Cr0` (unlike [`handle_cr0_write`], which matches only unprefixed
/// 2-byte `CLTS`), and validates that the target control register matches `expected_cr` (catching
/// `REX.R` `CR8` writes and concurrent guest code modification).
fn decode_cr_write_insn(
    bytes: &[u8],
    expected_cr: TargetCr,
    is_64bit: bool,
) -> Result<DecodedCrWrite, Status> {
    let mut pos = 0usize;
    // Consume legacy prefixes except `LOCK` (`0xF0`), which aliases `CR0` to `CR8` on AMD64.
    while let Some(&b) = bytes.get(pos) {
        match b {
            0x26 | 0x2e | 0x36 | 0x3e | 0x64 | 0x65 | 0x66 | 0x67 | 0xf2 | 0xf3 => pos += 1,
            _ => break,
        }
    }

    let mut rex_r = false;
    let mut rex_b = false;
    if is_64bit {
        let b = *bytes.get(pos).ok_or(Status::IO_DATA_INTEGRITY)?;
        if (b & 0xf0) == 0x40 {
            rex_r = (b & 0x04) != 0;
            rex_b = (b & 0x01) != 0;
            pos += 1;
        }
    }

    let op = *bytes.get(pos).ok_or(Status::IO_DATA_INTEGRITY)?;
    pos += 1;
    if op != 0x0f {
        return Err(Status::NOT_SUPPORTED);
    }
    let op2 = *bytes.get(pos).ok_or(Status::IO_DATA_INTEGRITY)?;
    pos += 1;

    let kind = match op2 {
        0x22 => {
            // Per AMD APM Vol. 3 (`MOV CRn`), the ModRM `mod` bits are ignored and `r/m` always
            // selects the source GPR (no SIB or displacement bytes follow).
            let modrm = *bytes.get(pos).ok_or(Status::IO_DATA_INTEGRITY)?;
            pos += 1;
            let cr = (u8::from(rex_r) << 3) | ((modrm >> 3) & 0b111);
            if cr != expected_cr as u8 {
                return Err(Status::IO_DATA_INTEGRITY);
            }
            let gpr = (u8::from(rex_b) << 3) | (modrm & 0b111);
            CrWriteKind::MovCr(gpr)
        }
        0x06 if expected_cr == TargetCr::Cr0 => CrWriteKind::Clts,
        0x01 => {
            // Ensure truncated `0F 01` reports `IO_DATA_INTEGRITY`; `LMSW` is unsupported.
            let _ = *bytes.get(pos).ok_or(Status::IO_DATA_INTEGRITY)?;
            return Err(Status::NOT_SUPPORTED);
        }
        _ => return Err(Status::NOT_SUPPORTED),
    };

    if pos > usize::from(MAX_INSTRUCTION_SIZE) {
        return Err(Status::IO_DATA_INTEGRITY);
    }
    Ok(DecodedCrWrite { kind, len: pos as u8 })
}

static_assert!(size_of::<zx_gpaddr_t>() == size_of::<u64>());
static_assert!(NO_OF_PT_ENTRIES.is_power_of_two());

fn read_guest_bytes<const N: usize>(
    gpa: &GuestPhysicalAspace,
    paddr: u64,
) -> Result<[u8; N], Status> {
    let mut buf = [MaybeUninit::<u8>::uninit(); N];
    gpa.read(paddr as zx_gpaddr_t, &mut buf)?.try_into().map_err(|_| Status::INTERNAL)
}

fn read_guest_u32(gpa: &GuestPhysicalAspace, paddr: u64) -> Result<u32, Status> {
    read_guest_bytes(gpa, paddr).map(u32::from_le_bytes)
}

fn read_guest_u64(gpa: &GuestPhysicalAspace, paddr: u64) -> Result<u64, Status> {
    read_guest_bytes(gpa, paddr).map(u64::from_le_bytes)
}

/// Returns whether the guest VCPU in `vmcb` is executing in 64-bit mode (`EFER.LMA && CS.L`).
#[inline]
const fn is_64bit_mode(vmcb: &Vmcb) -> bool {
    (vmcb.save.efer & X86_EFER_LMA) != 0 && vmcb.save.cs.is_long_mode()
}

/// Advances `rip` (or linear address) by `len` bytes, wrapping modulo `2^64` in 64-bit mode and
/// modulo `2^32` outside 64-bit mode.
#[inline]
fn next_rip_for_mode(rip: u64, len: u64, is_64bit: bool) -> u64 {
    if is_64bit { rip.wrapping_add(len) } else { u64::from((rip as u32).wrapping_add(len as u32)) }
}

/// Computes the guest linear address of `CS:RIP` (wrapping modulo `2^32` outside 64-bit mode).
#[inline]
fn guest_rip_linear(vmcb: &Vmcb, is_64bit: bool) -> u64 {
    if is_64bit {
        vmcb.save.rip
    } else {
        u64::from((vmcb.save.cs.base as u32).wrapping_add(vmcb.save.rip as u32))
    }
}

/// Snapshot of guest control registers governing linear-to-physical translation.
#[derive(Clone, Copy)]
struct GuestPagingState {
    cr0: u64,
    cr3: u64,
    cr4: u64,
    efer: u64,
}

impl GuestPagingState {
    #[inline]
    fn from_vmcb(vmcb: &Vmcb) -> Self {
        Self { cr0: vmcb.save.cr0, cr3: vmcb.save.cr3, cr4: vmcb.save.cr4, efer: vmcb.save.efer }
    }
}

/// Starting bit shift for [`walk_64bit_pt`] (each level steps down by `ADDR_OFFSET` bits to
/// `PT_SHIFT`).
#[derive(Clone, Copy)]
#[repr(usize)]
enum PtTopShift {
    LongMode4 = PML4_SHIFT,
    Pae = PD_SHIFT,
}

/// Walks 64-bit page-table levels starting at `top_shift` (`PML4_SHIFT -> PDP_SHIFT -> PD_SHIFT ->
/// PT_SHIFT` for 4-level long mode, or `PD_SHIFT -> PT_SHIFT` for 32-bit PAE) from `table_base`
/// (must be 4-KiB aligned).
///
/// Rejects reserved `PML4E.PS` (bit 7) with `Status::IO_DATA_INTEGRITY`.
fn walk_64bit_pt(
    gpa: &GuestPhysicalAspace,
    table_base: u64,
    vaddr: u64,
    top_shift: PtTopShift,
) -> Result<zx_gpaddr_t, Status> {
    let mut table = table_base;
    let mut shift = top_shift as usize;
    loop {
        let index = (vaddr >> (shift & 63)) & ((NO_OF_PT_ENTRIES - 1) as u64);
        let entry = read_guest_u64(gpa, table | (index << 3))?;
        if (entry & X86_MMU_PG_P) == 0 {
            return Err(Status::NOT_FOUND);
        }
        if (entry & X86_MMU_PG_PS) != 0 {
            match shift {
                PML4_SHIFT => return Err(Status::IO_DATA_INTEGRITY),
                PDP_SHIFT => {
                    return Ok(
                        ((entry & X86_HUGE_PAGE_FRAME) | (vaddr & ((1u64 << PDP_SHIFT) - 1)))
                            as zx_gpaddr_t,
                    );
                }
                PD_SHIFT => {
                    return Ok(
                        ((entry & X86_LARGE_PAGE_FRAME) | (vaddr & ((1u64 << PD_SHIFT) - 1)))
                            as zx_gpaddr_t,
                    );
                }
                _ => {}
            }
        }
        table = entry & X86_PG_FRAME;
        if shift == PT_SHIFT {
            return Ok((table | (vaddr & (page::MASK as u64))) as zx_gpaddr_t);
        }
        shift -= ADDR_OFFSET;
    }
}

/// Translates guest linear address `vaddr` to a guest physical address using the guest paging
/// mode configured by `paging`.
///
/// Supports non-paged mode (`CR0.PG == 0`), 32-bit non-PAE paging (including 4-MiB PSE-36 pages),
/// 32-bit PAE paging (including 2-MiB pages), and 4-level long-mode paging (including 2-MiB and
/// 1-GiB pages). Rejects `CR4.LA57` with `Status::NOT_SUPPORTED`, non-canonical 48-bit addresses
/// with `Status::OUT_OF_RANGE`, and reserved `PML4E.PS` with `Status::IO_DATA_INTEGRITY`. Does not
/// update accessed/dirty bits or validate other reserved, permission, or `NX` bits (hardware
/// already validated the walk on a non-raced exit, and out-of-bounds GPAs are rejected by
/// [`GuestPhysicalAspace::read`]). Must be called with interrupts enabled, blocking permitted, and
/// no locks held.
fn translate_guest_vaddr(
    gpa: &GuestPhysicalAspace,
    paging: &GuestPagingState,
    vaddr: u64,
) -> Result<zx_gpaddr_t, Status> {
    if (paging.cr0 & X86_CR0_PG) == 0 {
        return Ok(u64::from(vaddr as u32) as zx_gpaddr_t);
    }
    if (paging.efer & X86_EFER_LMA) != 0 {
        if (paging.cr4 & X86_CR4_LA57) != 0 {
            return Err(Status::NOT_SUPPORTED);
        }
        // Reject non-canonical 48-bit linear addresses.
        if !is_vaddr_canonical(vaddr as usize) {
            return Err(Status::OUT_OF_RANGE);
        }
        return walk_64bit_pt(gpa, paging.cr3 & X86_PG_FRAME, vaddr, PtTopShift::LongMode4);
    }
    let vaddr32 = u64::from(vaddr as u32);
    if (paging.cr4 & X86_CR4_PAE) != 0 {
        let pdpt_base = paging.cr3 & X86_PDPT_ADDR_MASK;
        let pdpte_idx = (vaddr32 >> PDP_SHIFT) & 0x3;
        let pdpte = read_guest_u64(gpa, pdpt_base | (pdpte_idx << 3))?;
        if (pdpte & X86_MMU_PG_P) == 0 {
            return Err(Status::NOT_FOUND);
        }
        return walk_64bit_pt(gpa, pdpte & X86_PG_FRAME, vaddr32, PtTopShift::Pae);
    }
    let pd_base = paging.cr3 & PT_ADDR_MASK_32;
    let pde = u64::from(read_guest_u32(gpa, pd_base | (((vaddr32 >> 22) & 0x3ff) << 2))?);
    if (pde & X86_MMU_PG_P) == 0 {
        return Err(Status::NOT_FOUND);
    }
    if (paging.cr4 & CR4_PSE_BIT) != 0 && (pde & X86_MMU_PG_PS) != 0 {
        let phys_hi = ((pde >> 13) & 0xff) << 32;
        let phys_lo = pde & PT_PSE_4M_LO_MASK;
        return Ok((phys_hi | phys_lo | (vaddr32 & ((1u64 << 22) - 1))) as zx_gpaddr_t);
    }
    let pt_base = pde & PT_ADDR_MASK_32;
    let pte = u64::from(read_guest_u32(gpa, pt_base | (((vaddr32 >> PT_SHIFT) & 0x3ff) << 2))?);
    if (pte & X86_MMU_PG_P) == 0 {
        return Err(Status::NOT_FOUND);
    }
    Ok(((pte & PT_ADDR_MASK_32) | (vaddr32 & (page::MASK as u64))) as zx_gpaddr_t)
}

/// Translates `linear` and reads `dst.len()` bytes from a single guest 4-KiB page into `dst`.
///
/// Caller must ensure `dst.len() <= MAX_INSTRUCTION_SIZE` and that `[linear, linear + dst.len())`
/// does not cross a 4-KiB page boundary.
fn fetch_guest_page_bytes(
    gpa: &GuestPhysicalAspace,
    vmcb: &Vmcb,
    linear: u64,
    dst: &mut [u8],
) -> Result<(), Status> {
    debug_assert!(dst.len() <= usize::from(MAX_INSTRUCTION_SIZE));
    debug_assert!(((linear as usize) & page::MASK) + dst.len() <= page::SIZE);
    let paddr = translate_guest_vaddr(gpa, &GuestPagingState::from_vmcb(vmcb), linear)?;
    let mut scratch = [MaybeUninit::<u8>::uninit(); MAX_INSTRUCTION_SIZE as usize];
    let read = gpa.read(paddr, &mut scratch[..dst.len()])?;
    dst.copy_from_slice(read);
    Ok(())
}

/// Fetches exactly `dst.len()` instruction bytes starting at `CS:RIP` from guest memory.
///
/// `dst.len()` must be at most `MAX_INSTRUCTION_SIZE` (15). Only translates and reads a second
/// 4-KiB page when `dst` crosses a page boundary, propagating any translation or VM read error
/// from either page. Must be called with interrupts enabled, blocking permitted, and no locks
/// held.
fn fetch_guest_insn_bytes(
    gpa: &GuestPhysicalAspace,
    vmcb: &Vmcb,
    dst: &mut [u8],
) -> Result<(), Status> {
    debug_assert!(dst.len() <= usize::from(MAX_INSTRUCTION_SIZE));
    if dst.is_empty() {
        return Ok(());
    }
    let is_64bit = is_64bit_mode(vmcb);
    let linear = guest_rip_linear(vmcb, is_64bit);
    let page_off = (linear as usize) & page::MASK;
    let first_len = (page::SIZE - page_off).min(dst.len());
    fetch_guest_page_bytes(gpa, vmcb, linear, &mut dst[..first_len])?;
    if first_len < dst.len() {
        core::hint::cold_path();
        let next_linear = next_rip_for_mode(linear, first_len as u64, is_64bit);
        fetch_guest_page_bytes(gpa, vmcb, next_linear, &mut dst[first_len..])?;
    }
    Ok(())
}

/// Failure reason from [`decode_mmio_insn_len`], distinguishing page-boundary truncation from
/// terminal decode errors so [`handle_npf`] and [`fetch_and_decode_mmio_insn_len`] defer or fetch
/// page 2 only on truncation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MmioDecodeError {
    /// More instruction bytes are needed within the 15-byte architectural limit.
    Truncated,
    /// Encoded instruction exceeds `MAX_INSTRUCTION_SIZE` (15 bytes).
    Overlong,
    /// Unsupported opcode, register-to-register ModRM, or invalid `default_operand_size`.
    NotSupported,
}

impl MmioDecodeError {
    const fn into_status(self) -> Status {
        match self {
            Self::Truncated | Self::Overlong => Status::IO_DATA_INTEGRITY,
            Self::NotSupported => Status::NOT_SUPPORTED,
        }
    }
}

/// Internal MMIO length decoder returning structured [`MmioDecodeError`] so [`handle_npf`] and
/// [`fetch_and_decode_mmio_insn_len`] can distinguish truncation from overlong encodings.
fn decode_mmio_insn_len(
    bytes: &[u8],
    default_operand_size: u8,
    is_64bit: bool,
) -> Result<u8, MmioDecodeError> {
    if bytes.is_empty() {
        return Err(MmioDecodeError::Truncated);
    }
    if default_operand_size != 2 && default_operand_size != 4 {
        return Err(MmioDecodeError::NotSupported);
    }

    let mut pos = 0usize;
    let mut has_operand_size_override = false;
    let mut has_address_size_override = false;

    // Consume legacy prefixes (operand-size, address-size, segment overrides, LOCK, REP/REPNE).
    while let Some(&b) = bytes.get(pos) {
        match b {
            0x66 => has_operand_size_override = true,
            0x67 => has_address_size_override = true,
            0x26 | 0x2e | 0x36 | 0x3e | 0x64 | 0x65 | 0xf0 | 0xf2 | 0xf3 => {}
            _ => break,
        }
        pos += 1;
    }

    // Consume optional single REX prefix in 64-bit mode (`0x40..=0x4F`).
    let mut rex_w = false;
    if is_64bit {
        let b = *bytes.get(pos).ok_or(MmioDecodeError::Truncated)?;
        if (b & 0xf0) == 0x40 {
            rex_w = (b & 0x08) != 0;
            pos += 1;
        }
    }

    // Decode opcode (1-byte or 2-byte `0x0F` escape).
    let op = *bytes.get(pos).ok_or(MmioDecodeError::Truncated)?;
    pos += 1;
    let imm_kind = if op == 0x0f {
        let op2 = *bytes.get(pos).ok_or(MmioDecodeError::Truncated)?;
        pos += 1;
        match op2 {
            0xb6 | 0xb7 => ImmKind::None,
            _ => return Err(MmioDecodeError::NotSupported),
        }
    } else {
        match op {
            0x88..=0x8b => ImmKind::None,
            0x80 | 0xc6 => ImmKind::Imm8,
            0x81 | 0xc7 => ImmKind::Imm16Or32,
            0xf6 => ImmKind::Group3Byte,
            _ => return Err(MmioDecodeError::NotSupported),
        }
    };

    // Decode ModRM byte; reject register-to-register (`mod == 0b11`) for MMIO traps.
    let modrm = *bytes.get(pos).ok_or(MmioDecodeError::Truncated)?;
    pos += 1;
    let mod_bits = modrm >> 6;
    let reg = (modrm >> 3) & 0b111;
    let rm = modrm & 0b111;
    if mod_bits == 0b11 {
        return Err(MmioDecodeError::NotSupported);
    }

    // Decode optional SIB byte and displacement length.
    let addr_size_16 = !is_64bit && ((default_operand_size == 2) ^ has_address_size_override);
    let disp_size = if addr_size_16 {
        match mod_bits {
            0b00 if rm == 0b110 => 2,
            0b00 => 0,
            0b01 => 1,
            _ => 2,
        }
    } else {
        let sib_base = if rm == 0b100 {
            let sib = *bytes.get(pos).ok_or(MmioDecodeError::Truncated)?;
            pos += 1;
            Some(sib & 0b111)
        } else {
            None
        };
        match mod_bits {
            0b00 if rm == 0b101 || sib_base == Some(0b101) => 4,
            0b00 => 0,
            0b01 => 1,
            _ => 4,
        }
    };

    // Compute immediate operand size.
    let imm_size = match imm_kind {
        ImmKind::None => 0,
        ImmKind::Imm8 => 1,
        ImmKind::Imm16Or32 => {
            if rex_w {
                4
            } else if (default_operand_size == 2) ^ has_operand_size_override {
                2
            } else {
                4
            }
        }
        ImmKind::Group3Byte => {
            if reg <= 1 {
                1
            } else {
                0
            }
        }
    };

    let total = pos + disp_size + imm_size;
    if total > usize::from(MAX_INSTRUCTION_SIZE) {
        return Err(MmioDecodeError::Overlong);
    }
    if total > bytes.len() {
        return Err(MmioDecodeError::Truncated);
    }
    Ok(total as u8)
}

/// Computes the exact instruction length in bytes for a guest MMIO instruction fetched by AMD
/// SVM Decode Assists (`VMCB.control.guest_insn_bytes[..num_bytes_fetched]`) or by the software
/// [`fetch_and_decode_mmio_insn_len`] fallback.
///
/// Pure safe Rust operating only on `bytes` with zero `unsafe`. Supports the MMIO opcode set
/// handled by the userspace VMM decoder (`80/81`, `88/89`, `8A/8B`, `C6/C7`, `0F B6/B7`, `F6`)
/// across legacy prefixes, REX, ModRM, SIB, displacements, and immediates. Note that `handle_npf`
/// uses this decoder for both `ZX_GUEST_TRAP_MEM` and `ZX_GUEST_TRAP_BELL` traps (unlike Intel
/// VMX, which gets `EXIT_INSTRUCTION_LENGTH` from hardware for any opcode on `BELL` traps), so
/// guest bell writes must use one of these opcodes.
///
/// Returns:
///
/// - `Err(Status::IO_DATA_INTEGRITY)` if `bytes` is empty, truncated, or exceeds 15 bytes.
/// - `Err(Status::NOT_SUPPORTED)` for register-to-register addressing (`ModRM.mod == 3`),
///   invalid `default_operand_size`, or unsupported opcodes.
fn mmio_insn_len(bytes: &[u8], default_operand_size: u8, is_64bit: bool) -> Result<u8, Status> {
    decode_mmio_insn_len(bytes, default_operand_size, is_64bit)
        .map_err(MmioDecodeError::into_status)
}

/// Fetches guest instruction bytes starting at `CS:RIP` and decodes the MMIO/bell instruction
/// length.
///
/// Reads only the first 4-KiB page initially and translates/reads the second page lazily only
/// when decoding the page-1 prefix reports truncation, propagating any page-2 translation or VM
/// read error instead of swallowing it. Must be called with interrupts enabled, blocking
/// permitted, and no locks held.
fn fetch_and_decode_mmio_insn_len(
    gpa: &GuestPhysicalAspace,
    vmcb: &Vmcb,
    default_operand_size: u8,
    is_64bit: bool,
) -> Result<u8, Status> {
    let mut buf = [0u8; MAX_INSTRUCTION_SIZE as usize];
    let linear = guest_rip_linear(vmcb, is_64bit);
    let page_off = (linear as usize) & page::MASK;
    let first_len = (page::SIZE - page_off).min(buf.len());
    fetch_guest_page_bytes(gpa, vmcb, linear, &mut buf[..first_len])?;
    match decode_mmio_insn_len(&buf[..first_len], default_operand_size, is_64bit) {
        Ok(len) => Ok(len),
        Err(MmioDecodeError::Truncated) if first_len < buf.len() => {
            core::hint::cold_path();
            let next_linear = next_rip_for_mode(linear, first_len as u64, is_64bit);
            fetch_guest_page_bytes(gpa, vmcb, next_linear, &mut buf[first_len..])?;
            mmio_insn_len(&buf, default_operand_size, is_64bit)
        }
        Err(err) => Err(err.into_status()),
    }
}

/// Applies AMD-specific CPUID leaf masking after [`emulate_cpuid`].
///
/// `allowed_xcr0` is the mask of `XCR0` bits permitted for the guest (`host_xcr0 &
/// GUEST_XCR0_MASK` when XSAVE is supported, or `0` otherwise); for leaf `0xD` subleaf `0`,
/// `max_xsave_size` supplies the maximum XSAVE area size (`ECX`) for `allowed_xcr0`.
fn mask_amd_cpuid(
    leaf: u32,
    subleaf: u32,
    allowed_xcr0: u64,
    max_xsave_size: Option<u32>,
    regs: &mut CpuidRegs,
) {
    match leaf {
        leaf if leaf == X86CpuidLeafNum::Base as u32 => {
            regs.rax = u64::from((regs.rax as u32).min(MAX_SUPPORTED_CPUID));
        }
        leaf if leaf == X86CpuidLeafNum::ExtendedFeatureFlags as u32 => {
            if subleaf == 0 {
                // Clamp max subleaf to 0 so Zen 4/5 guests do not probe unmasked subleaves > 0,
                // and clear unvirtualized PQOS/PKU/CET features.
                regs.rax = 0;
                regs.rbx &= u64::from(!AMD_LEAF7_SUBLEAF0_EBX_CLEAR_MASK);
                regs.rcx &= u64::from(!AMD_LEAF7_SUBLEAF0_ECX_CLEAR_MASK);
                regs.rdx &= u64::from(!AMD_LEAF7_SUBLEAF0_EDX_CLEAR_MASK);
            } else {
                *regs = CpuidRegs { rax: 0, rbx: 0, rcx: 0, rdx: 0 };
            }
        }
        leaf if leaf == X86CpuidLeafNum::XSave as u32 => {
            mask_xsave_cpuid(subleaf, allowed_xcr0, max_xsave_size, regs);
        }
        leaf if leaf == X86CpuidLeafNum::ExtBase as u32 => {
            regs.rax = u64::from((regs.rax as u32).min(MAX_SUPPORTED_CPUID_EXT));
        }
        leaf if leaf == X86CpuidLeafNum::ExtModelFeatures as u32 => {
            regs.rcx &= u64::from(!AMD_EXT_ECX_CLEAR_MASK);
            regs.rdx &= u64::from(!AMD_EXT_EDX_CLEAR_MASK);
        }
        leaf if leaf == X86CpuidLeafNum::ExtAddressSizes as u32 => {
            regs.rbx &= u64::from(!AMD_ADDR_SIZES_EBX_CLEAR_MASK);
            // Report single core per package (matching leaf 0xB) and clear INVLPGB/RDPRU limits.
            regs.rcx = 0;
            regs.rdx = 0;
        }
        leaf if leaf == X86_CPUID_AMD_EXT_FEATURE_ID_2 => {
            regs.rax &= u64::from(AMD_EXT_FEATURE_ID_2_EAX_ALLOW_MASK);
            regs.rbx = 0;
            regs.rcx = 0;
            regs.rdx = 0;
        }
        leaf if leaf == X86CpuidLeafNum::SvmFeatures as u32
            || leaf == X86CpuidLeafNum::AmdTopology as u32
            || leaf == X86_CPUID_AMD_ENCRYPTED_MEMORY =>
        {
            *regs = CpuidRegs { rax: 0, rbx: 0, rcx: 0, rdx: 0 };
        }
        _ => {}
    }
}

/// Control register targeted by an intercepted CR write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum TargetCr {
    Cr0 = 0,
    Cr4 = 4,
}

/// Deferred post-exit action returned by [`vmexit_handler`] to
/// [`SvmVcpu::enter`](super::vcpu::SvmVcpu::enter) on `Ok`.
///
/// Deferred `SetRax` updates allow handlers that invalidate [`AutoVmcb`] (such as CPL-0
/// `VMMCALL`) to return a new guest `RAX` value written to `VMCB.save.rax` once `AutoVmcb` drops.
/// `DecodeNpfTrap` and `DecodeCrWrite` defer software guest page-table walks and instruction
/// fetches until `AutoVmcb` drops so interrupts and blocking are enabled for
/// [`GuestPhysicalAspace::read`].
#[derive(Clone, Copy)]
pub(super) enum VmExitAction<'a> {
    Continue,
    SetRax(u64),
    FlushTlb,
    EnableGuestDr,
    /// Complete a trapped `#NPF` exit for the matched [`Trap`] via [`complete_npf_trap_fallback`].
    DecodeNpfTrap(&'a Trap),
    /// Complete a `CR0` or `CR4` write exit via [`complete_cr_write_fallback`].
    DecodeCrWrite(TargetCr),
}

static_assert!(size_of::<VmExitAction<'_>>() == 16);

/// Compact outcome returned by [`handle_npf`] (8 bytes via `NonNull` niche on `&Trap`).
#[derive(Clone, Copy)]
enum NpfAction<'a> {
    Continue,
    DecodeTrap(&'a Trap),
}

static_assert!(size_of::<NpfAction<'_>>() == 8);

/// No-op [`Invalidate`] witness used by deferred post-exit handlers that run after [`AutoVmcb`]
/// has already dropped (interrupts and preemption enabled).
struct AlreadyInvalidatedVmcb;

impl Invalidate for AlreadyInvalidatedVmcb {
    #[inline]
    fn invalidate(&mut self) {}
}

/// Snapshot of VMCB exit metadata taken before any handler can invalidate `AutoVmcb`.
struct ExitSnapshot {
    exit_code: ExitCode,
    exit_info_1: u64,
    exit_info_2: u64,
    guest_rip: u64,
    guest_rax: u64,
    guest_cr2: u64,
}

impl ExitSnapshot {
    #[inline]
    fn from_vmcb(raw: &Vmcb) -> Self {
        Self {
            exit_code: raw.control.exit_code,
            exit_info_1: raw.control.exit_info_1,
            exit_info_2: raw.control.exit_info_2,
            guest_rip: raw.save.rip,
            guest_rax: raw.save.rax,
            guest_cr2: raw.save.cr2,
        }
    }
}

/// Logs unexpected `#VMEXIT` handler errors via [`log_vmexit_error`] and returns `result`.
#[inline]
fn log_if_vmexit_error<T>(
    result: Result<T, Status>,
    guest_state: &SvmGuestState,
    snap: &ExitSnapshot,
) -> Result<T, Status> {
    if let Err(status) = &result
        && *status != Status::NEXT
        && *status != Status::INTERRUPTED_RETRY
        && *status != ZX_ERR_INTERNAL_INTR_KILLED
    {
        core::hint::cold_path();
        log_vmexit_error(guest_state, snap, *status);
    }
    result
}

/// Returns whether `exit_code` corresponds to a bit set in [`INTERCEPT_DR_LAZY_MASK`].
const fn is_dr_intercept_exit(exit_code: ExitCode) -> bool {
    let code = exit_code.0;
    if code >= ExitCode::DR0_READ.0 && code < ExitCode::DR0_READ.0 + 16 {
        let dr = (code - ExitCode::DR0_READ.0) as u32;
        (INTERCEPT_DR_LAZY_MASK & (1u32 << dr)) != 0
    } else if code >= ExitCode::DR0_WRITE.0 && code < ExitCode::DR0_WRITE.0 + 16 {
        let dr = (code - ExitCode::DR0_WRITE.0) as u32;
        (INTERCEPT_DR_LAZY_MASK & (1u32 << (16 + dr))) != 0
    } else {
        false
    }
}

/// Returns a printable name for `exit_code`.
fn exit_code_name(exit_code: ExitCode) -> &'static str {
    match exit_code {
        ExitCode::CR0_WRITE => "CR0_WRITE",
        ExitCode::CR4_WRITE => "CR4_WRITE",
        ec if is_dr_intercept_exit(ec) => "DR_ACCESS",
        ExitCode::EXCP_DB => "EXCP_DB",
        EXCP_TS => "EXCP_TS",
        EXCP_NP => "EXCP_NP",
        EXCP_SS => "EXCP_SS",
        ExitCode::EXCP_GP => "EXCP_GP",
        ExitCode::EXCP_PF => "EXCP_PF",
        EXCP_AC => "EXCP_AC",
        ExitCode::INTR => "INTR",
        ExitCode::NMI => "NMI",
        ExitCode::VINTR => "VINTR",
        ExitCode::CPUID => "CPUID",
        ExitCode::IRET => "IRET",
        ExitCode::INVD => "INVD",
        ExitCode::PAUSE => "PAUSE",
        ExitCode::HLT => "HLT",
        ExitCode::INVLPGA => "INVLPGA",
        ExitCode::IOIO => "IOIO",
        ExitCode::MSR => "MSR",
        ExitCode::SHUTDOWN => "SHUTDOWN",
        ExitCode::VMRUN => "VMRUN",
        ExitCode::VMMCALL => "VMMCALL",
        ExitCode::VMLOAD => "VMLOAD",
        ExitCode::VMSAVE => "VMSAVE",
        ExitCode::STGI => "STGI",
        ExitCode::CLGI => "CLGI",
        ExitCode::SKINIT => "SKINIT",
        ExitCode::MONITOR => "MONITOR",
        ExitCode::MWAIT => "MWAIT",
        ExitCode::XSETBV => "XSETBV",
        ExitCode::RDPRU => "RDPRU",
        ExitCode::INVLPGB => "INVLPGB",
        ExitCode::INVLPGB_ILLEGAL => "INVLPGB_ILLEGAL",
        ExitCode::TLBSYNC => "TLBSYNC",
        ExitCode::NPF => "NPF",
        ExitCode::INVALID => "INVALID",
        ExitCode::BUSY => "BUSY",
        _ => "UNKNOWN",
    }
}

#[cold]
#[inline(never)]
fn log_vmexit_error(guest_state: &SvmGuestState, snap: &ExitSnapshot, status: Status) {
    dprintf!(
        CRITICAL,
        "hypervisor: SVM exit handler for {} ({:#x}) returned {}\n",
        exit_code_name(snap.exit_code),
        snap.exit_code.0,
        status.into_raw()
    );
    dump_guest_regs(&GuestRegDump {
        rax: snap.guest_rax,
        rcx: guest_state.rcx,
        rdx: guest_state.rdx,
        rbx: guest_state.rbx,
        rbp: guest_state.rbp,
        rsi: guest_state.rsi,
        rdi: guest_state.rdi,
        r8: guest_state.r8,
        r9: guest_state.r9,
        r10: guest_state.r10,
        r11: guest_state.r11,
        r12: guest_state.r12,
        r13: guest_state.r13,
        r14: guest_state.r14,
        r15: guest_state.r15,
        rip: snap.guest_rip,
        cr2: snap.guest_cr2,
        xcr0: guest_state.xcr0,
    });
    dprintf!(INFO, "exit_info_1: {:#x}  exit_info_2: {:#x}\n", snap.exit_info_1, snap.exit_info_2);
}

#[cold]
#[inline(never)]
fn log_unhandled_npf(guest_paddr: zx_gpaddr_t) {
    dprintf!(CRITICAL, "hypervisor: Unhandled NPT violation {:#x}\n", guest_paddr);
}

/// Advances guest RIP in `raw` to `target_rip` and clears any pending 1-instruction interrupt
/// shadow.
#[inline]
fn advance_rip_to_raw(raw: &mut Vmcb, target_rip: u64) {
    raw.save.rip = target_rip;
    raw.control.int_state &= !INT_STATE_INTERRUPT_SHADOW;
}

/// Advances guest RIP to `target_rip` and clears any pending 1-instruction interrupt shadow.
#[inline]
fn advance_rip_to(vmcb: &mut AutoVmcb, target_rip: u64) {
    advance_rip_to_raw(vmcb.vmcb_mut(), target_rip);
}

/// Advances guest RIP directly from `VMCB.control.next_rip` (`NRIPS`) and clears any interrupt
/// shadow.
#[inline]
fn advance_rip_next(vmcb: &mut AutoVmcb) {
    let next_rip = vmcb.vmcb().control.next_rip;
    advance_rip_to(vmcb, next_rip);
}

/// Reads architectural GPR `gpr` (`0=RAX .. 15=R15`) from `vmcb` / `guest_state`.
fn read_gpr(vmcb: &Vmcb, guest_state: &SvmGuestState, gpr: u8) -> u64 {
    debug_assert!(gpr < 16);
    match gpr & 0xf {
        0 => vmcb.save.rax,
        1 => guest_state.rcx,
        2 => guest_state.rdx,
        3 => guest_state.rbx,
        4 => vmcb.save.rsp,
        5 => guest_state.rbp,
        6 => guest_state.rsi,
        7 => guest_state.rdi,
        8 => guest_state.r8,
        9 => guest_state.r9,
        10 => guest_state.r10,
        11 => guest_state.r11,
        12 => guest_state.r12,
        13 => guest_state.r13,
        14 => guest_state.r14,
        // 15 (masked to 0..=15).
        _ => guest_state.r15,
    }
}

fn handle_cpuid(
    vmcb: &mut AutoVmcb,
    guest_state: &mut SvmGuestState,
    host_xcr0: u64,
    apic_id: u16,
) -> Result<(), Status> {
    advance_rip_next(vmcb);
    let leaf = vmcb.vmcb().save.rax as u32;
    let subleaf = guest_state.rcx as u32;

    let mut regs = CpuidRegs {
        rax: vmcb.vmcb().save.rax,
        rbx: guest_state.rbx,
        rcx: guest_state.rcx,
        rdx: guest_state.rdx,
    };
    let result = emulate_cpuid(&mut regs, apic_id, guest_state.xcr0, || {
        x86_feature_test(X86_FEATURE_INVPCID)
    });
    if result.is_ok() {
        let (allowed_xcr0, max_xsave_size) = xsave_cpuid_bounds(leaf, subleaf, host_xcr0)?;
        mask_amd_cpuid(leaf, subleaf, allowed_xcr0, max_xsave_size, &mut regs);
    }
    vmcb.vmcb_mut().save.rax = regs.rax;
    guest_state.rbx = regs.rbx;
    guest_state.rcx = regs.rcx;
    guest_state.rdx = regs.rdx;
    result
}

fn handle_hlt(
    vmcb: &mut AutoVmcb,
    local_apic_state: &LocalApicState,
    nmi: &SoftwareNmiState,
) -> Result<(), Status> {
    let unmasked_vnmi_pending =
        (vmcb.vmcb().control.int_ctl.0 & (IntCtl::V_NMI | IntCtl::V_NMI_MASK)) == IntCtl::V_NMI;
    advance_rip_next(vmcb);
    if unmasked_vnmi_pending || (nmi.pending && nmi.state == NmiState::Unmasked) {
        return Ok(());
    }
    vmcb.invalidate();
    local_apic_state.wait_for_interrupt()
}

fn handle_ioio(
    vmcb: &mut AutoVmcb,
    traps: &TrapMap,
    packet: &mut zx_port_packet_t,
) -> Result<(), Status> {
    // Per AMD APM Vol. 2 Section 15.10.2 (IN and OUT Behavior), hardware evaluates exceptions
    // related to virtual-8086 mode, IOPL, and the TSS I/O permission bitmap before the SVM IOIO
    // intercept. A `VMEXIT_IOIO` with `CPL > IOPL` is already permitted by the guest's TSS bitmap
    // or V86 state and must not inject `#GP(0)` (matching VMX and KVM).
    let raw = vmcb.vmcb();
    let io_info = io_info_from_exit_info(raw.control.exit_info_1);
    if io_info.access_size == 0 {
        core::hint::cold_path();
        return Err(Status::NOT_SUPPORTED);
    }

    let next_rip = raw.control.exit_info_2;
    let mut guest_rax = raw.save.rax;
    let result = handle_io_trap(&io_info, &mut guest_rax, traps, packet, vmcb, move |vmcb| {
        advance_rip_to(vmcb, next_rip);
    });
    // `handle_io_trap` only modifies `guest_rax` for `IN` (which never invalidates `vmcb`), and
    // may invalidate `vmcb` for async `OUT` traps (which never modify `guest_rax`).
    if vmcb.is_valid() {
        vmcb.vmcb_mut().save.rax = guest_rax;
    }
    result
}

fn handle_rdmsr(
    vmcb: &mut AutoVmcb,
    guest_state: &mut SvmGuestState,
    apic_id: u16,
    local_apic_state: &LocalApicState,
) {
    let result = match guest_state.ecx() {
        // Mask `EFER.SVME` so the guest never observes host SVM enablement.
        X86_MSR_IA32_EFER => CommonRdmsr::Value(vmcb.vmcb().save.efer & !X86_EFER_SVME),
        // Nested SVM is disabled; fault guest accesses to SVM-private MSRs.
        X86_MSR_AMD_VM_CR | X86_MSR_AMD_VM_HSAVE_PA => {
            local_apic_state.inject_gp_fault();
            CommonRdmsr::Faulted
        }
        // Report serializing LFENCE so AMD guests do not attempt to write DE_CFG.
        X86_MSR_AMD_F10_DE_CFG => CommonRdmsr::Value(X86_MSR_AMD_F10_DE_CFG_LFENCE_SERIALIZE),
        // Intel `IA32_MISC_ENABLE` (#GPs on AMD hardware; never execute raw host `rdmsr`) and
        // non-critical AMD platform/config MSRs read as 0.
        X86_MSR_IA32_MISC_ENABLE
        | X86_MSR_K7_HWCR
        | X86_MSR_AMD_SYSCFG
        | X86_MSR_AMD_TOP_MEM
        | X86_MSR_AMD_TOP_MEM2
        | X86_MSR_AMD_LS_CFG
        | X86_MSR_AMD_VIRT_SPEC_CTRL => CommonRdmsr::Value(0),
        _ => handle_common_rdmsr(guest_state.rcx, apic_id, local_apic_state),
    };
    match result {
        CommonRdmsr::Value(val) => {
            advance_rip_next(vmcb);
            guest_state.set_edx_eax(&mut vmcb.vmcb_mut().save.rax, val);
        }
        CommonRdmsr::Faulted => {}
    }
}

/// Handles AMD SVM-specific `WRMSR` intercepts (`IA32_EFER`, SVM-private MSRs, `IA32_MISC_ENABLE`,
/// and non-critical AMD config MSRs).
///
/// Returns `Some(flush_tlb)` if handled (`flush_tlb == true` when `IA32_EFER.NXE` toggled while
/// paging is enabled), or `None` to fall through to [`handle_common_wrmsr`].
fn handle_svm_wrmsr(
    vmcb: &mut AutoVmcb,
    ecx: u32,
    val: u64,
    local_apic_state: &LocalApicState,
) -> Option<bool> {
    match ecx {
        // Reject guest attempts to set `EFER.SVME` or reserved bits (or toggle `LME` while paging
        // is active), preserve `X86_EFER_SVME` in `VMCB.save.efer` while updating `LMA`, and
        // request an ASID TLB flush if `EFER.NXE` toggled while paging is enabled.
        X86_MSR_IA32_EFER => {
            let cr0 = vmcb.vmcb().save.cr0;
            let cur_efer = vmcb.vmcb().save.efer;
            if (val & !GUEST_ALLOWED_EFER_BITS) != 0
                || ((cr0 & X86_CR0_PG) != 0 && ((val ^ cur_efer) & X86_EFER_LME) != 0)
            {
                local_apic_state.inject_gp_fault();
                return Some(false);
            }
            let mut new_efer = (val & !X86_EFER_LMA) | X86_EFER_SVME;
            if (new_efer & X86_EFER_LME) != 0 && (cr0 & X86_CR0_PG) != 0 {
                new_efer |= X86_EFER_LMA;
            }
            let flush_tlb = (cr0 & X86_CR0_PG) != 0 && ((new_efer ^ cur_efer) & X86_EFER_NXE) != 0;
            vmcb.vmcb_mut().save.efer = new_efer;
            advance_rip_next(vmcb);
            Some(flush_tlb)
        }
        // Nested SVM is disabled; fault guest writes to SVM-private MSRs.
        X86_MSR_AMD_VM_CR | X86_MSR_AMD_VM_HSAVE_PA => {
            local_apic_state.inject_gp_fault();
            Some(false)
        }
        // Accept and ignore writes to Intel `IA32_MISC_ENABLE` and non-critical AMD config MSRs.
        X86_MSR_IA32_MISC_ENABLE
        | X86_MSR_K7_HWCR
        | X86_MSR_AMD_F10_DE_CFG
        | X86_MSR_AMD_SYSCFG
        | X86_MSR_AMD_TOP_MEM
        | X86_MSR_AMD_TOP_MEM2
        | X86_MSR_AMD_LS_CFG
        | X86_MSR_AMD_VIRT_SPEC_CTRL => {
            advance_rip_next(vmcb);
            Some(false)
        }
        _ => None,
    }
}

/// Handles a guest `WRMSR` intercept, returning `Ok(true)` if an ASID TLB flush is required.
///
/// # Safety
///
/// - Must not be called from `LocalApicState`'s timer callback.
/// - `local_apic_state` must be initialized, remain pinned in memory until dropped (with
///   `timer.cancel()` called before drop), never be accessed via `&mut` or non-atomic writes
///   while its `timer` is armed or firing, and not have `update_timer`, `set_oneshot`,
///   `set_deadline`, or `cancel` called on `timer` concurrently outside the timer callback (nor
///   `set_oneshot` or `set_deadline` while armed or firing without first calling `cancel()`).
unsafe fn handle_wrmsr(
    vmcb: &mut AutoVmcb,
    guest_state: &SvmGuestState,
    common: &VcpuCommon,
    local_apic_state: &LocalApicState,
    pv_clock: &mut PvClockState,
    packet: &mut zx_port_packet_t,
) -> Result<bool, Status> {
    let ecx = guest_state.ecx();
    let edx = guest_state.edx();
    let eax = vmcb.vmcb().save.rax as u32;
    let val = edx_eax(edx, eax);

    if let Some(flush_tlb) = handle_svm_wrmsr(vmcb, ecx, val, local_apic_state) {
        return Ok(flush_tlb);
    }

    // SAFETY: Caller guarantees `local_apic_state` is initialized and pinned until drop after
    // `timer.cancel()`, has no `&mut` or non-atomic writes while its `timer` is armed or firing,
    // is not called from `deadline_callback`, and has no concurrent timer mutations outside
    // `deadline_callback`.
    unsafe {
        handle_common_wrmsr(
            guest_state.rcx,
            edx,
            eax,
            common.apic_id(),
            local_apic_state,
            pv_clock,
            common.guest().physical_aspace(),
            packet,
            vmcb,
            advance_rip_next,
        )
    }?;
    Ok(false)
}

/// Rejects trapped `#NPF` exits that cannot be emulated as MMIO or bell accesses: guest
/// page-table walks, instruction fetches, `#NPF` during event vectoring (where
/// `svm_complete_interrupts` already moved valid `exit_int_info` into `event_inj` and `CS:RIP` is
/// unrelated to the faulting vector access), and reads of write-only bell traps.
#[inline]
fn validate_npf_trap(vmcb: &Vmcb, npf: NpfExitInfo, trap: &Trap) -> Result<(), Status> {
    if npf.is_guest_pt_walk()
        || npf.is_insn_fetch()
        || vmcb.control.event_inj.is_valid()
        || (trap.kind() == ZX_GUEST_TRAP_BELL && !npf.is_write())
    {
        core::hint::cold_path();
        return Err(Status::NOT_SUPPORTED);
    }
    Ok(())
}

/// Decodes the trapped MMIO/bell instruction length via `decode_len`, advances guest `RIP` in
/// `vmcb` (before `dispatch_mem_trap` so a closed bell port still advances past the bell store),
/// and returns the [`MemTrapInfo`] describing the faulting instruction.
#[inline]
fn decode_and_advance_npf_trap<E>(
    vmcb: &mut Vmcb,
    decode_len: impl FnOnce(&Vmcb, u8, bool) -> Result<u8, E>,
) -> Result<MemTrapInfo, E> {
    let efer = vmcb.save.efer;
    let cs = vmcb.save.cs;
    let guest_rip = vmcb.save.rip;
    let is_64bit = is_64bit_mode(vmcb);
    let default_op_size =
        common_default_operand_size(efer, cs.is_long_mode(), cs.is_default_32bit());
    let insn_len = decode_len(vmcb, default_op_size, is_64bit)?;
    advance_rip_to_raw(vmcb, next_rip_for_mode(guest_rip, u64::from(insn_len), is_64bit));
    Ok(MemTrapInfo {
        guest_cr3: vmcb.save.cr3 as zx_gpaddr_t,
        guest_rip: guest_rip as zx_vaddr_t,
        instruction_size: u32::from(insn_len),
        default_operand_size: default_op_size,
    })
}

fn handle_npf<'a>(
    vmcb: &mut AutoVmcb,
    has_decode_assists: bool,
    gpa: &GuestPhysicalAspace,
    traps: &'a TrapMap,
    packet: &mut zx_port_packet_t,
) -> Result<NpfAction<'a>, Status> {
    let npf = NpfExitInfo::from_exit_info(
        vmcb.vmcb().control.exit_info_1,
        vmcb.vmcb().control.exit_info_2,
    );
    let guest_paddr = npf.guest_paddr() as zx_gpaddr_t;
    match traps.find_trap(ZX_GUEST_TRAP_BELL, guest_paddr) {
        Ok(trap) => {
            let raw = vmcb.vmcb();
            validate_npf_trap(raw, npf, trap)?;
            // Do not read `num_bytes_fetched` or `guest_insn_bytes` when Decode Assists is absent
            // (undefined per AMD APM Vol. 2 Section 15.33.5 and may hold stale data). Also defer
            // when Decode Assists returns 0 bytes or a truncated partial buffer.
            let fetched = if has_decode_assists {
                usize::from(raw.control.num_bytes_fetched).min(usize::from(MAX_INSTRUCTION_SIZE))
            } else {
                0
            };
            if fetched == 0 {
                core::hint::cold_path();
                // Defer the software guest page-table walk and instruction fetch until `AutoVmcb`
                // drops, because `GuestPhysicalAspace::read` requires interrupts enabled and
                // blocking permitted. Carry `trap` so the fallback avoids re-locking `TrapMap`.
                return Ok(NpfAction::DecodeTrap(trap));
            }
            let mem_info = match decode_and_advance_npf_trap(
                vmcb.vmcb_mut(),
                |raw, default_op_size, is_64bit| {
                    decode_mmio_insn_len(
                        &raw.control.guest_insn_bytes[..fetched],
                        default_op_size,
                        is_64bit,
                    )
                },
            ) {
                Ok(mem_info) => mem_info,
                Err(MmioDecodeError::Truncated) if fetched < usize::from(MAX_INSTRUCTION_SIZE) => {
                    core::hint::cold_path();
                    return Ok(NpfAction::DecodeTrap(trap));
                }
                Err(err) => {
                    core::hint::cold_path();
                    return Err(err.into_status());
                }
            };
            dispatch_mem_trap(trap, guest_paddr, !npf.is_write(), packet, vmcb, |_| mem_info)
                .map(|()| NpfAction::Continue)
        }
        Err(Status::NOT_FOUND) => handle_gpa_page_fault(guest_paddr, gpa, vmcb, log_unhandled_npf)
            .map(|()| NpfAction::Continue),
        Err(status) => {
            core::hint::cold_path();
            Err(status)
        }
    }
}

/// Completes a trapped `#NPF` exit for the already-matched `trap` by fetching guest instruction
/// bytes via software page-table walk when AMD SVM Decode Assists is unavailable or returned zero
/// or truncated bytes.
///
/// Must be called after [`AutoVmcb`] drops (interrupts enabled, blocking permitted, no locks
/// held).
#[cold]
#[inline(never)]
pub(super) fn complete_npf_trap_fallback(
    vmcb: &mut Vmcb,
    guest_state: &SvmGuestState,
    gpa: &GuestPhysicalAspace,
    trap: &Trap,
    packet: &mut zx_port_packet_t,
) -> Result<(), Status> {
    let snap = ExitSnapshot::from_vmcb(vmcb);
    let result = (|| {
        let npf = NpfExitInfo::from_exit_info(snap.exit_info_1, snap.exit_info_2);
        validate_npf_trap(vmcb, npf, trap)?;
        let guest_paddr = npf.guest_paddr() as zx_gpaddr_t;
        let mem_info = decode_and_advance_npf_trap(vmcb, |raw, default_op_size, is_64bit| {
            fetch_and_decode_mmio_insn_len(gpa, raw, default_op_size, is_64bit)
        })?;
        let mut state = AlreadyInvalidatedVmcb;
        dispatch_mem_trap(trap, guest_paddr, !npf.is_write(), packet, &mut state, |_| mem_info)
    })();
    log_if_vmexit_error(result, guest_state, &snap)
}

/// Applies an intercepted `CLTS` instruction (`CR0.TS = 0`) and advances guest RIP to `next_rip`.
fn apply_clts(vmcb: &mut Vmcb) {
    vmcb.save.cr0 &= !X86_CR0_TS;
    advance_rip_to_raw(vmcb, vmcb.control.next_rip);
}

/// Validates and applies `MOV CR0, gpr` to `vmcb`, returning `true` if an ASID TLB flush is
/// required.
fn apply_cr0_write(
    vmcb: &mut Vmcb,
    guest_state: &SvmGuestState,
    gpr: u8,
    local_apic_state: &LocalApicState,
) -> bool {
    let raw_val = read_gpr(vmcb, guest_state, gpr);

    // Reject reserved upper 32 bits (in 64-bit mode; outside 64-bit mode `MOV CR0` uses a 32-bit
    // source operand per AMD APM Vol. 3), invalid cache combination (CD=0, NW=1), PG without PE,
    // enabling paging in long mode without CR4.PAE, clearing PG while CR4.PCIDE == 1, or clearing
    // PG while in 64-bit mode (`EFER.LMA == 1 && CS.L == 1`).
    let efer = vmcb.save.efer;
    let cr4 = vmcb.save.cr4;
    let is_64bit = is_64bit_mode(vmcb);
    let val = if is_64bit { raw_val } else { u64::from(raw_val as u32) };
    if (val >> 32) != 0
        || cr0_cache_bits_invalid(val)
        || ((val & X86_CR0_PG) != 0 && (val & X86_CR0_PE) == 0)
        || ((val & X86_CR0_PG) != 0 && (efer & X86_EFER_LME) != 0 && (cr4 & X86_CR4_PAE) == 0)
        || ((val & X86_CR0_PG) == 0 && (cr4 & X86_CR4_PCIDE) != 0)
        || ((val & X86_CR0_PG) == 0 && is_64bit)
    {
        core::hint::cold_path();
        local_apic_state.inject_gp_fault();
        return false;
    }

    let old_cr0 = vmcb.save.cr0;
    let pg_changed = ((val ^ old_cr0) & X86_CR0_PG) != 0;

    // Mask to defined architectural CR0 bits (ignoring reserved MBZ bits in CR0[31:0]), never
    // allow the guest to disable host caching via CD/NW, and force ET = 1.
    let new_cr0 = (val & CR0_DEFINED_BITS & !(X86_CR0_NW | X86_CR0_CD)) | X86_CR0_ET;
    vmcb.save.cr0 = new_cr0;
    if (efer & X86_EFER_LME) != 0 {
        if (new_cr0 & X86_CR0_PG) != 0 {
            vmcb.save.efer = efer | X86_EFER_LMA;
        } else {
            vmcb.save.efer = efer & !X86_EFER_LMA;
        }
    }
    advance_rip_to_raw(vmcb, vmcb.control.next_rip);
    pg_changed
}

/// Handles a `CR0` write intercept (`ExitCode::CR0_WRITE`) when AMD Decode Assists is available,
/// returning `Ok(true)` if an ASID TLB flush is required.
///
/// Under `INTERCEPT_CR0_WRITE`, AMD Decode Assists (AMD APM Vol. 2 Section 15.33.5 and Appendix C
/// Table C-1) guarantees `EXITINFO1[63] == 1` and `EXITINFO1[3:0]` for `MOV CR0, gpr`.
/// Unprefixed `CLTS` (`0F 06`) is uniquely 2 bytes whereas `LMSW` (`0F 01 /6`) is always `>= 3`
/// bytes, so `!is_mov_cr()` emulates unprefixed `CLTS` when `next_rip == rip + 2` without guest
/// memory reads and rejects `LMSW` / prefixed `CLTS` with `Status::NOT_SUPPORTED`.
fn handle_cr0_write(
    vmcb: &mut AutoVmcb,
    guest_state: &SvmGuestState,
    local_apic_state: &LocalApicState,
) -> Result<bool, Status> {
    // Per AMD APM Vol. 2 Section 15.7, hardware checks CPL (`CPL != 0` raises `#GP(0)`) before
    // evaluating CR write intercepts; keep this check as defense-in-depth before handling
    // `MOV CR0`, `CLTS`, or `LMSW`.
    if vmcb.vmcb().save.cpl != 0 {
        core::hint::cold_path();
        local_apic_state.inject_gp_fault();
        return Ok(false);
    }

    let cr_info = CrExitInfo::from_exit_info(vmcb.vmcb().control.exit_info_1);
    if !cr_info.is_mov_cr() {
        // Under `INTERCEPT_CR0_WRITE`, `!is_mov_cr()` covers `CLTS` (`0F 06`, uniquely 2 bytes
        // unprefixed) and `LMSW` (`0F 01 /6`, always >= 3 bytes with ModRM). Because NRIPS
        // populates `next_rip` on `CR0_WRITE` (while Decode Assists leaves `guest_insn_bytes`
        // empty), `next_rip == rip + 2` identifies unprefixed `CLTS` with zero guest memory walks.
        let raw = vmcb.vmcb_mut();
        let is_64bit = is_64bit_mode(raw);
        if raw.control.next_rip == next_rip_for_mode(raw.save.rip, 2, is_64bit) {
            apply_clts(raw);
            return Ok(false);
        }
        return Err(Status::NOT_SUPPORTED);
    }
    Ok(apply_cr0_write(vmcb.vmcb_mut(), guest_state, cr_info.gpr(), local_apic_state))
}

/// Returns the bitmask of `CR4` bits allowed for a guest on this host CPU.
fn allowed_guest_cr4_mask() -> u64 {
    let mut mask = CR4_VME
        | CR4_PVI
        | CR4_TSD
        | CR4_DE
        | CR4_PSE_BIT
        | X86_CR4_PAE
        | CR4_MCE
        | X86_CR4_PGE
        | CR4_PCE
        | X86_CR4_OSFXSR
        | X86_CR4_OSXMMEXPT;
    if x86_feature_test(X86_FEATURE_UMIP) {
        mask |= X86_CR4_UMIP;
    }
    if x86_feature_test(X86_FEATURE_FSGSBASE) {
        mask |= X86_CR4_FSGSBASE;
    }
    if x86_feature_test(X86_FEATURE_PCID) {
        mask |= X86_CR4_PCIDE;
    }
    if xsave_supported() {
        mask |= X86_CR4_OSXSAVE;
    }
    if x86_feature_test(X86_FEATURE_SMEP) {
        mask |= X86_CR4_SMEP;
    }
    if x86_feature_test(X86_FEATURE_SMAP) {
        mask |= X86_CR4_SMAP;
    }
    mask
}

/// Validates and applies `MOV CR4, gpr` to `vmcb`, returning `true` if an ASID TLB flush is
/// required.
fn apply_cr4_write(
    vmcb: &mut Vmcb,
    guest_state: &SvmGuestState,
    gpr: u8,
    local_apic_state: &LocalApicState,
) -> bool {
    let raw_val = read_gpr(vmcb, guest_state, gpr);

    let efer = vmcb.save.efer;
    let old_cr4 = vmcb.save.cr4;
    let cr3 = vmcb.save.cr3;
    let in_long_mode = (efer & X86_EFER_LMA) != 0;
    let is_64bit = is_64bit_mode(vmcb);
    // Outside 64-bit mode, `MOV CR4` uses a 32-bit source operand (AMD APM Vol. 3).
    let val = if is_64bit { raw_val } else { u64::from(raw_val as u32) };
    let enabling_pcide = (old_cr4 & X86_CR4_PCIDE) == 0 && (val & X86_CR4_PCIDE) != 0;
    if (val & !allowed_guest_cr4_mask()) != 0
        || (in_long_mode && (val & X86_CR4_PAE) == 0)
        || (!in_long_mode && (val & X86_CR4_PCIDE) != 0)
        || (enabling_pcide && (cr3 & 0xfff) != 0)
    {
        core::hint::cold_path();
        local_apic_state.inject_gp_fault();
        return false;
    }

    let tlb_bits = X86_CR4_PAE | X86_CR4_PGE | CR4_PSE_BIT | X86_CR4_SMEP | X86_CR4_PCIDE;
    let force_flush = ((val ^ old_cr4) & tlb_bits) != 0;

    vmcb.save.cr4 = val;
    advance_rip_to_raw(vmcb, vmcb.control.next_rip);
    force_flush
}

/// Handles a `CR4` write intercept (`ExitCode::CR4_WRITE`) when AMD Decode Assists is available,
/// returning `Ok(true)` if an ASID TLB flush is required.
fn handle_cr4_write(
    vmcb: &mut AutoVmcb,
    guest_state: &SvmGuestState,
    local_apic_state: &LocalApicState,
) -> Result<bool, Status> {
    // Per AMD APM Vol. 2 Section 15.7, hardware checks CPL (`CPL != 0` raises `#GP(0)`) before
    // evaluating CR write intercepts; keep this check as defense-in-depth.
    if vmcb.vmcb().save.cpl != 0 {
        core::hint::cold_path();
        local_apic_state.inject_gp_fault();
        return Ok(false);
    }

    let cr_info = CrExitInfo::from_exit_info(vmcb.vmcb().control.exit_info_1);
    if !cr_info.is_mov_cr() {
        return Err(Status::NOT_SUPPORTED);
    }
    Ok(apply_cr4_write(vmcb.vmcb_mut(), guest_state, cr_info.gpr(), local_apic_state))
}

/// Dispatches an intercepted `CR0` or `CR4` write, deferring to [`complete_cr_write_fallback`]
/// when Decode Assists is unavailable.
#[inline]
fn dispatch_cr_write(
    vmcb: &mut AutoVmcb,
    guest_state: &SvmGuestState,
    local_apic_state: &LocalApicState,
    target_cr: TargetCr,
    has_decode_assists: bool,
) -> Result<VmExitAction<'static>, Status> {
    if !has_decode_assists {
        core::hint::cold_path();
        if vmcb.vmcb().save.cpl != 0 {
            local_apic_state.inject_gp_fault();
            return Ok(VmExitAction::Continue);
        }
        return Ok(VmExitAction::DecodeCrWrite(target_cr));
    }
    let flush = match target_cr {
        TargetCr::Cr0 => handle_cr0_write(vmcb, guest_state, local_apic_state)?,
        TargetCr::Cr4 => handle_cr4_write(vmcb, guest_state, local_apic_state)?,
    };
    Ok(if flush { VmExitAction::FlushTlb } else { VmExitAction::Continue })
}

/// Completes a `CR0` or `CR4` write intercept by fetching and decoding the guest instruction via
/// software page-table walk when AMD SVM Decode Assists is unavailable to populate `EXITINFO1`.
///
/// Must be called after [`AutoVmcb`] drops (interrupts enabled, blocking permitted, no locks
/// held). Returns `Ok(true)` if an ASID TLB flush is required.
#[cold]
#[inline(never)]
pub(super) fn complete_cr_write_fallback(
    vmcb: &mut Vmcb,
    guest_state: &SvmGuestState,
    gpa: &GuestPhysicalAspace,
    local_apic_state: &LocalApicState,
    target_cr: TargetCr,
) -> Result<bool, Status> {
    let snap = ExitSnapshot::from_vmcb(vmcb);
    let result = (|| {
        // Defense-in-depth; hardware checks CPL before CR write intercepts (AMD APM Vol. 2
        // Section 15.7), and `dispatch_cr_write` already checks CPL before deferring.
        if vmcb.save.cpl != 0 {
            local_apic_state.inject_gp_fault();
            return Ok(false);
        }
        let is_64bit = is_64bit_mode(vmcb);
        // `NRIPS` populates `next_rip` on CR write intercepts even without Decode Assists; use it
        // to bound the fetch to the exact instruction length (avoiding spurious page-2 walks for
        // instructions ending near a page boundary) and verify it against the decoded length to
        // catch concurrent guest code modification.
        let expected_len = if is_64bit {
            vmcb.control.next_rip.wrapping_sub(snap.guest_rip)
        } else {
            u64::from((vmcb.control.next_rip as u32).wrapping_sub(snap.guest_rip as u32))
        };
        if expected_len == 0
            || expected_len > u64::from(MAX_INSTRUCTION_SIZE)
            || vmcb.control.next_rip != next_rip_for_mode(snap.guest_rip, expected_len, is_64bit)
        {
            return Err(Status::IO_DATA_INTEGRITY);
        }
        let mut insn_buf = [0u8; MAX_INSTRUCTION_SIZE as usize];
        let insn_bytes = &mut insn_buf[..expected_len as usize];
        fetch_guest_insn_bytes(gpa, vmcb, insn_bytes)?;
        let decoded = decode_cr_write_insn(insn_bytes, target_cr, is_64bit)?;
        if u64::from(decoded.len) != expected_len {
            return Err(Status::IO_DATA_INTEGRITY);
        }

        match (decoded.kind, target_cr) {
            (CrWriteKind::MovCr(gpr), TargetCr::Cr0) => {
                Ok(apply_cr0_write(vmcb, guest_state, gpr, local_apic_state))
            }
            (CrWriteKind::MovCr(gpr), TargetCr::Cr4) => {
                Ok(apply_cr4_write(vmcb, guest_state, gpr, local_apic_state))
            }
            (CrWriteKind::Clts, _) => {
                apply_clts(vmcb);
                Ok(false)
            }
        }
    })();
    log_if_vmexit_error(result, guest_state, &snap)
}

/// Emulates a guest `XSETBV` instruction by updating `guest_state.xcr0`.
///
/// Injects `#GP(0)` without advancing RIP if `CPL != 0` or if `xsave_supported()` is true and the
/// guest requests any `XCR0` bit outside `host_xcr0 & GUEST_XCR0_MASK` (matching the bits
/// advertised in `CPUID.(0xD, 0)`). Hardware `XCR0` has already been restored to `host_xcr0`
/// before `vmexit_handler` runs; the next `SvmVcpu::load_extended_registers` call loads
/// `guest_state.xcr0` into hardware right before `svm_enter_asm`.
fn handle_xsetbv(
    vmcb: &mut AutoVmcb,
    guest_state: &mut SvmGuestState,
    host_xcr0: u64,
    local_apic_state: &LocalApicState,
) -> Result<(), Status> {
    let raw = vmcb.vmcb();
    let cpl0 = raw.save.cpl == 0;
    let guest_cr4 = raw.save.cr4;
    let val = guest_state.edx_eax(raw.save.rax);
    let ecx = guest_state.ecx();
    if emulate_xsetbv(
        cpl0,
        guest_cr4,
        ecx,
        val,
        &mut guest_state.xcr0,
        host_xcr0,
        local_apic_state,
    )? {
        advance_rip_next(vmcb);
    }
    Ok(())
}

/// Maps an `IRET`-fault exception exit code (`#TS`/`#NP`/`#SS`/`#GP`/`#PF`/`#AC`) to its x86
/// vector.
const fn iret_fault_exception_vector(exit_code: ExitCode) -> Option<u8> {
    match exit_code {
        EXCP_TS => Some(X86_INT_INVALID_TSS.0),
        EXCP_NP => Some(X86_INT_SEGMENT_NOT_PRESENT.0),
        EXCP_SS => Some(X86_INT_STACK_FAULT.0),
        ExitCode::EXCP_GP => Some(X86_INT_GP_FAULT.0),
        ExitCode::EXCP_PF => Some(X86_INT_PAGE_FAULT.0),
        EXCP_AC => Some(X86_INT_ALIGNMENT_CHECK.0),
        _ => None,
    }
}

/// Handles a pre-execution `ExitCode::IRET` intercept (AMD APM Vol. 2 Section 15.7.1) by clearing
/// `INTERCEPT_MISC1_IRET` so the next `VMRUN` executes `IRET` natively while deferring NMI
/// injection until `IRET` completes. If NMIs were already unmasked (e.g. `INTERCEPT_MISC1_IRET`
/// was armed only to wake up after an occupied `event_inj` handler), stay [`NmiState::Unmasked`].
fn handle_iret_exit(vmcb: &mut AutoVmcb, guest_rip: u64, nmi_state: &mut NmiState) {
    vmcb.vmcb_mut().control.intercept_misc1 &= !INTERCEPT_MISC1_IRET;
    if *nmi_state == NmiState::Masked {
        *nmi_state = NmiState::CompletingIret { iret_rip: guest_rip, forced_step: None };
    }
}

/// Restores synthetic single-step state and advances [`NmiState::CompletingIret`] after `#VMEXIT`.
///
/// Whenever `forced_step` was armed by `arm_deferred_nmi_window`, this function unconditionally
/// clears [`NMI_IRET_STEP_EXCP_MASK`], merges back the pre-existing sticky `DR6` user status bits
/// saved prior to `VMRUN` across all exit branches (classifying `#DB` strictly from newly raised
/// `DR6` bits), and whenever `IRET` did not complete (`guest_rip == iret_rip` without a
/// post-`IRET` `#DB` single-step trap), restores `VMCB.save.rflags`'s `X86_FLAGS_TF` from
/// `saved_tf` so synthetic `TF = 1` never leaks across early exits
/// (`INTR`/`NPF`/`Status::NEXT`/`CANCELED`), pre-`IRET` `#DB` faults, or faulting `IRET`s
/// (`#TS`/`#NP`/`#SS`/`#GP`/`#PF`/`#AC`).
///
/// Returns `true` when `exit_code` was one of the temporary `#DB` or `IRET`-fault exception
/// intercepts armed by `forced_step` and has been fully handled (and re-injected if
/// architectural).
fn complete_nmi_iret_step(
    vmcb: &mut AutoVmcb,
    exit_code: ExitCode,
    exit_info_1: u64,
    exit_info_2: u64,
    guest_rip: u64,
    nmi_state: &mut NmiState,
) -> bool {
    const NON_BS_DR6_BITS: u64 = X86_DR6_USER_MASK & !X86_DR6_BS;

    let NmiState::CompletingIret { iret_rip, forced_step } = *nmi_state else {
        return false;
    };
    core::hint::cold_path();

    let Some(step) = forced_step else {
        if guest_rip != iret_rip {
            *nmi_state = NmiState::Unmasked;
        }
        return false;
    };

    let raw = vmcb.vmcb_mut();
    raw.control.intercept_exceptions &= !NMI_IRET_STEP_EXCP_MASK;
    let saved_dr6_user = u64::from(step.saved_dr6_user);

    let restore_tf = |rflags: &mut u64| {
        if step.saved_tf {
            *rflags |= X86_FLAGS_TF;
        } else {
            *rflags &= !X86_FLAGS_TF;
        }
    };

    // 1. Intercepted `IRET`-fault exception (`#TS`, `#NP`, `#SS`, `#GP`, `#PF`, `#AC`).
    if let Some(vector) = iret_fault_exception_vector(exit_code) {
        raw.save.dr6 |= saved_dr6_user;
        if guest_rip == iret_rip {
            restore_tf(&mut raw.save.rflags);
            *nmi_state = NmiState::Masked;
            raw.control.intercept_misc1 |= INTERCEPT_MISC1_IRET;
        } else {
            *nmi_state = NmiState::Unmasked;
        }
        if !raw.control.event_inj.is_valid() {
            if exit_code == ExitCode::EXCP_PF {
                raw.save.cr2 = exit_info_2;
            }
            raw.control.event_inj = EventInj::exception(vector, Some(exit_info_1 as u32));
        }
        return true;
    }

    // 2. Intercepted `#DB`: inspect only bits newly raised during the single-step `VMRUN`
    //    (`new_dr6`) before merging pre-existing sticky `saved_dr6_user` back into `save.dr6`.
    if exit_code == ExitCode::EXCP_DB {
        let new_dr6 = raw.save.dr6 & X86_DR6_USER_MASK;
        if guest_rip == iret_rip && (new_dr6 & X86_DR6_BS) == 0 {
            restore_tf(&mut raw.save.rflags);
            raw.save.dr6 |= saved_dr6_user;
            *nmi_state = NmiState::Masked;
            raw.control.intercept_misc1 |= INTERCEPT_MISC1_IRET;
            if !raw.control.event_inj.is_valid() {
                raw.control.event_inj = EventInj::exception(X86_INT_DEBUG.0, None);
            }
            return true;
        }

        // `IRET` completed and popped guest `RFLAGS` from the stack; do not overwrite
        // `save.rflags`. Clear synthetic `DR6.BS` when `!step.saved_tf` before merging back
        // pre-existing sticky bits so the guest's prior `DR6.BS` is preserved without leaking
        // synthetic `BS`. Architecturally, single-step `#DB` after `IRET` fires iff `TF` was
        // already 1 before `IRET` (`step.saved_tf`), not when `IRET` newly sets `TF` from 0 -> 1.
        *nmi_state = NmiState::Unmasked;
        if !step.saved_tf {
            raw.save.dr6 &= !X86_DR6_BS;
        }
        raw.save.dr6 |= saved_dr6_user;
        if (step.saved_tf || (new_dr6 & NON_BS_DR6_BITS) != 0) && !raw.control.event_inj.is_valid()
        {
            raw.control.event_inj = EventInj::exception(X86_INT_DEBUG.0, None);
        }
        return true;
    }

    // 3. Non-exception exit before `IRET` executed (e.g. `INTR`, `NMI`, `NPF`, `INVALID`/`BUSY`):
    //    restore clean `RFLAGS.TF` and sticky `DR6`, and clear `forced_step` so `enter()` cannot
    //    leak synthetic `TF = 1` on early return and `arm_deferred_nmi_window` re-arms on the next
    //    `VMRUN` if an NMI is still pending.
    raw.save.dr6 |= saved_dr6_user;
    if guest_rip == iret_rip {
        restore_tf(&mut raw.save.rflags);
        *nmi_state = NmiState::CompletingIret { iret_rip, forced_step: None };
        return false;
    }

    // 4. Non-exception exit after `IRET` completed (`guest_rip != iret_rip`): `IRET` already
    //    popped guest `RFLAGS`.
    *nmi_state = NmiState::Unmasked;
    false
}

/// Returns whether `exit_code` is an intercepted SVM or unadvertised instruction that must
/// inject `#UD` into the guest without advancing RIP.
const fn is_ud_intercept_exit(exit_code: ExitCode) -> bool {
    matches!(
        exit_code,
        ExitCode::INVLPGA
            | ExitCode::VMRUN
            | ExitCode::VMLOAD
            | ExitCode::VMSAVE
            | ExitCode::STGI
            | ExitCode::CLGI
            | ExitCode::SKINIT
            | ExitCode::MONITOR
            | ExitCode::MWAIT
            | ExitCode::RDPRU
            | ExitCode::INVLPGB
            | ExitCode::INVLPGB_ILLEGAL
            | ExitCode::TLBSYNC
    )
}

/// Injects `#UD` (`X86_INT_INVALID_OP`, vector 6) without advancing RIP for intercepted SVM and
/// unadvertised instructions, returning `Ok(())` if handled or `Err(Status::NOT_SUPPORTED)`.
fn handle_unhandled_or_ud_exit(
    exit_code: ExitCode,
    local_apic_state: &LocalApicState,
) -> Result<(), Status> {
    if is_ud_intercept_exit(exit_code) {
        local_apic_state.interrupt_tracker.interrupt_const::<{ X86_INT_INVALID_OP.0 as u32 }>();
        Ok(())
    } else {
        core::hint::cold_path();
        Err(Status::NOT_SUPPORTED)
    }
}

fn handle_vmmcall(
    vmcb: &mut AutoVmcb,
    guest_state: &SvmGuestState,
    gpa: &GuestPhysicalAspace,
) -> u64 {
    let raw = vmcb.vmcb();
    let is_cpl0 = raw.save.cpl == 0;
    let info = VmCallInfo::new(
        raw.save.rax,
        guest_state.rbx,
        guest_state.rcx,
        guest_state.rdx,
        guest_state.rsi,
    );
    advance_rip_next(vmcb);
    // Note: when `is_cpl0` is true, `handle_hypercall` invalidates `vmcb` before accessing `gpa`.
    // Return the resulting `RAX` to the caller so it is written after `AutoVmcb` drops.
    handle_hypercall(is_cpl0, &info, gpa, vmcb).0 as u64
}

/// Handles an AMD SVM `#VMEXIT` for the guest of `vmcb`.
///
/// When `xsave_supported()` is true, `host_xcr0` should be the host `XCR0` value captured by
/// `load_extended_registers` (used for safe bitmasking in `handle_cpuid` and `handle_xsetbv`).
///
/// # Safety
///
/// - `vmcb` must not have been invalidated (hardware interrupts and preemption remain disabled).
/// - CPL must be 0, `RFLAGS.DF == 0`, `DR7.GD == 0`, the host IDT must be installed, and `%gs.base`
///   must point to this CPU's initialized `x86_percpu` with `PerCpu`, `current_thread` (in
///   `THREAD_RUNNING` state with unaliased `KernelStack` metadata and rescheduling permitted once
///   `vmcb` is invalidated), and the local APIC initialized.
/// - No spinlocks, thread lock, or active `ChainLockTransaction` may be held (matching
///   `VcpuCommon::enter_our_thread()`).
/// - Must not be called from `LocalApicState`'s timer callback. `local_apic_state` must be
///   initialized, remain pinned in memory until it is dropped (with `timer.cancel()` called before
///   drop), never be accessed via `&mut` or non-atomic writes while its `timer` is armed or firing,
///   and not have `update_timer`, `set_oneshot`, `set_deadline`, or `cancel` called on `timer`
///   concurrently outside the timer callback (nor `set_oneshot` or `set_deadline` while armed or
///   firing without first calling `cancel()`).
#[inline(never)]
#[expect(
    clippy::too_many_arguments,
    reason = "dispatches SVM VM exits across byte-disjoint VCPU state without forming &Vcpu"
)]
pub(super) unsafe fn vmexit_handler<'a>(
    vmcb: &mut AutoVmcb,
    guest_state: &mut SvmGuestState,
    host_xcr0: u64,
    nmi: &mut SoftwareNmiState,
    common: &'a VcpuCommon,
    local_apic_state: &LocalApicState,
    pv_clock: &mut PvClockState,
    packet: &mut zx_port_packet_t,
) -> Result<VmExitAction<'a>, Status> {
    let snap = ExitSnapshot::from_vmcb(vmcb.vmcb());

    if snap.exit_code != ExitCode::INTR && snap.exit_code != ExitCode::IOIO {
        ltracef!(
            "svm exit: {:#x} ({}) rip={:#x} info1={:#x} info2={:#x}\n",
            snap.exit_code.0,
            exit_code_name(snap.exit_code),
            snap.guest_rip,
            snap.exit_info_1,
            snap.exit_info_2
        );
    }

    let iret_step_excp_handled = complete_nmi_iret_step(
        vmcb,
        snap.exit_code,
        snap.exit_info_1,
        snap.exit_info_2,
        snap.guest_rip,
        &mut nmi.state,
    );

    let result = match snap.exit_code {
        ExitCode::INTR => {
            ktrace_vcpu_exit(VcpuExit::ExternalInterrupt, snap.guest_rip);
            guest_stats_inc!(interrupts);
            // SAFETY: Caller's `# Safety` upholds all
            // `AutoVmcb::dispatch_pending_interrupt_and_invalidate` preconditions, and `vmcb` has
            // not yet been invalidated.
            unsafe { vmcb.dispatch_pending_interrupt_and_invalidate() };
            Ok(VmExitAction::Continue)
        }
        ExitCode::NMI => {
            // The physical NMI was already delivered to the host IDT when `svm_enter_asm`
            // executed `stgi`.
            ktrace_vcpu_exit(VcpuExit::ExceptionOrNmi, snap.guest_rip);
            Ok(VmExitAction::Continue)
        }
        ExitCode::VINTR => {
            ktrace_vcpu_exit(VcpuExit::InterruptWindow, snap.guest_rip);
            guest_stats_inc!(interrupt_windows);
            vmcb.interrupt_window_exiting(false);
            Ok(VmExitAction::Continue)
        }
        ExitCode::IRET => {
            ktrace_vcpu_exit(VcpuExit::InterruptWindow, snap.guest_rip);
            guest_stats_inc!(interrupt_windows);
            handle_iret_exit(vmcb, snap.guest_rip, &mut nmi.state);
            Ok(VmExitAction::Continue)
        }
        ExitCode::EXCP_DB
        | EXCP_TS
        | EXCP_NP
        | EXCP_SS
        | ExitCode::EXCP_GP
        | ExitCode::EXCP_PF
        | EXCP_AC
            if iret_step_excp_handled =>
        {
            if snap.exit_code == ExitCode::EXCP_DB {
                ktrace_vcpu_exit(VcpuExit::InterruptWindow, snap.guest_rip);
                guest_stats_inc!(interrupt_windows);
            } else {
                ktrace_vcpu_exit(VcpuExit::ExceptionOrNmi, snap.guest_rip);
            }
            Ok(VmExitAction::Continue)
        }
        ExitCode::CPUID => {
            ktrace_vcpu_exit(VcpuExit::Cpuid, snap.guest_rip);
            guest_stats_inc!(cpuid_instructions);
            handle_cpuid(vmcb, guest_state, host_xcr0, common.apic_id())
                .map(|()| VmExitAction::Continue)
        }
        ExitCode::HLT => {
            ktrace_vcpu_exit(VcpuExit::Hlt, snap.guest_rip);
            guest_stats_inc!(hlt_instructions);
            handle_hlt(vmcb, local_apic_state, nmi).map(|()| VmExitAction::Continue)
        }
        ExitCode::PAUSE => {
            ktrace_vcpu_exit(VcpuExit::Pause, snap.guest_rip);
            guest_stats_inc!(pause_instructions);
            advance_rip_next(vmcb);
            Ok(VmExitAction::Continue)
        }
        ExitCode::IOIO => {
            ktrace_vcpu_exit(VcpuExit::IoInstruction, snap.guest_rip);
            guest_stats_inc!(io_instructions);
            handle_ioio(vmcb, common.guest().traps(), packet).map(|()| VmExitAction::Continue)
        }
        ExitCode::MSR => {
            if is_msr_write(snap.exit_info_1) {
                ktrace_vcpu_exit(VcpuExit::Wrmsr, snap.guest_rip);
                guest_stats_inc!(wrmsr_instructions);
                // SAFETY: Caller guarantees `local_apic_state` is initialized and pinned until
                // drop after `timer.cancel()`, has no `&mut` or non-atomic writes while its
                // `timer` is armed or firing, is not called from `deadline_callback`, and has no
                // concurrent timer mutations outside `deadline_callback`.
                unsafe {
                    handle_wrmsr(vmcb, guest_state, common, local_apic_state, pv_clock, packet)
                }
                .map(|flush| if flush { VmExitAction::FlushTlb } else { VmExitAction::Continue })
            } else {
                ktrace_vcpu_exit(VcpuExit::Rdmsr, snap.guest_rip);
                guest_stats_inc!(rdmsr_instructions);
                handle_rdmsr(vmcb, guest_state, common.apic_id(), local_apic_state);
                Ok(VmExitAction::Continue)
            }
        }
        ExitCode::NPF => {
            ktrace_vcpu_exit(VcpuExit::NptViolation, snap.guest_rip);
            // Reuse `ept_violations` ABI counter in `GuestStats` for `#NPF`.
            guest_stats_inc!(ept_violations);
            let guest = common.guest();
            handle_npf(
                vmcb,
                x86_feature_test(X86_FEATURE_SVM_DECODE_ASSISTS),
                guest.physical_aspace(),
                guest.traps(),
                packet,
            )
            .map(|action| match action {
                NpfAction::Continue => VmExitAction::Continue,
                NpfAction::DecodeTrap(trap) => VmExitAction::DecodeNpfTrap(trap),
            })
        }
        ExitCode::CR0_WRITE | ExitCode::CR4_WRITE => {
            ktrace_vcpu_exit(VcpuExit::ControlRegisterAccess, snap.guest_rip);
            guest_stats_inc!(control_register_accesses);
            let target_cr =
                if snap.exit_code == ExitCode::CR4_WRITE { TargetCr::Cr4 } else { TargetCr::Cr0 };
            dispatch_cr_write(
                vmcb,
                guest_state,
                local_apic_state,
                target_cr,
                x86_feature_test(X86_FEATURE_SVM_DECODE_ASSISTS),
            )
        }
        exit_code if is_dr_intercept_exit(exit_code) => {
            // Defer lazy `guest_dr` allocation and clearing `intercept_dr = 0` until `AutoVmcb`
            // drops (interrupts/preemption enabled); do not advance RIP so the next `VMRUN`
            // executes the instruction natively against the VCPU's private `DR0..DR3`.
            ktrace_vcpu_exit(VcpuExit::ControlRegisterAccess, snap.guest_rip);
            Ok(VmExitAction::EnableGuestDr)
        }
        ExitCode::XSETBV => {
            ktrace_vcpu_exit(VcpuExit::Xsetbv, snap.guest_rip);
            guest_stats_inc!(xsetbv_instructions);
            handle_xsetbv(vmcb, guest_state, host_xcr0, local_apic_state)
                .map(|()| VmExitAction::Continue)
        }
        ExitCode::VMMCALL => {
            ktrace_vcpu_exit(VcpuExit::Vmmcall, snap.guest_rip);
            // Reuse `vmcall_instructions` ABI counter in `GuestStats` for `VMMCALL`.
            guest_stats_inc!(vmcall_instructions);
            Ok(VmExitAction::SetRax(handle_vmmcall(
                vmcb,
                guest_state,
                common.guest().physical_aspace(),
            )))
        }
        ExitCode::SHUTDOWN => {
            core::hint::cold_path();
            ktrace_vcpu_exit(VcpuExit::Shutdown, snap.guest_rip);
            Err(Status::BAD_STATE)
        }
        ExitCode::INVALID | ExitCode::BUSY => {
            core::hint::cold_path();
            ktrace_vcpu_exit(VcpuExit::VmEntryFailure, snap.guest_rip);
            Err(Status::BAD_STATE)
        }
        exit_code => {
            // Nested SVM and `MONITOR`/`MWAIT`/`RDPRU`/`INVLPGB`/`TLBSYNC` are hidden from guest
            // CPUID/EFER; inject `#UD` without advancing RIP (even from CPL 3, where SVM
            // intercepts fire before privilege checks per AMD APM Vol. 2 Section 15.14). Other
            // unvirtualized intercepts (including `INVD`) return `Status::NOT_SUPPORTED`.
            ktrace_vcpu_exit(VcpuExit::NotSupported, snap.guest_rip);
            handle_unhandled_or_ud_exit(exit_code, local_apic_state)
                .map(|()| VmExitAction::Continue)
        }
    };

    log_if_vmexit_error(result, guest_state, &snap)
}

/// Unit tests for AMD SVM exit handlers, MMIO decoding, CPUID masking, MSR/CR/XCR, and NMI state.
#[cfg(ktest)]
#[unittest::suite(name = "x86_svm_vmexit")]
mod tests {
    use pin_init::stack_pin_init;
    use unittest::{
        assert_ok, expect_eq, expect_err, expect_false, expect_true, unwrap_ok, unwrap_some,
    };
    use zx_status::Status;
    use zx_types::{
        ZX_CACHE_POLICY_UNCACHED, ZX_GUEST_TRAP_BELL, ZX_GUEST_TRAP_IO, ZX_GUEST_TRAP_MEM,
        zx_packet_type_t, zx_port_packet_t,
    };

    use super::super::super::common::cpuid::CpuidRegs;
    use super::super::super::common::local_apic::LocalApicState;
    use super::super::super::common::trap::MAX_INSTRUCTION_SIZE;
    use super::super::super::common::xcr::GUEST_XCR0_MASK;
    use super::super::state::SvmGuestState;
    use super::super::vcpu::{
        ForcedIretStep, INTERCEPT_DR_LAZY_MASK, NMI_IRET_STEP_EXCP_MASK, NmiState, SoftwareNmiState,
    };
    use super::super::vmcb::{
        AutoVmcb, EventInj, ExitCode, INT_STATE_INTERRUPT_SHADOW, INTERCEPT_MISC1_IRET, IntCtl,
        SEG_ATTRIB_L, Vmcb, with_vmcb,
    };
    use super::{
        AMD_ADDR_SIZES_EBX_CLEAR_MASK, AMD_EXT_ECX_CLEAR_MASK, AMD_EXT_EDX_CLEAR_MASK,
        AMD_EXT_FEATURE_ID_2_EAX_ALLOW_MASK, AMD_LEAF7_SUBLEAF0_EBX_CLEAR_MASK,
        AMD_LEAF7_SUBLEAF0_ECX_CLEAR_MASK, AMD_LEAF7_SUBLEAF0_EDX_CLEAR_MASK, CR0_AM, CR4_PSE_BIT,
        CrWriteKind, DecodedCrWrite, EXCP_AC, EXCP_NP, EXCP_SS, EXCP_TS, GuestPagingState,
        NpfAction, TargetCr, VmExitAction, X86_CPUID_AMD_ENCRYPTED_MEMORY,
        X86_CPUID_AMD_EXT_FEATURE_ID_2, complete_cr_write_fallback, complete_nmi_iret_step,
        complete_npf_trap_fallback, decode_cr_write_insn, dispatch_cr_write, exit_code_name,
        fetch_and_decode_mmio_insn_len, fetch_guest_insn_bytes, handle_cr0_write, handle_cr4_write,
        handle_hlt, handle_ioio, handle_iret_exit, handle_npf, handle_rdmsr, handle_svm_wrmsr,
        handle_unhandled_or_ud_exit, handle_vmmcall, handle_xsetbv, is_dr_intercept_exit,
        mask_amd_cpuid, mmio_insn_len, translate_guest_vaddr,
    };
    use crate::arch_rs::x86::feature::{
        MAX_SUPPORTED_CPUID, MAX_SUPPORTED_CPUID_EXT, X86_FEATURE_AMD_TOPO, X86_FEATURE_INVLPGB,
        X86_FEATURE_PCID, X86_FEATURE_PKU, X86_FEATURE_SVM, X86CpuidLeafNum, x86_feature_test,
    };
    use crate::arch_rs::x86::interrupts::{
        X86_INT_ALIGNMENT_CHECK, X86_INT_DEBUG, X86_INT_GP_FAULT, X86_INT_INVALID_OP,
        X86_INT_INVALID_TSS, X86_INT_PAGE_FAULT, X86_INT_PLATFORM_BASE,
        X86_INT_SEGMENT_NOT_PRESENT, X86_INT_STACK_FAULT,
    };
    use crate::arch_rs::x86::lapic::{
        APIC_PHYS_BASE, IA32_APIC_BASE_BSP, IA32_APIC_BASE_X2APIC_ENABLE,
        IA32_APIC_BASE_XAPIC_ENABLE,
    };
    use crate::arch_rs::x86::mmu::{X86_MMU_PG_NX, X86_MMU_PG_P, X86_MMU_PG_PS};
    use crate::arch_rs::x86::registers::{
        X86_CR0_CD, X86_CR0_ET, X86_CR0_NE, X86_CR0_NW, X86_CR0_PE, X86_CR0_PG, X86_CR0_TS,
        X86_CR0_WP, X86_CR4_LA57, X86_CR4_OSFXSR, X86_CR4_OSXSAVE, X86_CR4_PAE, X86_CR4_PCIDE,
        X86_CR4_PGE, X86_CR4_PKE, X86_CR4_VMXE, X86_DR6_B0, X86_DR6_BS, X86_DR6_MASK, X86_EFER_LMA,
        X86_EFER_LME, X86_EFER_NXE, X86_EFER_SCE, X86_EFER_SVME, X86_FLAGS_IF,
        X86_FLAGS_IOPL_SHIFT, X86_FLAGS_TF, X86_MSR_AMD_F10_DE_CFG,
        X86_MSR_AMD_F10_DE_CFG_LFENCE_SERIALIZE, X86_MSR_AMD_LS_CFG, X86_MSR_AMD_SYSCFG,
        X86_MSR_AMD_TOP_MEM, X86_MSR_AMD_TOP_MEM2, X86_MSR_AMD_VIRT_SPEC_CTRL, X86_MSR_AMD_VM_CR,
        X86_MSR_AMD_VM_HSAVE_PA, X86_MSR_IA32_APIC_BASE, X86_MSR_IA32_EFER,
        X86_MSR_IA32_MISC_ENABLE, X86_MSR_K7_HWCR, X86_XSAVE_STATE_BIT_SSE,
        X86_XSAVE_STATE_BIT_X87, xgetbv, xsave_supported,
    };
    use crate::hypervisor::aspace::GuestPhysicalAspace;
    use crate::hypervisor::hypervisor_unittest::{MMU_FLAGS, create_mapping, create_vmo};
    use crate::hypervisor::page::PagePtr;
    use crate::hypervisor::trap_map::TrapMap;
    use crate::vm::arch_vm_aspace::ArchMmuFlags;
    use crate::vm::vm_object::VmObjectInterface;

    /// Verifies `mmio_insn_len` across supported MMIO opcodes, prefixes, and addressing modes.
    #[test]
    fn mmio_insn_len_supported_opcodes() {
        // movq $0, (0x3000) -> 12 bytes (even when 15 bytes are prefetched by DecodeAssists).
        let movq_imm_abs: [u8; 15] = [
            0x48, 0xc7, 0x04, 0x25, 0x00, 0x30, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x90, 0x90,
            0x90,
        ];
        expect_eq!(12u8, unwrap_ok!(mmio_insn_len(&movq_imm_abs, 4, true)));
        expect_eq!(12u8, unwrap_ok!(mmio_insn_len(&movq_imm_abs[..12], 4, true)));

        // 0x88 / 0x89 / 0x8A / 0x8B (MOV r/m, r and MOV r, r/m).
        expect_eq!(2u8, unwrap_ok!(mmio_insn_len(&[0x88, 0x06], 4, true)));
        expect_eq!(2u8, unwrap_ok!(mmio_insn_len(&[0x89, 0x08], 4, true)));
        expect_eq!(4u8, unwrap_ok!(mmio_insn_len(&[0x4c, 0x89, 0x60, 0x11], 4, true)));
        expect_eq!(5u8, unwrap_ok!(mmio_insn_len(&[0x66, 0x44, 0x89, 0x70, 0x13], 4, true)));
        expect_eq!(
            7u8,
            unwrap_ok!(mmio_insn_len(&[0x89, 0x04, 0x25, 0xef, 0xcd, 0xab, 0x00], 4, true))
        );
        // RIP-relative mov %eax, disp32(%rip).
        expect_eq!(6u8, unwrap_ok!(mmio_insn_len(&[0x89, 0x05, 0x34, 0x12, 0x00, 0x00], 4, true)));
        expect_eq!(3u8, unwrap_ok!(mmio_insn_len(&[0x40, 0x8a, 0x3e], 4, true)));
        expect_eq!(6u8, unwrap_ok!(mmio_insn_len(&[0x8b, 0x98, 0x00, 0x00, 0x00, 0x01], 4, true)));

        // 0x80 / 0x81 (OR r/m, imm).
        expect_eq!(3u8, unwrap_ok!(mmio_insn_len(&[0x80, 0x08, 0x01], 4, true)));
        expect_eq!(6u8, unwrap_ok!(mmio_insn_len(&[0x81, 0x08, 0x01, 0x00, 0x00, 0x00], 4, true)));
        expect_eq!(4u8, unwrap_ok!(mmio_insn_len(&[0x81, 0x08, 0x01, 0x00], 2, false)));
        expect_eq!(5u8, unwrap_ok!(mmio_insn_len(&[0x66, 0x81, 0x08, 0x01, 0x00], 4, true)));
        expect_eq!(
            7u8,
            unwrap_ok!(mmio_insn_len(&[0x66, 0x44, 0x81, 0x48, 0xff, 0x00, 0x01], 4, true))
        );
        expect_eq!(
            11u8,
            unwrap_ok!(mmio_insn_len(
                &[0x81, 0x0c, 0x25, 0xef, 0xcd, 0xab, 0x00, 0x10, 0x00, 0x00, 0x00],
                4,
                true
            ))
        );

        // 0xC6 / 0xC7 (MOV r/m, imm), including 16-bit addressing, 0x67, and REX.W + 0x66.
        expect_eq!(3u8, unwrap_ok!(mmio_insn_len(&[0xc6, 0x00, 0x01], 4, true)));
        expect_eq!(6u8, unwrap_ok!(mmio_insn_len(&[0xc7, 0x00, 0x01, 0x00, 0x00, 0x00], 4, true)));
        expect_eq!(4u8, unwrap_ok!(mmio_insn_len(&[0xc7, 0x00, 0x01, 0x00], 2, false)));
        // 16-bit addressing: mod=00 rm=110 (disp16), mod=01 (disp8), mod=10 (disp16).
        expect_eq!(6u8, unwrap_ok!(mmio_insn_len(&[0xc7, 0x06, 0x34, 0x12, 0x01, 0x00], 2, false)));
        expect_eq!(5u8, unwrap_ok!(mmio_insn_len(&[0xc7, 0x40, 0x10, 0x01, 0x00], 2, false)));
        expect_eq!(6u8, unwrap_ok!(mmio_insn_len(&[0xc7, 0x80, 0x34, 0x12, 0x01, 0x00], 2, false)));
        // 0x67 address-size override: 16-bit default -> 32-bit SIB+disp32; 32-bit -> disp16.
        expect_eq!(
            10u8,
            unwrap_ok!(mmio_insn_len(
                &[0x67, 0xc7, 0x04, 0x25, 0x00, 0x30, 0x00, 0x00, 0x01, 0x00],
                2,
                false
            ))
        );
        expect_eq!(
            9u8,
            unwrap_ok!(mmio_insn_len(
                &[0x67, 0xc7, 0x06, 0x34, 0x12, 0x01, 0x00, 0x00, 0x00],
                4,
                false
            ))
        );
        // 0x66 + REX.W: REX.W overrides 0x66 so immediate remains 4 bytes (total 8).
        expect_eq!(
            8u8,
            unwrap_ok!(mmio_insn_len(&[0x66, 0x48, 0xc7, 0x00, 0x01, 0x00, 0x00, 0x00], 4, true))
        );
        expect_eq!(
            7u8,
            unwrap_ok!(mmio_insn_len(&[0x66, 0x44, 0xc7, 0x40, 0xff, 0x00, 0x01], 4, true))
        );

        // 0x0F B6 / 0x0F B7 (MOVZX).
        expect_eq!(3u8, unwrap_ok!(mmio_insn_len(&[0x0f, 0xb6, 0x08], 4, true)));
        expect_eq!(4u8, unwrap_ok!(mmio_insn_len(&[0x44, 0x0f, 0xb6, 0x10], 4, true)));
        expect_eq!(
            7u8,
            unwrap_ok!(mmio_insn_len(&[0x0f, 0xb6, 0x98, 0x00, 0x00, 0x00, 0x01], 4, true))
        );
        expect_eq!(
            9u8,
            unwrap_ok!(mmio_insn_len(
                &[0x66, 0x0f, 0xb6, 0x04, 0x25, 0xef, 0xcd, 0xab, 0x00],
                4,
                true
            ))
        );
        expect_eq!(3u8, unwrap_ok!(mmio_insn_len(&[0x0f, 0xb7, 0x08], 4, true)));
        expect_eq!(4u8, unwrap_ok!(mmio_insn_len(&[0x44, 0x0f, 0xb7, 0x10], 4, true)));
        expect_eq!(
            8u8,
            unwrap_ok!(mmio_insn_len(&[0x0f, 0xb7, 0x04, 0x25, 0xef, 0xcd, 0xab, 0x00], 4, true))
        );

        // 0xF6 (Group 3 byte: /0 and /1 take imm8; /2..=/7 take no immediate).
        expect_eq!(3u8, unwrap_ok!(mmio_insn_len(&[0xf6, 0x00, 0x01], 4, true)));
        expect_eq!(4u8, unwrap_ok!(mmio_insn_len(&[0xf6, 0x43, 0xff, 0x10], 4, true)));
        expect_eq!(
            7u8,
            unwrap_ok!(mmio_insn_len(&[0xf6, 0x83, 0x00, 0x00, 0x00, 0xff, 0x10], 4, true))
        );
        expect_eq!(5u8, unwrap_ok!(mmio_insn_len(&[0xf6, 0x44, 0x08, 0x04, 0x11], 4, true)));
        expect_eq!(
            8u8,
            unwrap_ok!(mmio_insn_len(&[0xf6, 0x04, 0x25, 0xef, 0xcd, 0xab, 0x00, 0x11], 4, true))
        );
        for reg in 2u8..=7 {
            let modrm = reg << 3; // mod=00, rm=000 (%rax)
            expect_eq!(2u8, unwrap_ok!(mmio_insn_len(&[0xf6, modrm], 4, true)));
        }
    }

    /// Verifies `mmio_insn_len` rejects empty, truncated, overlong, reg-to-reg, and unknown ops.
    #[test]
    fn mmio_insn_len_errors() {
        // Empty or truncated buffers -> IO_DATA_INTEGRITY.
        expect_err!(mmio_insn_len(&[], 4, true), Status::IO_DATA_INTEGRITY);
        expect_err!(mmio_insn_len(&[0x66], 4, true), Status::IO_DATA_INTEGRITY);
        expect_err!(mmio_insn_len(&[0x48], 4, true), Status::IO_DATA_INTEGRITY);
        expect_err!(mmio_insn_len(&[0x0f], 4, true), Status::IO_DATA_INTEGRITY);
        expect_err!(mmio_insn_len(&[0x0f, 0xb6], 4, true), Status::IO_DATA_INTEGRITY);
        expect_err!(mmio_insn_len(&[0x89], 4, true), Status::IO_DATA_INTEGRITY);
        // Truncated SIB / disp8 / disp16 / disp32 / imm8 / imm16 / imm32.
        expect_err!(mmio_insn_len(&[0x89, 0x04], 4, true), Status::IO_DATA_INTEGRITY);
        expect_err!(mmio_insn_len(&[0x89, 0x40], 4, true), Status::IO_DATA_INTEGRITY);
        expect_err!(mmio_insn_len(&[0x89, 0x05, 0x12, 0x34], 4, true), Status::IO_DATA_INTEGRITY);
        expect_err!(
            mmio_insn_len(&[0xc7, 0x06, 0x34, 0x12, 0x01], 2, false),
            Status::IO_DATA_INTEGRITY
        );
        expect_err!(mmio_insn_len(&[0xf6, 0x00], 4, true), Status::IO_DATA_INTEGRITY);
        expect_err!(mmio_insn_len(&[0xc6, 0x00], 4, true), Status::IO_DATA_INTEGRITY);
        expect_err!(mmio_insn_len(&[0x81, 0x08, 0x01, 0x00], 4, true), Status::IO_DATA_INTEGRITY);
        expect_err!(
            mmio_insn_len(
                &[0x48, 0xc7, 0x04, 0x25, 0x00, 0x30, 0x00, 0x00, 0x00, 0x00, 0x00],
                4,
                true
            ),
            Status::IO_DATA_INTEGRITY
        );
        // 16-byte instruction exceeding the architectural 15-byte x86 limit -> IO_DATA_INTEGRITY.
        let overlong: [u8; 16] = [
            0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x89, 0x05, 0x00, 0x00,
            0x00, 0x00,
        ];
        expect_err!(mmio_insn_len(&overlong, 4, true), Status::IO_DATA_INTEGRITY);

        // Register-to-register (`ModRM.mod == 0b11`) across opcodes -> NOT_SUPPORTED.
        expect_err!(mmio_insn_len(&[0x89, 0xc3], 4, true), Status::NOT_SUPPORTED);
        expect_err!(
            mmio_insn_len(&[0x81, 0xc8, 0x01, 0x00, 0x00, 0x00], 4, true),
            Status::NOT_SUPPORTED
        );
        expect_err!(
            mmio_insn_len(&[0xc7, 0xc0, 0x01, 0x00, 0x00, 0x00], 4, true),
            Status::NOT_SUPPORTED
        );
        expect_err!(mmio_insn_len(&[0x0f, 0xb6, 0xc0], 4, true), Status::NOT_SUPPORTED);
        expect_err!(mmio_insn_len(&[0xf6, 0xc0, 0x01], 4, true), Status::NOT_SUPPORTED);

        // Unsupported opcodes, non-64-bit REX byte, and invalid `default_operand_size`.
        expect_err!(mmio_insn_len(&[0x90], 4, true), Status::NOT_SUPPORTED);
        expect_err!(mmio_insn_len(&[0x0f, 0x01, 0x00], 4, true), Status::NOT_SUPPORTED);
        expect_err!(mmio_insn_len(&[0x48, 0x89, 0x08], 4, false), Status::NOT_SUPPORTED);
        expect_err!(mmio_insn_len(&[0x89, 0x08], 0, true), Status::NOT_SUPPORTED);
        expect_err!(mmio_insn_len(&[0x89, 0x08], 1, true), Status::NOT_SUPPORTED);
        expect_err!(mmio_insn_len(&[0x89, 0x08], 3, true), Status::NOT_SUPPORTED);
        expect_err!(mmio_insn_len(&[0x89, 0x08], 8, true), Status::NOT_SUPPORTED);
    }

    /// Verifies AMD CPUID masking for leaves 0x0, 0x7, 0xD, 0x8000_0000, and AMD extended leaves.
    #[test]
    fn amd_cpuid_masking() {
        // Leaf 0x0 (`Base`): clamp low-32 EAX to `MAX_SUPPORTED_CPUID` and zero upper 32 bits.
        let mut regs_base_hi = CpuidRegs { rax: 0x1_ffff_ffff, rbx: 1, rcx: 2, rdx: 3 };
        mask_amd_cpuid(X86CpuidLeafNum::Base as u32, 0, GUEST_XCR0_MASK, None, &mut regs_base_hi);
        expect_eq!(regs_base_hi.rax, u64::from(MAX_SUPPORTED_CPUID));

        let mut regs_base_lo = CpuidRegs { rax: 0x1_0000_000d, rbx: 1, rcx: 2, rdx: 3 };
        mask_amd_cpuid(X86CpuidLeafNum::Base as u32, 0, GUEST_XCR0_MASK, None, &mut regs_base_lo);
        expect_eq!(regs_base_lo.rax, 0xdu64);

        // Leaf 0x7 subleaf 0: clamps EAX to 0 and clears PQM/PQE, PKU/OSPKE/CET_SS, CET_IBT.
        let mut regs = CpuidRegs {
            rax: 2,
            rbx: u64::from(u32::MAX),
            rcx: u64::from(u32::MAX),
            rdx: u64::from(u32::MAX),
        };
        mask_amd_cpuid(
            X86CpuidLeafNum::ExtendedFeatureFlags as u32,
            0,
            GUEST_XCR0_MASK,
            None,
            &mut regs,
        );
        expect_eq!(regs.rax, 0u64);
        expect_eq!(regs.rbx, u64::from(!AMD_LEAF7_SUBLEAF0_EBX_CLEAR_MASK));
        expect_eq!(regs.rbx & ((1u64 << 12) | (1u64 << 15)), 0u64);
        expect_eq!(regs.rcx, u64::from(!AMD_LEAF7_SUBLEAF0_ECX_CLEAR_MASK));
        expect_eq!(regs.rcx & ((1u64 << X86_FEATURE_PKU.bit) | (1u64 << 4) | (1u64 << 7)), 0u64);
        expect_eq!(regs.rdx, u64::from(!AMD_LEAF7_SUBLEAF0_EDX_CLEAR_MASK));
        expect_eq!(regs.rdx & (1u64 << 20), 0u64);

        // Leaf 0x7 subleaves > 0: zero all registers.
        for subleaf in [1u32, 2u32] {
            let mut regs_sub = CpuidRegs { rax: 1, rbx: 2, rcx: u64::from(u32::MAX), rdx: 4 };
            mask_amd_cpuid(
                X86CpuidLeafNum::ExtendedFeatureFlags as u32,
                subleaf,
                GUEST_XCR0_MASK,
                None,
                &mut regs_sub,
            );
            expect_eq!(regs_sub.rax, 0u64);
            expect_eq!(regs_sub.rbx, 0u64);
            expect_eq!(regs_sub.rcx, 0u64);
            expect_eq!(regs_sub.rdx, 0u64);
        }

        // Leaf 0xD subleaf 0: masks EAX/EDX to `allowed_xcr0 & GUEST_XCR0_MASK` and clamps
        // ECX (and EBX if larger) to `max_xsave_size`, ignoring non-zero upper 32 bits.
        let mut regs_xsave0 = CpuidRegs { rax: 0x2e7, rbx: 0x1_0000_0240, rcx: 2696, rdx: 0x1234 };
        mask_amd_cpuid(X86CpuidLeafNum::XSave as u32, 0, 0x2e7, Some(832), &mut regs_xsave0);
        expect_eq!(regs_xsave0.rax, GUEST_XCR0_MASK);
        expect_eq!(regs_xsave0.rbx, 576u64);
        expect_eq!(regs_xsave0.rcx, 832u64);
        expect_eq!(regs_xsave0.rdx, 0u64);

        let x87_sse = X86_XSAVE_STATE_BIT_X87 | X86_XSAVE_STATE_BIT_SSE;
        let mut regs_xsave0_no_avx = CpuidRegs { rax: 0x2e7, rbx: 832, rcx: 2696, rdx: 0xffff };
        mask_amd_cpuid(
            X86CpuidLeafNum::XSave as u32,
            0,
            x87_sse,
            Some(576),
            &mut regs_xsave0_no_avx,
        );
        expect_eq!(regs_xsave0_no_avx.rax, x87_sse);
        expect_eq!(regs_xsave0_no_avx.rbx, 576u64);
        expect_eq!(regs_xsave0_no_avx.rcx, 576u64);
        expect_eq!(regs_xsave0_no_avx.rdx, 0u64);

        // Leaf 0xD subleaf 1 is preserved when `allowed != 0`; subleaves 0 and 1 are zeroed when
        // `allowed == 0`.
        let mut regs_xsave1 = CpuidRegs { rax: 0xf, rbx: 576, rcx: 0, rdx: 0 };
        mask_amd_cpuid(X86CpuidLeafNum::XSave as u32, 1, x87_sse, None, &mut regs_xsave1);
        expect_eq!(regs_xsave1.rax, 0xfu64);
        for subleaf in [0u32, 1u32] {
            let mut regs_zero = CpuidRegs { rax: 0x7, rbx: 576, rcx: 832, rdx: 1 };
            mask_amd_cpuid(X86CpuidLeafNum::XSave as u32, subleaf, 0, None, &mut regs_zero);
            expect_eq!(regs_zero.rax, 0u64);
            expect_eq!(regs_zero.rbx, 0u64);
            expect_eq!(regs_zero.rcx, 0u64);
            expect_eq!(regs_zero.rdx, 0u64);
        }

        // Leaf 0xD subleaves >= 2: AVX (2) preserved when enabled, zeroed when absent or > 63.
        let mut regs_avx = CpuidRegs { rax: 256, rbx: 576, rcx: 0, rdx: 0 };
        mask_amd_cpuid(X86CpuidLeafNum::XSave as u32, 2, GUEST_XCR0_MASK, None, &mut regs_avx);
        expect_eq!(regs_avx.rax, 256u64);
        expect_eq!(regs_avx.rbx, 576u64);

        mask_amd_cpuid(X86CpuidLeafNum::XSave as u32, 2, x87_sse, None, &mut regs_avx);
        expect_eq!(regs_avx.rax, 0u64);
        expect_eq!(regs_avx.rbx, 0u64);

        for subleaf in [5u32, 6, 7, 9, 64] {
            let mut regs_ext = CpuidRegs { rax: 64, rbx: 1088, rcx: 1, rdx: 2 };
            mask_amd_cpuid(X86CpuidLeafNum::XSave as u32, subleaf, 0x2e7, None, &mut regs_ext);
            expect_eq!(regs_ext.rax, 0u64);
            expect_eq!(regs_ext.rbx, 0u64);
            expect_eq!(regs_ext.rcx, 0u64);
            expect_eq!(regs_ext.rdx, 0u64);
        }

        // Leaf 0x8000_0000 (`ExtBase`): clamp low-32 EAX to `MAX_SUPPORTED_CPUID_EXT` and zero
        // upper 32 bits even when `regs.rax` has non-zero high bits.
        let mut regs_ext_base = CpuidRegs { rax: 0x1_8000_0028, rbx: 1, rcx: 2, rdx: 3 };
        mask_amd_cpuid(
            X86CpuidLeafNum::ExtBase as u32,
            0,
            GUEST_XCR0_MASK,
            None,
            &mut regs_ext_base,
        );
        expect_eq!(regs_ext_base.rax, u64::from(MAX_SUPPORTED_CPUID_EXT));

        let mut regs_ext_small = CpuidRegs { rax: 0x1_8000_0008, rbx: 1, rcx: 2, rdx: 3 };
        mask_amd_cpuid(
            X86CpuidLeafNum::ExtBase as u32,
            0,
            GUEST_XCR0_MASK,
            None,
            &mut regs_ext_small,
        );
        expect_eq!(regs_ext_small.rax, 0x8000_0008u64);

        // Leaf 0x8000_0001: clears SVM (2), OSVW (9), AMD_TOPO (22), etc.
        let mut regs =
            CpuidRegs { rax: 0x1, rbx: 0x2, rcx: u64::from(u32::MAX), rdx: u64::from(u32::MAX) };
        mask_amd_cpuid(
            X86CpuidLeafNum::ExtModelFeatures as u32,
            0,
            GUEST_XCR0_MASK,
            None,
            &mut regs,
        );
        expect_eq!(regs.rcx, u64::from(!AMD_EXT_ECX_CLEAR_MASK));
        expect_eq!(regs.rdx, u64::from(!AMD_EXT_EDX_CLEAR_MASK));
        expect_eq!(regs.rcx & (1u64 << X86_FEATURE_SVM.bit), 0u64);
        expect_eq!(regs.rcx & (1u64 << 9), 0u64);
        expect_eq!(regs.rcx & (1u64 << X86_FEATURE_AMD_TOPO.bit), 0u64);

        // Leaf 0x8000_0008: clears INVLPGB/RDPRU/speculation bits and zeroes ECX/EDX.
        let mut regs =
            CpuidRegs { rax: 0x3030, rbx: u64::from(u32::MAX), rcx: 0x602f, rdx: 0x1234 };
        mask_amd_cpuid(
            X86CpuidLeafNum::ExtAddressSizes as u32,
            0,
            GUEST_XCR0_MASK,
            None,
            &mut regs,
        );
        expect_eq!(regs.rax, 0x3030u64);
        expect_eq!(regs.rbx, u64::from(!AMD_ADDR_SIZES_EBX_CLEAR_MASK));
        expect_eq!(regs.rbx & (1u64 << X86_FEATURE_INVLPGB.bit), 0u64);
        expect_eq!(regs.rcx, 0u64);
        expect_eq!(regs.rdx, 0u64);

        // Leaf 0x8000_0021: allowlists safe informational EAX bits only and zeroes EBX/ECX/EDX.
        let mut regs =
            CpuidRegs { rax: u64::from(u32::MAX), rbx: 0xdead, rcx: 0xbeef, rdx: 0xcafe };
        mask_amd_cpuid(X86_CPUID_AMD_EXT_FEATURE_ID_2, 0, GUEST_XCR0_MASK, None, &mut regs);
        expect_eq!(regs.rax, u64::from(AMD_EXT_FEATURE_ID_2_EAX_ALLOW_MASK));
        expect_eq!(regs.rax & ((1 << 7) | (1 << 8) | (1 << 13) | (1 << 17)), 0u64);
        expect_eq!(regs.rbx, 0u64);
        expect_eq!(regs.rcx, 0u64);
        expect_eq!(regs.rdx, 0u64);

        for leaf in [
            X86CpuidLeafNum::SvmFeatures as u32,
            X86CpuidLeafNum::AmdTopology as u32,
            X86_CPUID_AMD_ENCRYPTED_MEMORY,
        ] {
            let mut regs = CpuidRegs { rax: 1, rbx: 2, rcx: 3, rdx: 4 };
            mask_amd_cpuid(leaf, 0, GUEST_XCR0_MASK, None, &mut regs);
            expect_eq!(regs.rax, 0u64);
            expect_eq!(regs.rbx, 0u64);
            expect_eq!(regs.rcx, 0u64);
            expect_eq!(regs.rdx, 0u64);
        }
    }

    /// Verifies `IA32_EFER` SVME/NXE handling, `IA32_MISC_ENABLE`, and AMD MSR intercepts.
    #[test]
    fn efer_and_amd_msr_handling() {
        const GP_VEC: u32 = X86_INT_GP_FAULT.0 as u32;
        const INIT_RIP: u64 = 0x2000;
        const NEXT_RIP: u64 = 0x2002;
        const EXPECTED_APIC_BASE: u64 =
            APIC_PHYS_BASE as u64 | IA32_APIC_BASE_XAPIC_ENABLE | IA32_APIC_BASE_X2APIC_ENABLE;

        let mut vmcb_page = PagePtr::<Vmcb>::new();
        assert_ok!(vmcb_page.alloc());
        stack_pin_init!(let local_apic = LocalApicState::init());
        let mut gs = SvmGuestState::default();

        // 1. RDMSR(IA32_EFER) hides SVME and advances RIP.
        vmcb_page.save.cr0 = X86_CR0_PE | X86_CR0_PG | X86_CR0_ET;
        vmcb_page.save.efer =
            X86_EFER_SCE | X86_EFER_LME | X86_EFER_LMA | X86_EFER_NXE | X86_EFER_SVME;
        vmcb_page.save.rip = INIT_RIP;
        vmcb_page.save.rax = u64::MAX;
        vmcb_page.control.next_rip = NEXT_RIP;
        gs.rcx = u64::from(X86_MSR_IA32_EFER);
        gs.rdx = u64::MAX;
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| {
                handle_rdmsr(vmcb, &mut gs, 0, &local_apic);
            });
        }
        expect_eq!(
            gs.edx_eax(vmcb_page.save.rax),
            X86_EFER_SCE | X86_EFER_LME | X86_EFER_LMA | X86_EFER_NXE
        );
        expect_eq!(vmcb_page.save.rip, NEXT_RIP);
        expect_true!(unwrap_ok!(local_apic.pop_next_interrupt()).is_none());

        // 2. Valid WRMSR(IA32_EFER) toggling SCE preserves SVME/LMA without requesting TLB flush;
        //    toggling NXE with `CR0.PG == 1` requests a TLB flush (`Some(true)`).
        vmcb_page.save.rip = INIT_RIP;
        vmcb_page.control.next_rip = NEXT_RIP;
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        let wr_sce = unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| {
                handle_svm_wrmsr(vmcb, X86_MSR_IA32_EFER, X86_EFER_LME | X86_EFER_NXE, &local_apic)
            })
        };
        expect_true!(wr_sce == Some(false));
        let expected_efer = X86_EFER_LME | X86_EFER_LMA | X86_EFER_NXE | X86_EFER_SVME;
        expect_eq!(vmcb_page.save.efer, expected_efer);
        expect_eq!(vmcb_page.save.rip, NEXT_RIP);
        expect_true!(unwrap_ok!(local_apic.pop_next_interrupt()).is_none());

        vmcb_page.save.rip = INIT_RIP;
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        let wr_nxe_off = unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| {
                handle_svm_wrmsr(vmcb, X86_MSR_IA32_EFER, X86_EFER_LME, &local_apic)
            })
        };
        expect_true!(wr_nxe_off == Some(true));
        expect_eq!(vmcb_page.save.efer, X86_EFER_LME | X86_EFER_LMA | X86_EFER_SVME);
        expect_eq!(vmcb_page.save.rip, NEXT_RIP);

        // Restore NXE=1 (flushing again), then verify NXE toggle with `CR0.PG == 0` does not flush.
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        let wr_nxe_on = unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| {
                handle_svm_wrmsr(vmcb, X86_MSR_IA32_EFER, X86_EFER_LME | X86_EFER_NXE, &local_apic)
            })
        };
        expect_true!(wr_nxe_on == Some(true));
        expect_eq!(vmcb_page.save.efer, expected_efer);

        vmcb_page.save.cr0 = X86_CR0_PE | X86_CR0_ET;
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        let wr_nxe_nopg = unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| {
                handle_svm_wrmsr(vmcb, X86_MSR_IA32_EFER, X86_EFER_LME, &local_apic)
            })
        };
        expect_true!(wr_nxe_nopg == Some(false));
        expect_eq!(vmcb_page.save.efer, X86_EFER_LME | X86_EFER_SVME);
        // Restore paged long mode state for subsequent checks.
        vmcb_page.save.cr0 = X86_CR0_PE | X86_CR0_PG | X86_CR0_ET;
        vmcb_page.save.efer = expected_efer;

        // 3. WRMSR(IA32_EFER) setting SVME, reserved bits, or toggling LME with `CR0.PG == 1`
        //    injects `#GP(0)` without advancing RIP or modifying `VMCB.save.efer`.
        for bad_val in
            [X86_EFER_LME | X86_EFER_NXE | X86_EFER_SVME, X86_EFER_LME | (1u64 << 20), X86_EFER_NXE]
        {
            vmcb_page.save.rip = INIT_RIP;
            vmcb_page.control.next_rip = NEXT_RIP;
            // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks on return.
            let res = unsafe {
                with_vmcb(&mut vmcb_page, |vmcb| {
                    handle_svm_wrmsr(vmcb, X86_MSR_IA32_EFER, bad_val, &local_apic)
                })
            };
            expect_true!(res == Some(false));
            expect_eq!(vmcb_page.save.efer, expected_efer);
            expect_eq!(vmcb_page.save.rip, INIT_RIP);
            expect_eq!(unwrap_some!(unwrap_ok!(local_apic.pop_next_interrupt())), GP_VEC);
        }

        // 4. `IA32_MISC_ENABLE` and AMD config MSRs: seed non-zero sentinels before each RDMSR so
        //    zero-return assertions are non-vacuous.
        for (msr, expected) in [
            (X86_MSR_IA32_MISC_ENABLE, 0u64),
            (X86_MSR_AMD_F10_DE_CFG, X86_MSR_AMD_F10_DE_CFG_LFENCE_SERIALIZE),
            (X86_MSR_K7_HWCR, 0u64),
            (X86_MSR_AMD_SYSCFG, 0u64),
            (X86_MSR_AMD_TOP_MEM, 0u64),
            (X86_MSR_AMD_TOP_MEM2, 0u64),
            (X86_MSR_AMD_LS_CFG, 0u64),
            (X86_MSR_AMD_VIRT_SPEC_CTRL, 0u64),
        ] {
            vmcb_page.save.rip = INIT_RIP;
            vmcb_page.control.next_rip = NEXT_RIP;
            vmcb_page.save.rax = u64::MAX;
            gs.rdx = u64::MAX;
            gs.rcx = u64::from(msr);
            // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks on return.
            unsafe {
                with_vmcb(&mut vmcb_page, |vmcb| {
                    handle_rdmsr(vmcb, &mut gs, 0, &local_apic);
                });
            }
            expect_eq!(gs.edx_eax(vmcb_page.save.rax), expected);
            expect_eq!(vmcb_page.save.rip, NEXT_RIP);

            vmcb_page.save.rip = INIT_RIP;
            // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks on return.
            let wr = unsafe {
                with_vmcb(&mut vmcb_page, |vmcb| {
                    handle_svm_wrmsr(vmcb, msr, 0xdead_beef, &local_apic)
                })
            };
            expect_true!(wr == Some(false));
            expect_eq!(vmcb_page.save.rip, NEXT_RIP);
            expect_true!(unwrap_ok!(local_apic.pop_next_interrupt()).is_none());
        }

        // 5. SVM-private MSRs (`VM_CR`, `VM_HSAVE_PA`) inject `#GP(0)` on both RDMSR and WRMSR.
        for msr in [X86_MSR_AMD_VM_CR, X86_MSR_AMD_VM_HSAVE_PA] {
            vmcb_page.save.rip = INIT_RIP;
            vmcb_page.control.next_rip = NEXT_RIP;
            gs.rcx = u64::from(msr);
            // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks on return.
            unsafe {
                with_vmcb(&mut vmcb_page, |vmcb| {
                    handle_rdmsr(vmcb, &mut gs, 0, &local_apic);
                });
            }
            expect_eq!(vmcb_page.save.rip, INIT_RIP);
            expect_eq!(unwrap_some!(unwrap_ok!(local_apic.pop_next_interrupt())), GP_VEC);

            // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks on return.
            let wr = unsafe {
                with_vmcb(&mut vmcb_page, |vmcb| handle_svm_wrmsr(vmcb, msr, 0, &local_apic))
            };
            expect_true!(wr == Some(false));
            expect_eq!(vmcb_page.save.rip, INIT_RIP);
            expect_eq!(unwrap_some!(unwrap_ok!(local_apic.pop_next_interrupt())), GP_VEC);
        }

        // 6. Unhandled MSRs delegate (`None`) from `handle_svm_wrmsr` to `handle_common_wrmsr`.
        vmcb_page.save.rip = INIT_RIP;
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        let delegated = unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| {
                handle_svm_wrmsr(vmcb, X86_MSR_IA32_APIC_BASE, EXPECTED_APIC_BASE, &local_apic)
            })
        };
        expect_true!(delegated.is_none());
        expect_eq!(vmcb_page.save.rip, INIT_RIP);
        expect_true!(unwrap_ok!(local_apic.pop_next_interrupt()).is_none());

        // 7. RDMSR(IA32_APIC_BASE) uses 0-based `apic_id`: BSP bit set for 0 and clear for 1.
        for (apic_id, expected) in
            [(0u16, EXPECTED_APIC_BASE | IA32_APIC_BASE_BSP), (1u16, EXPECTED_APIC_BASE)]
        {
            vmcb_page.save.rip = INIT_RIP;
            vmcb_page.control.next_rip = NEXT_RIP;
            vmcb_page.save.rax = u64::MAX;
            gs.rdx = u64::MAX;
            gs.rcx = u64::from(X86_MSR_IA32_APIC_BASE);
            // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks on return.
            unsafe {
                with_vmcb(&mut vmcb_page, |vmcb| {
                    handle_rdmsr(vmcb, &mut gs, apic_id, &local_apic);
                });
            }
            expect_eq!(gs.edx_eax(vmcb_page.save.rax), expected);
            expect_eq!(vmcb_page.save.rip, NEXT_RIP);
            expect_true!(unwrap_ok!(local_apic.pop_next_interrupt()).is_none());
        }

        // 8. x2APIC RDMSR (`0x803` VERSION) writes the value into `EAX` and zeroes `RDX`.
        vmcb_page.save.rip = INIT_RIP;
        vmcb_page.control.next_rip = NEXT_RIP;
        vmcb_page.save.rax = u64::MAX;
        gs.rdx = u64::MAX;
        gs.rcx = 0x803;
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| {
                handle_rdmsr(vmcb, &mut gs, 0, &local_apic);
            });
        }
        expect_eq!(vmcb_page.save.rax, 0x6_0015u64);
        expect_eq!(gs.rdx, 0u64);
        expect_eq!(vmcb_page.save.rip, NEXT_RIP);
        expect_true!(unwrap_ok!(local_apic.pop_next_interrupt()).is_none());
    }

    /// Verifies `handle_cr0_write` validation, 32-bit truncation, LMA transitions, and flushes.
    #[test]
    fn cr0_write_handling() {
        const GP_VEC: u32 = X86_INT_GP_FAULT.0 as u32;
        const INIT_RIP: u64 = 0x3000;
        const NEXT_RIP: u64 = 0x3003;
        const MOV_CR_FROM_RAX: u64 = 1u64 << 63;

        let mut vmcb_page = PagePtr::<Vmcb>::new();
        assert_ok!(vmcb_page.alloc());
        stack_pin_init!(let local_apic = LocalApicState::init());
        let gs = SvmGuestState::default();

        // 1. Valid CR0 write strips CD/NW and reserved MBZ bits, forces ET=1, preserves PG.
        vmcb_page.save.cpl = 0;
        vmcb_page.save.cs.attrib = SEG_ATTRIB_L;
        vmcb_page.save.cr0 = X86_CR0_PE | X86_CR0_PG | X86_CR0_ET;
        vmcb_page.save.cr4 = X86_CR4_PAE | X86_CR4_OSFXSR;
        vmcb_page.save.efer = X86_EFER_LME | X86_EFER_LMA | X86_EFER_SVME;
        vmcb_page.save.rax = X86_CR0_PE
            | X86_CR0_PG
            | X86_CR0_NE
            | X86_CR0_WP
            | CR0_AM
            | X86_CR0_CD
            | X86_CR0_NW
            | (1u64 << 6)
            | (1u64 << 17)
            | (1u64 << 20);
        vmcb_page.save.rip = INIT_RIP;
        vmcb_page.control.next_rip = NEXT_RIP;
        vmcb_page.control.exit_info_1 = MOV_CR_FROM_RAX;
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        let flush = unwrap_ok!(unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| handle_cr0_write(vmcb, &gs, &local_apic))
        });
        expect_false!(flush);
        expect_eq!(
            vmcb_page.save.cr0,
            X86_CR0_PE | X86_CR0_PG | X86_CR0_NE | X86_CR0_ET | X86_CR0_WP | CR0_AM
        );
        expect_eq!(vmcb_page.save.rip, NEXT_RIP);
        expect_true!(unwrap_ok!(local_apic.pop_next_interrupt()).is_none());

        // 2. Clearing CR0.PG in 64-bit mode (`EFER.LMA && CS.L`) or with `CR4.PCIDE == 1` faults.
        vmcb_page.save.cs.attrib = SEG_ATTRIB_L;
        vmcb_page.save.rax = X86_CR0_PE | X86_CR0_ET;
        vmcb_page.save.rip = INIT_RIP;
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        let flush_lm64 = unwrap_ok!(unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| handle_cr0_write(vmcb, &gs, &local_apic))
        });
        expect_false!(flush_lm64);
        expect_eq!(vmcb_page.save.rip, INIT_RIP);
        expect_eq!(vmcb_page.save.efer, X86_EFER_LME | X86_EFER_LMA | X86_EFER_SVME);
        expect_eq!(unwrap_some!(unwrap_ok!(local_apic.pop_next_interrupt())), GP_VEC);

        vmcb_page.save.cs.attrib = 0;
        vmcb_page.save.cr4 = X86_CR4_PAE | X86_CR4_PCIDE;
        vmcb_page.save.rax = X86_CR0_PE | X86_CR0_ET;
        vmcb_page.save.rip = INIT_RIP;
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        let flush_pcide = unwrap_ok!(unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| handle_cr0_write(vmcb, &gs, &local_apic))
        });
        expect_false!(flush_pcide);
        expect_eq!(vmcb_page.save.rip, INIT_RIP);
        expect_eq!(unwrap_some!(unwrap_ok!(local_apic.pop_next_interrupt())), GP_VEC);

        // 3. Clearing CR0.PG in compatibility mode (`CS.L == 0`) clears `EFER.LMA` and flushes;
        //    non-zero upper 32 bits of source GPR are truncated outside 64-bit mode.
        vmcb_page.save.cs.attrib = 0;
        vmcb_page.save.cr4 = X86_CR4_PAE | X86_CR4_OSFXSR;
        vmcb_page.save.rax = (0xdead_beefu64 << 32) | X86_CR0_PE | X86_CR0_ET;
        vmcb_page.save.rip = INIT_RIP;
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        let flush_clear_pg = unwrap_ok!(unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| handle_cr0_write(vmcb, &gs, &local_apic))
        });
        expect_true!(flush_clear_pg);
        expect_eq!(vmcb_page.save.efer, X86_EFER_LME | X86_EFER_SVME);
        expect_eq!(vmcb_page.save.rip, NEXT_RIP);
        expect_true!(unwrap_ok!(local_apic.pop_next_interrupt()).is_none());

        // 4. Enabling CR0.PG (0 -> 1) with `EFER.LME == 1`: rejects `CR4.PAE == 0` with `#GP(0)`
        //    and sets `EFER.LMA` + requests a TLB flush when `CR4.PAE == 1`.
        vmcb_page.save.cr0 = X86_CR0_PE | X86_CR0_ET;
        vmcb_page.save.efer = X86_EFER_LME | X86_EFER_SVME;
        vmcb_page.save.cr4 = X86_CR4_OSFXSR;
        vmcb_page.save.rax = X86_CR0_PE | X86_CR0_PG | X86_CR0_ET;
        vmcb_page.save.rip = INIT_RIP;
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        let flush_no_pae = unwrap_ok!(unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| handle_cr0_write(vmcb, &gs, &local_apic))
        });
        expect_false!(flush_no_pae);
        expect_eq!(vmcb_page.save.rip, INIT_RIP);
        expect_eq!(vmcb_page.save.efer, X86_EFER_LME | X86_EFER_SVME);
        expect_eq!(unwrap_some!(unwrap_ok!(local_apic.pop_next_interrupt())), GP_VEC);

        vmcb_page.save.cr4 = X86_CR4_PAE | X86_CR4_OSFXSR;
        vmcb_page.save.rip = INIT_RIP;
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        let flush_set_pg = unwrap_ok!(unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| handle_cr0_write(vmcb, &gs, &local_apic))
        });
        expect_true!(flush_set_pg);
        expect_eq!(vmcb_page.save.efer, X86_EFER_LME | X86_EFER_LMA | X86_EFER_SVME);
        expect_eq!(vmcb_page.save.rip, NEXT_RIP);

        // 5. Invalid CR0 writes in 64-bit mode (CD=0 NW=1; PG=1 PE=0; upper 32 bits set) fault.
        vmcb_page.save.cs.attrib = SEG_ATTRIB_L;
        for bad_cr0 in [
            X86_CR0_PE | X86_CR0_PG | X86_CR0_NW,
            X86_CR0_PG | X86_CR0_ET,
            (1u64 << 32) | X86_CR0_PE | X86_CR0_PG,
        ] {
            vmcb_page.save.rax = bad_cr0;
            vmcb_page.save.rip = INIT_RIP;
            // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks on return.
            let flush = unwrap_ok!(unsafe {
                with_vmcb(&mut vmcb_page, |vmcb| handle_cr0_write(vmcb, &gs, &local_apic))
            });
            expect_false!(flush);
            expect_eq!(vmcb_page.save.rip, INIT_RIP);
            expect_eq!(unwrap_some!(unwrap_ok!(local_apic.pop_next_interrupt())), GP_VEC);
        }

        // 6. CPL != 0 injects `#GP(0)` for both MOV CR0 and non-MOV CR0 (`!is_mov_cr()`).
        for exit_info_1 in [MOV_CR_FROM_RAX, 0u64] {
            vmcb_page.save.cpl = 3;
            vmcb_page.save.rax = X86_CR0_PE | X86_CR0_PG | X86_CR0_ET;
            vmcb_page.save.rip = INIT_RIP;
            vmcb_page.control.exit_info_1 = exit_info_1;
            // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks on return.
            let flush = unwrap_ok!(unsafe {
                with_vmcb(&mut vmcb_page, |vmcb| handle_cr0_write(vmcb, &gs, &local_apic))
            });
            expect_false!(flush);
            expect_eq!(vmcb_page.save.rip, INIT_RIP);
            expect_eq!(unwrap_some!(unwrap_ok!(local_apic.pop_next_interrupt())), GP_VEC);
        }

        // 7. Non-MOV CR0 (`!is_mov_cr()`) at CPL 0: 2-byte `CLTS` clears `CR0.TS` and advances RIP,
        //    whereas >= 3-byte `LMSW` returns `NOT_SUPPORTED` without altering `CR0.TS`.
        vmcb_page.save.cpl = 0;
        vmcb_page.save.cr0 = X86_CR0_PE | X86_CR0_PG | X86_CR0_ET | X86_CR0_TS;
        vmcb_page.save.rip = INIT_RIP;
        vmcb_page.control.next_rip = INIT_RIP + 2;
        vmcb_page.control.exit_info_1 = 0;
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        let flush_clts = unwrap_ok!(unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| handle_cr0_write(vmcb, &gs, &local_apic))
        });
        expect_false!(flush_clts);
        expect_eq!(vmcb_page.save.cr0, X86_CR0_PE | X86_CR0_PG | X86_CR0_ET);
        expect_eq!(vmcb_page.save.rip, INIT_RIP + 2);
        expect_true!(unwrap_ok!(local_apic.pop_next_interrupt()).is_none());

        vmcb_page.save.cr0 = X86_CR0_PE | X86_CR0_PG | X86_CR0_ET | X86_CR0_TS;
        vmcb_page.save.rip = INIT_RIP;
        vmcb_page.control.next_rip = INIT_RIP + 3;
        vmcb_page.control.exit_info_1 = 0;
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        expect_err!(
            unsafe { with_vmcb(&mut vmcb_page, |vmcb| handle_cr0_write(vmcb, &gs, &local_apic)) },
            Status::NOT_SUPPORTED
        );
        expect_eq!(vmcb_page.save.cr0, X86_CR0_PE | X86_CR0_PG | X86_CR0_ET | X86_CR0_TS);
        expect_eq!(vmcb_page.save.rip, INIT_RIP);
        expect_true!(exit_code_name(ExitCode::CR0_WRITE) == "CR0_WRITE");
    }

    /// Verifies `handle_cr4_write` validation, 32-bit truncation, PCIDE checks, and flushes.
    #[test]
    fn cr4_write_handling() {
        const GP_VEC: u32 = X86_INT_GP_FAULT.0 as u32;
        const INIT_RIP: u64 = 0x3000;
        const NEXT_RIP: u64 = 0x3003;
        const MOV_CR_FROM_RAX: u64 = 1u64 << 63;

        let mut vmcb_page = PagePtr::<Vmcb>::new();
        assert_ok!(vmcb_page.alloc());
        stack_pin_init!(let local_apic = LocalApicState::init());
        let gs = SvmGuestState::default();

        // 1. Toggling OSFXSR succeeds without flush; toggling PGE requests a TLB flush.
        vmcb_page.save.cpl = 0;
        vmcb_page.save.cs.attrib = SEG_ATTRIB_L;
        vmcb_page.save.efer = X86_EFER_LME | X86_EFER_LMA | X86_EFER_SVME;
        vmcb_page.save.cr4 = X86_CR4_PAE | X86_CR4_OSFXSR;
        vmcb_page.save.cr3 = 0x1000;
        vmcb_page.save.rax = X86_CR4_PAE;
        vmcb_page.save.rip = INIT_RIP;
        vmcb_page.control.next_rip = NEXT_RIP;
        vmcb_page.control.exit_info_1 = MOV_CR_FROM_RAX;
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        let flush_os = unwrap_ok!(unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| handle_cr4_write(vmcb, &gs, &local_apic))
        });
        expect_false!(flush_os);
        expect_eq!(vmcb_page.save.cr4, X86_CR4_PAE);
        expect_eq!(vmcb_page.save.rip, NEXT_RIP);

        vmcb_page.save.rax = X86_CR4_PAE | X86_CR4_PGE;
        vmcb_page.save.rip = INIT_RIP;
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        let flush_pge = unwrap_ok!(unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| handle_cr4_write(vmcb, &gs, &local_apic))
        });
        expect_true!(flush_pge);
        expect_eq!(vmcb_page.save.cr4, X86_CR4_PAE | X86_CR4_PGE);

        // 2. Outside 64-bit mode (`CS.L == 0`), non-zero upper 32 bits of source GPR are truncated;
        //    in 64-bit mode, upper 32 bits inject `#GP(0)`.
        vmcb_page.save.cs.attrib = 0;
        vmcb_page.save.rax = (0xfeed_faceu64 << 32) | X86_CR4_PAE | X86_CR4_PGE;
        vmcb_page.save.rip = INIT_RIP;
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        let flush_compat = unwrap_ok!(unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| handle_cr4_write(vmcb, &gs, &local_apic))
        });
        expect_false!(flush_compat);
        expect_eq!(vmcb_page.save.cr4, X86_CR4_PAE | X86_CR4_PGE);
        expect_eq!(vmcb_page.save.rip, NEXT_RIP);

        vmcb_page.save.cs.attrib = SEG_ATTRIB_L;
        for bad_cr4 in [
            (1u64 << 32) | X86_CR4_PAE,
            X86_CR4_PAE | X86_CR4_VMXE,
            X86_CR4_PAE | X86_CR4_PKE,
            X86_CR4_OSFXSR,
        ] {
            vmcb_page.save.rax = bad_cr4;
            vmcb_page.save.rip = INIT_RIP;
            // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks on return.
            let flush = unwrap_ok!(unsafe {
                with_vmcb(&mut vmcb_page, |vmcb| handle_cr4_write(vmcb, &gs, &local_apic))
            });
            expect_false!(flush);
            expect_eq!(vmcb_page.save.rip, INIT_RIP);
            expect_eq!(unwrap_some!(unwrap_ok!(local_apic.pop_next_interrupt())), GP_VEC);
        }

        // 3. CPL != 0 faults for MOV CR4 and non-MOV CR4; `!is_mov_cr()` at CPL 0 -> NOT_SUPPORTED.
        for exit_info_1 in [MOV_CR_FROM_RAX, 0u64] {
            vmcb_page.save.cpl = 3;
            vmcb_page.save.rax = X86_CR4_PAE;
            vmcb_page.save.rip = INIT_RIP;
            vmcb_page.control.exit_info_1 = exit_info_1;
            // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks on return.
            let flush = unwrap_ok!(unsafe {
                with_vmcb(&mut vmcb_page, |vmcb| handle_cr4_write(vmcb, &gs, &local_apic))
            });
            expect_false!(flush);
            expect_eq!(vmcb_page.save.rip, INIT_RIP);
            expect_eq!(unwrap_some!(unwrap_ok!(local_apic.pop_next_interrupt())), GP_VEC);
        }
        vmcb_page.save.cpl = 0;
        vmcb_page.control.exit_info_1 = 0;
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        expect_err!(
            unsafe { with_vmcb(&mut vmcb_page, |vmcb| handle_cr4_write(vmcb, &gs, &local_apic)) },
            Status::NOT_SUPPORTED
        );

        // 4. `CR4.PCIDE`: rejected when `!in_long_mode` (`EFER.LMA == 0`) or `CR3[11:0] != 0`;
        //    when host supports PCID, enabling with `CR3[11:0] == 0` succeeds and flushes.
        vmcb_page.control.exit_info_1 = MOV_CR_FROM_RAX;
        vmcb_page.save.efer = X86_EFER_SVME;
        vmcb_page.save.cr4 = X86_CR4_PAE;
        vmcb_page.save.cr3 = 0x1000;
        vmcb_page.save.rax = X86_CR4_PAE | X86_CR4_PCIDE;
        vmcb_page.save.rip = INIT_RIP;
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        let flush_non_lm = unwrap_ok!(unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| handle_cr4_write(vmcb, &gs, &local_apic))
        });
        expect_false!(flush_non_lm);
        expect_eq!(vmcb_page.save.rip, INIT_RIP);
        expect_eq!(unwrap_some!(unwrap_ok!(local_apic.pop_next_interrupt())), GP_VEC);

        vmcb_page.save.efer = X86_EFER_LME | X86_EFER_LMA | X86_EFER_SVME;
        vmcb_page.save.cr3 = 0x1001;
        vmcb_page.save.rip = INIT_RIP;
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        let flush_bad_cr3 = unwrap_ok!(unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| handle_cr4_write(vmcb, &gs, &local_apic))
        });
        expect_false!(flush_bad_cr3);
        expect_eq!(vmcb_page.save.rip, INIT_RIP);
        expect_eq!(unwrap_some!(unwrap_ok!(local_apic.pop_next_interrupt())), GP_VEC);

        if x86_feature_test(X86_FEATURE_PCID) {
            vmcb_page.save.cr4 = X86_CR4_PAE;
            vmcb_page.save.cr3 = 0x1000;
            vmcb_page.save.rax = X86_CR4_PAE | X86_CR4_PCIDE;
            vmcb_page.save.rip = INIT_RIP;
            // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks on return.
            let flush_on = unwrap_ok!(unsafe {
                with_vmcb(&mut vmcb_page, |vmcb| handle_cr4_write(vmcb, &gs, &local_apic))
            });
            expect_true!(flush_on);
            expect_eq!(vmcb_page.save.cr4, X86_CR4_PAE | X86_CR4_PCIDE);

            vmcb_page.save.cr3 = 0x1005;
            vmcb_page.save.rax = X86_CR4_PAE | X86_CR4_PCIDE | X86_CR4_OSFXSR;
            vmcb_page.save.rip = INIT_RIP;
            // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks on return.
            let flush_keep = unwrap_ok!(unsafe {
                with_vmcb(&mut vmcb_page, |vmcb| handle_cr4_write(vmcb, &gs, &local_apic))
            });
            expect_false!(flush_keep);
            expect_eq!(vmcb_page.save.cr4, X86_CR4_PAE | X86_CR4_PCIDE | X86_CR4_OSFXSR);
        }
    }

    /// Verifies `#UD`/`INVD` intercepts and `handle_xsetbv` leaving hardware `XCR0` unchanged.
    #[test]
    fn ud_intercept_and_xsetbv_handling() {
        const GP_VEC: u32 = X86_INT_GP_FAULT.0 as u32;
        const UD_VEC: u32 = X86_INT_INVALID_OP.0 as u32;
        const INIT_RIP: u64 = 0x5000;
        const NEXT_RIP: u64 = 0x5003;

        stack_pin_init!(let local_apic = LocalApicState::init());

        // 1. Intercepted SVM opcodes and unadvertised MONITOR/MWAIT/RDPRU/INVLPGB/TLBSYNC inject
        //    `#UD`.
        for exit_code in [
            ExitCode::INVLPGA,
            ExitCode::VMRUN,
            ExitCode::VMLOAD,
            ExitCode::VMSAVE,
            ExitCode::STGI,
            ExitCode::CLGI,
            ExitCode::SKINIT,
            ExitCode::MONITOR,
            ExitCode::MWAIT,
            ExitCode::RDPRU,
            ExitCode::INVLPGB,
            ExitCode::INVLPGB_ILLEGAL,
            ExitCode::TLBSYNC,
        ] {
            assert_ok!(handle_unhandled_or_ud_exit(exit_code, &local_apic));
            expect_eq!(unwrap_some!(unwrap_ok!(local_apic.pop_next_interrupt())), UD_VEC);
        }

        // 2. Unhandled/rejected exit codes (`INVD`, `RSM`) return `NOT_SUPPORTED`.
        for exit_code in [ExitCode::INVD, ExitCode::RSM] {
            expect_err!(handle_unhandled_or_ud_exit(exit_code, &local_apic), Status::NOT_SUPPORTED);
            expect_true!(unwrap_ok!(local_apic.pop_next_interrupt()).is_none());
        }

        // 3. `handle_xsetbv` checks CPL, rejects bits outside `host_xcr0 & GUEST_XCR0_MASK`, and
        //    updates `guest_state.xcr0` without touching live hardware `XCR0`.
        let mut vmcb_page = PagePtr::<Vmcb>::new();
        assert_ok!(vmcb_page.alloc());
        let mut gs = SvmGuestState::default();

        vmcb_page.save.cpl = 3;
        vmcb_page.save.cr4 = X86_CR4_OSXSAVE;
        vmcb_page.save.rax = X86_XSAVE_STATE_BIT_X87;
        vmcb_page.save.rip = INIT_RIP;
        vmcb_page.control.next_rip = NEXT_RIP;
        gs.rcx = 0;
        gs.rdx = 0;
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        assert_ok!(unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| {
                handle_xsetbv(vmcb, &mut gs, X86_XSAVE_STATE_BIT_X87, &local_apic)
            })
        });
        expect_eq!(vmcb_page.save.rip, INIT_RIP);
        expect_eq!(unwrap_some!(unwrap_ok!(local_apic.pop_next_interrupt())), GP_VEC);

        if xsave_supported() {
            let host_mask = X86_XSAVE_STATE_BIT_X87 | X86_XSAVE_STATE_BIT_SSE;
            gs.xcr0 = host_mask;

            // Requesting SSE when `host_xcr0` only permits x87 must inject `#GP(0)`.
            vmcb_page.save.cpl = 0;
            vmcb_page.save.cr4 = X86_CR4_OSXSAVE;
            vmcb_page.save.rax = host_mask;
            vmcb_page.save.rip = INIT_RIP;
            vmcb_page.control.next_rip = NEXT_RIP;
            gs.rcx = 0;
            gs.rdx = 0;
            // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks on return.
            assert_ok!(unsafe {
                with_vmcb(&mut vmcb_page, |vmcb| {
                    handle_xsetbv(vmcb, &mut gs, X86_XSAVE_STATE_BIT_X87, &local_apic)
                })
            });
            expect_eq!(vmcb_page.save.rip, INIT_RIP);
            expect_eq!(unwrap_some!(unwrap_ok!(local_apic.pop_next_interrupt())), GP_VEC);
            expect_eq!(gs.xcr0, host_mask);

            // Read hardware `XCR0` back-to-back inside `with_vmcb` (interrupts/preemption
            // disabled on the same CPU) so thread migration cannot skew `hw_before` vs `hw_after`.
            // Non-zero upper 32 bits of `RCX` must be ignored per AMD APM Vol. 3 (`XSETBV`).
            vmcb_page.save.cpl = 0;
            vmcb_page.save.cr4 = X86_CR4_OSXSAVE;
            vmcb_page.save.rax = X86_XSAVE_STATE_BIT_X87;
            vmcb_page.save.rip = INIT_RIP;
            vmcb_page.control.next_rip = NEXT_RIP;
            gs.rcx = 0xdead_beef_0000_0000;
            gs.rdx = 0;
            let check_xsetbv = |vmcb: &mut AutoVmcb| {
                // SAFETY: `xsave_supported()` is true, `extended_register_init()` completed on
                // every online CPU before ktests run (setting `CR4.OSXSAVE == 1`), `0` is the
                // valid `XCR0` index, and interrupts/preemption are disabled by `vmcb`.
                let before = unsafe { xgetbv(0) };
                let res = handle_xsetbv(vmcb, &mut gs, host_mask, &local_apic);
                // SAFETY: As above.
                let after = unsafe { xgetbv(0) };
                (res, before, after)
            };
            // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks on return.
            let (cpl0_res, hw_before, hw_after) =
                unsafe { with_vmcb(&mut vmcb_page, check_xsetbv) };
            assert_ok!(cpl0_res);
            expect_eq!(vmcb_page.save.rip, NEXT_RIP);
            expect_true!(unwrap_ok!(local_apic.pop_next_interrupt()).is_none());
            expect_eq!(gs.xcr0, X86_XSAVE_STATE_BIT_X87);
            expect_eq!(hw_after, hw_before);

            // Non-zero `ECX` (unsupported XCR) must fail with `Status::INVALID_ARGS`.
            vmcb_page.save.rip = INIT_RIP;
            gs.rcx = 1;
            // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks on return.
            expect_err!(
                unsafe {
                    with_vmcb(&mut vmcb_page, |vmcb| {
                        handle_xsetbv(vmcb, &mut gs, host_mask, &local_apic)
                    })
                },
                Status::INVALID_ARGS
            );
        }
    }

    /// Verifies `is_dr_intercept_exit` matches `INTERCEPT_DR_LAZY_MASK` bit-for-bit.
    #[test]
    fn dr_intercept_classification() {
        for dr in 0u64..16 {
            let expected_read = (INTERCEPT_DR_LAZY_MASK & (1u32 << dr)) != 0;
            let expected_write = (INTERCEPT_DR_LAZY_MASK & (1u32 << (16 + dr))) != 0;
            expect_eq!(is_dr_intercept_exit(ExitCode(ExitCode::DR0_READ.0 + dr)), expected_read);
            expect_eq!(is_dr_intercept_exit(ExitCode(ExitCode::DR0_WRITE.0 + dr)), expected_write);
        }
        for code in [ExitCode::CR0_WRITE, ExitCode::CR4_WRITE, ExitCode::IRET, ExitCode::INVD] {
            expect_false!(is_dr_intercept_exit(code));
        }
    }

    /// Verifies `handle_iret_exit` and `complete_nmi_iret_step` including sticky `DR6` handling.
    #[test]
    fn nmi_iret_step_completion() {
        const IRET_RIP: u64 = 0x8000;
        const POST_IRET_RIP: u64 = 0x9000;
        const FAULT_ADDR: u64 = 0xdead_beef_0000;
        const PRE_EXISTING_INJ: EventInj = EventInj::interrupt(X86_INT_PLATFORM_BASE.0);

        let mut vmcb_page = PagePtr::<Vmcb>::new();
        assert_ok!(vmcb_page.alloc());

        // 1. `handle_iret_exit` clears `INTERCEPT_MISC1_IRET` and transitions `Masked` ->
        //    `CompletingIret { forced_step: None }`, leaving `Unmasked` unchanged.
        let mut nmi_state = NmiState::Masked;
        vmcb_page.control.intercept_misc1 |= INTERCEPT_MISC1_IRET;
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| {
                handle_iret_exit(vmcb, IRET_RIP, &mut nmi_state);
            });
        }
        expect_eq!(vmcb_page.control.intercept_misc1 & INTERCEPT_MISC1_IRET, 0u32);
        expect_true!(
            nmi_state == NmiState::CompletingIret { iret_rip: IRET_RIP, forced_step: None }
        );

        let mut already_unmasked = NmiState::Unmasked;
        vmcb_page.control.intercept_misc1 |= INTERCEPT_MISC1_IRET;
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| {
                handle_iret_exit(vmcb, IRET_RIP, &mut already_unmasked);
            });
        }
        expect_eq!(vmcb_page.control.intercept_misc1 & INTERCEPT_MISC1_IRET, 0u32);
        expect_true!(already_unmasked == NmiState::Unmasked);

        // 2. Early non-exception exits (`INTR`, `NPF`) at `IRET_RIP` restore `TF` and sticky `DR6`,
        //    clear `NMI_IRET_STEP_EXCP_MASK`, and clear `forced_step`.
        for (exit_code, saved_tf) in
            [(ExitCode::INTR, false), (ExitCode::NPF, false), (ExitCode::NPF, true)]
        {
            nmi_state = NmiState::CompletingIret {
                iret_rip: IRET_RIP,
                forced_step: Some(ForcedIretStep { saved_tf, saved_dr6_user: X86_DR6_B0 as u16 }),
            };
            vmcb_page.control.intercept_exceptions = NMI_IRET_STEP_EXCP_MASK;
            vmcb_page.save.rflags = X86_FLAGS_IF | X86_FLAGS_TF;
            vmcb_page.save.dr6 = X86_DR6_MASK;
            // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks on return.
            let handled = unsafe {
                with_vmcb(&mut vmcb_page, |vmcb| {
                    complete_nmi_iret_step(vmcb, exit_code, 0, 0, IRET_RIP, &mut nmi_state)
                })
            };
            expect_false!(handled);
            expect_eq!(vmcb_page.control.intercept_exceptions, 0u32);
            expect_eq!((vmcb_page.save.rflags & X86_FLAGS_TF) != 0, saved_tf);
            expect_eq!(vmcb_page.save.dr6, X86_DR6_MASK | X86_DR6_B0);
            expect_true!(
                nmi_state == NmiState::CompletingIret { iret_rip: IRET_RIP, forced_step: None }
            );
        }

        // 3. Pre-`IRET` `#DB` fault at `IRET_RIP` (including with pre-existing sticky `DR6.BS`!):
        //    classifies from newly raised `DR6` (`B0` without `BS`), restores `TF = 0`, merges
        //    sticky `DR6.BS | B0`, returns to `Masked` + `INTERCEPT_IRET`, and injects `#DB` iff
        //    `event_inj` is empty.
        for (pre_inj, saved_dr6_user) in
            [(EventInj::NONE, 0u16), (PRE_EXISTING_INJ, 0u16), (EventInj::NONE, X86_DR6_BS as u16)]
        {
            nmi_state = NmiState::CompletingIret {
                iret_rip: IRET_RIP,
                forced_step: Some(ForcedIretStep { saved_tf: false, saved_dr6_user }),
            };
            vmcb_page.control.event_inj = pre_inj;
            vmcb_page.control.intercept_exceptions = NMI_IRET_STEP_EXCP_MASK;
            vmcb_page.control.intercept_misc1 &= !INTERCEPT_MISC1_IRET;
            vmcb_page.save.rflags = X86_FLAGS_IF | X86_FLAGS_TF;
            vmcb_page.save.dr6 = X86_DR6_MASK | X86_DR6_B0;
            // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks on return.
            let handled = unsafe {
                with_vmcb(&mut vmcb_page, |vmcb| {
                    complete_nmi_iret_step(vmcb, ExitCode::EXCP_DB, 0, 0, IRET_RIP, &mut nmi_state)
                })
            };
            expect_true!(handled);
            expect_true!(nmi_state == NmiState::Masked);
            expect_eq!(vmcb_page.control.intercept_exceptions, 0u32);
            expect_eq!(vmcb_page.save.rflags & X86_FLAGS_TF, 0u64);
            expect_true!((vmcb_page.control.intercept_misc1 & INTERCEPT_MISC1_IRET) != 0);
            expect_eq!(vmcb_page.save.dr6, X86_DR6_MASK | X86_DR6_B0 | u64::from(saved_dr6_user));
            let expected_inj = if pre_inj.is_valid() {
                pre_inj
            } else {
                EventInj::exception(X86_INT_DEBUG.0, None)
            };
            expect_eq!(vmcb_page.control.event_inj.0, expected_inj.0);
        }

        // 4. Faulting `IRET` (`#TS`, `#NP`, `#SS`, `#GP`, `#PF`, `#AC`) at `IRET_RIP` and at
        //    `POST_IRET_RIP`: restores sticky `DR6`, updates `cr2` on `#PF`, re-injects fault.
        for (exit_code, vector, err_code) in [
            (EXCP_TS, X86_INT_INVALID_TSS.0, 0x18u32),
            (EXCP_NP, X86_INT_SEGMENT_NOT_PRESENT.0, 0x20u32),
            (EXCP_SS, X86_INT_STACK_FAULT.0, 0x28u32),
            (ExitCode::EXCP_GP, X86_INT_GP_FAULT.0, 0x30u32),
            (ExitCode::EXCP_PF, X86_INT_PAGE_FAULT.0, 0x05u32),
            (EXCP_AC, X86_INT_ALIGNMENT_CHECK.0, 0u32),
        ] {
            nmi_state = NmiState::CompletingIret {
                iret_rip: IRET_RIP,
                forced_step: Some(ForcedIretStep {
                    saved_tf: false,
                    saved_dr6_user: X86_DR6_B0 as u16,
                }),
            };
            vmcb_page.control.event_inj = EventInj::NONE;
            vmcb_page.control.intercept_exceptions = NMI_IRET_STEP_EXCP_MASK;
            vmcb_page.control.intercept_misc1 &= !INTERCEPT_MISC1_IRET;
            vmcb_page.save.rflags = X86_FLAGS_IF | X86_FLAGS_TF;
            vmcb_page.save.dr6 = X86_DR6_MASK;
            vmcb_page.save.cr2 = 0x1234;
            // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks on return.
            let handled = unsafe {
                with_vmcb(&mut vmcb_page, |vmcb| {
                    complete_nmi_iret_step(
                        vmcb,
                        exit_code,
                        u64::from(err_code),
                        FAULT_ADDR,
                        IRET_RIP,
                        &mut nmi_state,
                    )
                })
            };
            expect_true!(handled);
            expect_true!(nmi_state == NmiState::Masked);
            expect_eq!(vmcb_page.control.intercept_exceptions, 0u32);
            expect_eq!(vmcb_page.save.rflags & X86_FLAGS_TF, 0u64);
            expect_eq!(vmcb_page.save.dr6, X86_DR6_MASK | X86_DR6_B0);
            expect_true!((vmcb_page.control.intercept_misc1 & INTERCEPT_MISC1_IRET) != 0);
            expect_eq!(
                vmcb_page.save.cr2,
                if exit_code == ExitCode::EXCP_PF { FAULT_ADDR } else { 0x1234 }
            );
            expect_eq!(
                vmcb_page.control.event_inj.0,
                EventInj::exception(vector, Some(err_code)).0
            );
        }

        // `IRET`-fault exception at `guest_rip != IRET_RIP` unmasks NMI and re-injects the fault.
        nmi_state = NmiState::CompletingIret {
            iret_rip: IRET_RIP,
            forced_step: Some(ForcedIretStep {
                saved_tf: false,
                saved_dr6_user: X86_DR6_B0 as u16,
            }),
        };
        vmcb_page.control.event_inj = EventInj::NONE;
        vmcb_page.control.intercept_exceptions = NMI_IRET_STEP_EXCP_MASK;
        vmcb_page.save.dr6 = X86_DR6_MASK;
        vmcb_page.save.cr2 = 0x1234;
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        let handled_post_pf = unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| {
                complete_nmi_iret_step(
                    vmcb,
                    ExitCode::EXCP_PF,
                    0x07,
                    FAULT_ADDR,
                    POST_IRET_RIP,
                    &mut nmi_state,
                )
            })
        };
        expect_true!(handled_post_pf);
        expect_true!(nmi_state == NmiState::Unmasked);
        expect_eq!(vmcb_page.save.dr6, X86_DR6_MASK | X86_DR6_B0);
        expect_eq!(vmcb_page.save.cr2, FAULT_ADDR);
        expect_eq!(
            vmcb_page.control.event_inj.0,
            EventInj::exception(X86_INT_PAGE_FAULT.0, Some(0x07)).0
        );

        // Pre-populated `event_inj` on faulting `IRET` `#PF` preserves `event_inj` and `cr2`.
        nmi_state = NmiState::CompletingIret {
            iret_rip: IRET_RIP,
            forced_step: Some(ForcedIretStep { saved_tf: false, saved_dr6_user: 0 }),
        };
        vmcb_page.control.event_inj = PRE_EXISTING_INJ;
        vmcb_page.control.intercept_exceptions = NMI_IRET_STEP_EXCP_MASK;
        vmcb_page.save.rflags = X86_FLAGS_IF | X86_FLAGS_TF;
        vmcb_page.save.cr2 = 0x1234;
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        let pf_busy_handled = unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| {
                complete_nmi_iret_step(
                    vmcb,
                    ExitCode::EXCP_PF,
                    0x05,
                    FAULT_ADDR,
                    IRET_RIP,
                    &mut nmi_state,
                )
            })
        };
        expect_true!(pf_busy_handled);
        expect_true!(nmi_state == NmiState::Masked);
        expect_eq!(vmcb_page.save.cr2, 0x1234u64);
        expect_eq!(vmcb_page.control.event_inj.0, PRE_EXISTING_INJ.0);

        // 5. Synthetic post-`IRET` `EXCP_DB` (`saved_tf == false`):
        //    - Clean sticky `DR6`: clears `BS`, leaves popped `RFLAGS` untouched, no `#DB`.
        //    - Pre-existing sticky `DR6.B0`: restores `B0` without injecting a spurious `#DB`.
        //    - Pre-existing sticky `DR6.BS`: preserves guest's sticky `BS` without `#DB`.
        for (post_rip, saved_dr6_user) in [
            (POST_IRET_RIP, 0u16),
            (IRET_RIP, 0u16),
            (POST_IRET_RIP, X86_DR6_B0 as u16),
            (POST_IRET_RIP, X86_DR6_BS as u16),
        ] {
            nmi_state = NmiState::CompletingIret {
                iret_rip: IRET_RIP,
                forced_step: Some(ForcedIretStep { saved_tf: false, saved_dr6_user }),
            };
            vmcb_page.control.event_inj = EventInj::NONE;
            vmcb_page.control.intercept_exceptions = NMI_IRET_STEP_EXCP_MASK;
            vmcb_page.save.rflags = X86_FLAGS_IF | X86_FLAGS_TF;
            vmcb_page.save.dr6 = X86_DR6_MASK | X86_DR6_BS;
            // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks on return.
            let handled = unsafe {
                with_vmcb(&mut vmcb_page, |vmcb| {
                    complete_nmi_iret_step(vmcb, ExitCode::EXCP_DB, 0, 0, post_rip, &mut nmi_state)
                })
            };
            expect_true!(handled);
            expect_true!(nmi_state == NmiState::Unmasked);
            expect_eq!(vmcb_page.control.intercept_exceptions, 0u32);
            expect_true!((vmcb_page.save.rflags & X86_FLAGS_TF) != 0);
            expect_eq!(vmcb_page.save.dr6, X86_DR6_MASK | u64::from(saved_dr6_user));
            expect_false!(vmcb_page.control.event_inj.is_valid());
        }

        // 6. Post-`IRET` `EXCP_DB` when `saved_tf == true`: preserves `DR6.BS` and re-injects `#DB`
        //    only if `event_inj` is empty.
        for pre_inj in [EventInj::NONE, PRE_EXISTING_INJ] {
            nmi_state = NmiState::CompletingIret {
                iret_rip: IRET_RIP,
                forced_step: Some(ForcedIretStep { saved_tf: true, saved_dr6_user: 0 }),
            };
            vmcb_page.control.event_inj = pre_inj;
            vmcb_page.control.intercept_exceptions = NMI_IRET_STEP_EXCP_MASK;
            vmcb_page.save.dr6 = X86_DR6_MASK | X86_DR6_BS;
            // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks on return.
            let handled = unsafe {
                with_vmcb(&mut vmcb_page, |vmcb| {
                    complete_nmi_iret_step(
                        vmcb,
                        ExitCode::EXCP_DB,
                        0,
                        0,
                        POST_IRET_RIP,
                        &mut nmi_state,
                    )
                })
            };
            expect_true!(handled);
            expect_true!(nmi_state == NmiState::Unmasked);
            expect_eq!(vmcb_page.save.dr6, X86_DR6_MASK | X86_DR6_BS);
            let expected_inj = if pre_inj.is_valid() {
                pre_inj
            } else {
                EventInj::exception(X86_INT_DEBUG.0, None)
            };
            expect_eq!(vmcb_page.control.event_inj.0, expected_inj.0);
        }

        // 7. Post-`IRET` `EXCP_DB` with `saved_tf == false` and a newly raised hardware breakpoint
        //    (`DR6.B0`): clears synthetic `DR6.BS`, preserves `DR6.B0`, and re-injects `#DB`.
        nmi_state = NmiState::CompletingIret {
            iret_rip: IRET_RIP,
            forced_step: Some(ForcedIretStep { saved_tf: false, saved_dr6_user: 0 }),
        };
        vmcb_page.control.event_inj = EventInj::NONE;
        vmcb_page.control.intercept_exceptions = NMI_IRET_STEP_EXCP_MASK;
        vmcb_page.save.dr6 = X86_DR6_MASK | X86_DR6_BS | X86_DR6_B0;
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        let handled_bp = unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| {
                complete_nmi_iret_step(vmcb, ExitCode::EXCP_DB, 0, 0, POST_IRET_RIP, &mut nmi_state)
            })
        };
        expect_true!(handled_bp);
        expect_true!(nmi_state == NmiState::Unmasked);
        expect_eq!(vmcb_page.save.dr6, X86_DR6_MASK | X86_DR6_B0);
        expect_eq!(vmcb_page.control.event_inj.0, EventInj::exception(X86_INT_DEBUG.0, None).0);

        // 8. Non-`#DB` exit at `POST_IRET_RIP` clears temporary intercepts, restores sticky `DR6`,
        //    and unmasks NMI without injecting `#DB`.
        for forced_step in
            [None, Some(ForcedIretStep { saved_tf: false, saved_dr6_user: X86_DR6_B0 as u16 })]
        {
            nmi_state = NmiState::CompletingIret { iret_rip: IRET_RIP, forced_step };
            vmcb_page.control.event_inj = EventInj::NONE;
            vmcb_page.control.intercept_exceptions =
                if forced_step.is_some() { NMI_IRET_STEP_EXCP_MASK } else { 0 };
            vmcb_page.save.dr6 = X86_DR6_MASK;
            // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks on return.
            let handled = unsafe {
                with_vmcb(&mut vmcb_page, |vmcb| {
                    complete_nmi_iret_step(vmcb, ExitCode::HLT, 0, 0, POST_IRET_RIP, &mut nmi_state)
                })
            };
            expect_false!(handled);
            expect_true!(nmi_state == NmiState::Unmasked);
            expect_eq!(vmcb_page.control.intercept_exceptions, 0u32);
            expect_false!(vmcb_page.control.event_inj.is_valid());
            let expected_dr6 =
                if forced_step.is_some() { X86_DR6_MASK | X86_DR6_B0 } else { X86_DR6_MASK };
            expect_eq!(vmcb_page.save.dr6, expected_dr6);
        }
    }

    /// Verifies `handle_hlt` wakes immediately only for unmasked latched NMIs (software or VNMI).
    #[test]
    fn hlt_nmi_wakeup() {
        const IRET_RIP: u64 = 0x8000;

        let mut vmcb_page = PagePtr::<Vmcb>::new();
        assert_ok!(vmcb_page.alloc());
        stack_pin_init!(let local_apic = LocalApicState::init());

        // 1. Unmasked latched NMIs wake immediately without invalidating `AutoVmcb`. Pre-canceling
        //    `interrupt_tracker` prevents a regression from blocking forever on `ZX_TIME_INFINITE`.
        for (int_ctl, nmi_sw) in [
            (IntCtl(0), SoftwareNmiState { state: NmiState::Unmasked, pending: true }),
            (IntCtl(IntCtl::V_NMI_ENABLE | IntCtl::V_NMI), SoftwareNmiState::default()),
        ] {
            local_apic.interrupt_tracker.cancel();
            vmcb_page.save.rip = IRET_RIP;
            vmcb_page.control.next_rip = IRET_RIP + 1;
            vmcb_page.control.int_ctl = int_ctl;
            // SAFETY: `handle_hlt` invalidates `vmcb` before any potentially blocking wait.
            let (hlt_res, still_valid) = unsafe {
                with_vmcb(&mut vmcb_page, |vmcb| {
                    let res = handle_hlt(vmcb, &local_apic, &nmi_sw);
                    (res, vmcb.is_valid())
                })
            };
            assert_ok!(hlt_res);
            expect_true!(still_valid);
            expect_eq!(vmcb_page.save.rip, IRET_RIP + 1);
        }

        // 2. Masked latched NMIs must NOT wake `HLT` early; pre-canceling lets `wait_for_interrupt`
        //    return `INTERRUPTED_RETRY` immediately after `vmcb.invalidate()`.
        for (int_ctl, nmi_sw) in [
            (IntCtl(0), SoftwareNmiState { state: NmiState::Masked, pending: true }),
            (
                IntCtl(IntCtl::V_NMI_ENABLE | IntCtl::V_NMI | IntCtl::V_NMI_MASK),
                SoftwareNmiState::default(),
            ),
        ] {
            local_apic.interrupt_tracker.cancel();
            vmcb_page.save.rip = IRET_RIP;
            vmcb_page.control.next_rip = IRET_RIP + 1;
            vmcb_page.control.int_ctl = int_ctl;
            // SAFETY: `handle_hlt` invalidates `vmcb` before calling `wait_for_interrupt`.
            let (hlt_res, still_valid) = unsafe {
                with_vmcb(&mut vmcb_page, |vmcb| {
                    let res = handle_hlt(vmcb, &local_apic, &nmi_sw);
                    (res, vmcb.is_valid())
                })
            };
            expect_err!(hlt_res, Status::INTERRUPTED_RETRY);
            expect_false!(still_valid);
            expect_eq!(vmcb_page.save.rip, IRET_RIP + 1);
        }
    }

    /// Verifies `handle_ioio` forwards `CPL > IOPL` exits, size validation, traps, and `IN`/`OUT`.
    #[test]
    fn ioio_handling() {
        const INIT_RIP: u64 = 0x4000;
        const NEXT_RIP: u64 = 0x4002;
        const PORT: u16 = 0x3f8;
        const KEY: u64 = 0x1234;
        const TYPE_IN: u64 = 1 << 0;
        const SZ16: u64 = 1 << 5;
        const SZ32: u64 = 1 << 6;

        let mut vmcb_page = PagePtr::<Vmcb>::new();
        assert_ok!(vmcb_page.alloc());
        stack_pin_init!(let traps = TrapMap::new());
        assert_ok!(traps.insert_trap(ZX_GUEST_TRAP_IO, usize::from(PORT), 8, None, KEY));
        let mut packet = zx_port_packet_t::default();

        // 1. `CPL > IOPL` (`CPL == 3, IOPL == 0`) forwards to userspace without `#GP(0)`:
        //    hardware already verified TSS IOPM / V86 before the intercept.
        vmcb_page.save.cpl = 3;
        vmcb_page.save.rflags = 0;
        vmcb_page.save.rip = INIT_RIP;
        vmcb_page.save.rax = 0xfeed_face_dead_beef;
        vmcb_page.control.exit_info_1 = (u64::from(PORT) << 16) | SZ32 | TYPE_IN;
        vmcb_page.control.exit_info_2 = NEXT_RIP;
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        let (cpl3_res, cpl3_valid) = unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| {
                let res = handle_ioio(vmcb, &traps, &mut packet);
                (res, vmcb.is_valid())
            })
        };
        expect_err!(cpl3_res, Status::NEXT);
        expect_true!(cpl3_valid);
        expect_eq!(vmcb_page.save.rip, NEXT_RIP);
        expect_eq!(vmcb_page.save.rax, 0u64);
        expect_false!(vmcb_page.control.event_inj.is_valid());
        expect_eq!(packet.key, KEY);
        expect_eq!(packet.packet_type, zx_packet_type_t::ZX_PKT_TYPE_GUEST_IO);
        expect_true!(packet.union[0..2] == PORT.to_ne_bytes());
        expect_eq!(packet.union[2], 4u8);
        expect_eq!(packet.union[3], 1u8);

        // 2. `access_size == 0` at `CPL == 3, IOPL == 3` returns `NOT_SUPPORTED` without `#GP(0)`.
        vmcb_page.save.cpl = 3;
        vmcb_page.save.rflags = 3u64 << X86_FLAGS_IOPL_SHIFT;
        vmcb_page.save.rip = INIT_RIP;
        vmcb_page.control.exit_info_1 = u64::from(PORT) << 16;
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        expect_err!(
            unsafe { with_vmcb(&mut vmcb_page, |vmcb| handle_ioio(vmcb, &traps, &mut packet)) },
            Status::NOT_SUPPORTED
        );
        expect_eq!(vmcb_page.save.rip, INIT_RIP);
        expect_false!(vmcb_page.control.event_inj.is_valid());

        // 3. 4-byte `IN` at `CPL == 3, IOPL == 3` returns `Status::NEXT`, zeroes `RAX`, advances
        //    RIP to `exit_info_2`, and populates `ZX_PKT_TYPE_GUEST_IO`.
        vmcb_page.save.rip = INIT_RIP;
        vmcb_page.save.rax = u64::MAX;
        vmcb_page.control.exit_info_1 = (u64::from(PORT) << 16) | SZ32 | TYPE_IN;
        vmcb_page.control.exit_info_2 = NEXT_RIP;
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        let (in_res, still_valid) = unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| {
                let res = handle_ioio(vmcb, &traps, &mut packet);
                (res, vmcb.is_valid())
            })
        };
        expect_err!(in_res, Status::NEXT);
        expect_true!(still_valid);
        expect_eq!(vmcb_page.save.rip, NEXT_RIP);
        expect_eq!(vmcb_page.save.rax, 0u64);
        expect_eq!(packet.key, KEY);
        expect_eq!(packet.packet_type, zx_packet_type_t::ZX_PKT_TYPE_GUEST_IO);
        expect_true!(packet.union[0..2] == PORT.to_ne_bytes());
        expect_eq!(packet.union[2], 4u8);
        expect_eq!(packet.union[3], 1u8);

        // 4. 2-byte `OUT` at `CPL == 0, IOPL == 0` returns `Status::NEXT`, preserves `RAX`, and
        //    serializes low 16 bits of `RAX`.
        vmcb_page.save.cpl = 0;
        vmcb_page.save.rflags = 0;
        vmcb_page.save.rip = INIT_RIP;
        vmcb_page.save.rax = 0xdead_beef_cafe_babe;
        vmcb_page.control.exit_info_1 = (u64::from(PORT + 1) << 16) | SZ16;
        vmcb_page.control.exit_info_2 = NEXT_RIP;
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        expect_err!(
            unsafe { with_vmcb(&mut vmcb_page, |vmcb| handle_ioio(vmcb, &traps, &mut packet)) },
            Status::NEXT
        );
        expect_eq!(vmcb_page.save.rip, NEXT_RIP);
        expect_eq!(vmcb_page.save.rax, 0xdead_beef_cafe_babeu64);
        expect_true!(packet.union[0..2] == (PORT + 1).to_ne_bytes());
        expect_eq!(packet.union[2], 2u8);
        expect_eq!(packet.union[3], 0u8);
        expect_true!(packet.union[4..8] == [0xbe, 0xba, 0, 0]);

        // 5. Unmapped port returns `NOT_FOUND` without advancing RIP.
        vmcb_page.save.rip = INIT_RIP;
        vmcb_page.control.exit_info_1 = (0x80u64 << 16) | SZ16;
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        expect_err!(
            unsafe { with_vmcb(&mut vmcb_page, |vmcb| handle_ioio(vmcb, &traps, &mut packet)) },
            Status::NOT_FOUND
        );
        expect_eq!(vmcb_page.save.rip, INIT_RIP);
    }

    /// Verifies `handle_npf` trap dispatch, decode-assist RIP advance, and fault rejection paths.
    #[test]
    fn npf_handling() {
        const MEM_GPA: usize = 0x3000;
        const BELL_GPA: usize = 0x5000;
        const MEM_KEY: u64 = 0x42;
        const BELL_KEY: u64 = 0x99;
        const GUEST_RIP: u64 = 0x1000;
        const GUEST_CR3: u64 = 0x2000;
        const NPF_WRITE: u64 = 1 << 1;
        const NPF_INSN_FETCH: u64 = 1 << 4;
        const NPF_GUEST_PT_WALK: u64 = 1 << 33;

        let gpa = unwrap_ok!(GuestPhysicalAspace::create());
        stack_pin_init!(let traps = TrapMap::new());
        assert_ok!(traps.insert_trap(ZX_GUEST_TRAP_MEM, MEM_GPA, 0x1000, None, MEM_KEY));
        assert_ok!(traps.insert_trap(ZX_GUEST_TRAP_BELL, BELL_GPA, 0x1000, None, BELL_KEY));

        let mut vmcb_page = PagePtr::<Vmcb>::new();
        assert_ok!(vmcb_page.alloc());
        vmcb_page.save.efer = X86_EFER_LME | X86_EFER_LMA | X86_EFER_SVME;
        vmcb_page.save.cs.attrib = SEG_ATTRIB_L;
        vmcb_page.save.cr3 = GUEST_CR3;
        let mut packet = zx_port_packet_t::default();

        // 1. Guest page-table walk, instruction fetch, or `#NPF` during event vectoring
        //    (`event_inj.is_valid()`) against a trapped GPA -> `NOT_SUPPORTED` without advancing
        //    RIP (both with and without Decode Assists).
        for exit_info_1 in [NPF_GUEST_PT_WALK, NPF_INSN_FETCH] {
            vmcb_page.save.rip = GUEST_RIP;
            vmcb_page.control.exit_info_1 = exit_info_1;
            vmcb_page.control.exit_info_2 = MEM_GPA as u64;
            // SAFETY: Trapped address returns early without blocking, re-enabling interrupts,
            // clearing `blocking_disallowed`, or leaking spinlock/`ChainLockTransaction` guards.
            expect_err!(
                unsafe {
                    with_vmcb(&mut vmcb_page, |vmcb| {
                        handle_npf(vmcb, true, &gpa, &traps, &mut packet)
                    })
                },
                Status::NOT_SUPPORTED
            );
            expect_eq!(vmcb_page.save.rip, GUEST_RIP);
        }
        vmcb_page.control.event_inj = EventInj::exception(X86_INT_PAGE_FAULT.0, Some(0));
        for has_da in [true, false] {
            vmcb_page.save.rip = GUEST_RIP;
            vmcb_page.control.exit_info_1 = NPF_WRITE;
            vmcb_page.control.exit_info_2 = MEM_GPA as u64;
            vmcb_page.control.num_bytes_fetched = 0;
            // SAFETY: Trapped address with active `event_inj` returns early without blocking,
            // re-enabling interrupts, clearing `blocking_disallowed`, or leaking
            // spinlock/`ChainLockTransaction` guards.
            expect_err!(
                unsafe {
                    with_vmcb(&mut vmcb_page, |vmcb| {
                        handle_npf(vmcb, has_da, &gpa, &traps, &mut packet)
                    })
                },
                Status::NOT_SUPPORTED
            );
            expect_eq!(vmcb_page.save.rip, GUEST_RIP);
        }
        vmcb_page.control.event_inj = EventInj::NONE;

        // 2. `ZX_GUEST_TRAP_MEM` write with Decode Assists bytes for `movq $0, (0x3000)` (12 B)
        //    returns `Status::NEXT`, advances RIP by 12, and populates `ZX_PKT_TYPE_GUEST_MEM`.
        vmcb_page.save.rip = GUEST_RIP;
        vmcb_page.control.exit_info_1 = NPF_WRITE;
        vmcb_page.control.exit_info_2 = MEM_GPA as u64;
        vmcb_page.control.num_bytes_fetched = 15;
        vmcb_page.control.guest_insn_bytes = [
            0x48, 0xc7, 0x04, 0x25, 0x00, 0x30, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x90, 0x90,
            0x90,
        ];
        // SAFETY: Trapped `ZX_GUEST_TRAP_MEM` never blocks or re-enables interrupts.
        expect_err!(
            unsafe {
                with_vmcb(&mut vmcb_page, |vmcb| handle_npf(vmcb, true, &gpa, &traps, &mut packet))
            },
            Status::NEXT
        );
        expect_eq!(vmcb_page.save.rip, GUEST_RIP + 12);
        expect_eq!(packet.key, MEM_KEY);
        expect_eq!(packet.packet_type, zx_packet_type_t::ZX_PKT_TYPE_GUEST_MEM);
        expect_true!(packet.union[0..8] == MEM_GPA.to_ne_bytes());
        expect_true!(packet.union[8..16] == (GUEST_CR3 as usize).to_ne_bytes());
        expect_true!(packet.union[16..24] == (GUEST_RIP as usize).to_ne_bytes());
        expect_eq!(packet.union[24], 12u8);
        expect_eq!(packet.union[25], 4u8);

        // 3. `ZX_GUEST_TRAP_BELL` read (`!is_write`) returns `NOT_SUPPORTED` without advancing RIP.
        vmcb_page.save.rip = GUEST_RIP;
        vmcb_page.control.exit_info_1 = 0;
        vmcb_page.control.exit_info_2 = BELL_GPA as u64;
        vmcb_page.control.num_bytes_fetched = 2;
        vmcb_page.control.guest_insn_bytes[..2].copy_from_slice(&[0x8b, 0x08]);
        // SAFETY: Trapped `ZX_GUEST_TRAP_BELL` read returns early without blocking, re-enabling
        // interrupts, clearing `blocking_disallowed`, or leaking spinlock/`ChainLockTransaction`
        // guards.
        expect_err!(
            unsafe {
                with_vmcb(&mut vmcb_page, |vmcb| handle_npf(vmcb, true, &gpa, &traps, &mut packet))
            },
            Status::NOT_SUPPORTED
        );
        expect_eq!(vmcb_page.save.rip, GUEST_RIP);

        // 4. Empty Decode Assists fetch (`num_bytes_fetched == 0`) defers with the matched trap
        //    without advancing RIP.
        vmcb_page.save.rip = GUEST_RIP;
        vmcb_page.control.exit_info_1 = NPF_WRITE;
        vmcb_page.control.exit_info_2 = MEM_GPA as u64;
        vmcb_page.control.num_bytes_fetched = 0;
        // SAFETY: `TrapMap::find_trap` drops its spinlock before returning, and `handle_npf`
        // returns early with `NpfAction::DecodeTrap` without blocking, re-enabling interrupts,
        // clearing `blocking_disallowed`, or leaking spinlock/`ChainLockTransaction` guards.
        let deferred_empty = unwrap_ok!(unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| handle_npf(vmcb, true, &gpa, &traps, &mut packet))
        });
        expect_true!(matches!(deferred_empty, NpfAction::DecodeTrap(t) if t.key() == MEM_KEY));
        expect_eq!(vmcb_page.save.rip, GUEST_RIP);

        // 4b. When `!has_decode_assists`, stale `num_bytes_fetched` / `guest_insn_bytes` are
        //     ignored and `handle_npf` defers with the matched trap without advancing RIP.
        vmcb_page.save.rip = GUEST_RIP;
        vmcb_page.control.exit_info_1 = NPF_WRITE;
        vmcb_page.control.exit_info_2 = MEM_GPA as u64;
        vmcb_page.control.num_bytes_fetched = 15;
        // SAFETY: `TrapMap::find_trap` drops its spinlock before returning, and `handle_npf`
        // returns early with `NpfAction::DecodeTrap` without blocking, re-enabling interrupts,
        // clearing `blocking_disallowed`, or leaking spinlock/`ChainLockTransaction` guards.
        let deferred_no_da = unwrap_ok!(unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| handle_npf(vmcb, false, &gpa, &traps, &mut packet))
        });
        expect_true!(matches!(deferred_no_da, NpfAction::DecodeTrap(t) if t.key() == MEM_KEY));
        expect_eq!(vmcb_page.save.rip, GUEST_RIP);

        // 4c. `ZX_GUEST_TRAP_BELL` read without Decode Assists fails immediately without deferring
        //     or advancing RIP.
        vmcb_page.save.rip = GUEST_RIP;
        vmcb_page.control.exit_info_1 = 0;
        vmcb_page.control.exit_info_2 = BELL_GPA as u64;
        // SAFETY: `TrapMap::find_trap` drops its spinlock before returning, and `handle_npf`
        // returns `NOT_SUPPORTED` immediately without blocking, re-enabling interrupts, clearing
        // `blocking_disallowed`, or leaking spinlock/`ChainLockTransaction` guards.
        expect_err!(
            unsafe {
                with_vmcb(&mut vmcb_page, |vmcb| handle_npf(vmcb, false, &gpa, &traps, &mut packet))
            },
            Status::NOT_SUPPORTED
        );
        expect_eq!(vmcb_page.save.rip, GUEST_RIP);

        // 4d. Outside 64-bit mode (`!CS.L`), RIP wraparound masks to 32 bits.
        vmcb_page.save.cs.attrib = 0;
        vmcb_page.save.rip = 0xffff_fffe;
        vmcb_page.control.exit_info_1 = NPF_WRITE;
        vmcb_page.control.exit_info_2 = MEM_GPA as u64;
        vmcb_page.control.num_bytes_fetched = 2;
        vmcb_page.control.guest_insn_bytes[..2].copy_from_slice(&[0x89, 0x08]);
        // SAFETY: Trapped `ZX_GUEST_TRAP_MEM` returns early without blocking, re-enabling
        // interrupts, clearing `blocking_disallowed`, or leaking spinlock/`ChainLockTransaction`
        // guards.
        expect_err!(
            unsafe {
                with_vmcb(&mut vmcb_page, |vmcb| handle_npf(vmcb, true, &gpa, &traps, &mut packet))
            },
            Status::NEXT
        );
        expect_eq!(vmcb_page.save.rip, 0u64);
        vmcb_page.save.cs.attrib = SEG_ATTRIB_L;

        // 4e. Partial truncated Decode Assists fetch (`0 < num_bytes_fetched < 15`) defers to the
        //     software fallback without advancing RIP, whereas 15-byte truncation or an overlong
        //     encoding returns `IO_DATA_INTEGRITY` immediately.
        vmcb_page.save.rip = GUEST_RIP;
        vmcb_page.control.exit_info_1 = NPF_WRITE;
        vmcb_page.control.exit_info_2 = MEM_GPA as u64;
        vmcb_page.control.num_bytes_fetched = 4;
        vmcb_page.control.guest_insn_bytes[..4].copy_from_slice(&[0x48, 0xc7, 0x04, 0x25]);
        // SAFETY: `TrapMap::find_trap` drops its spinlock before returning, and `handle_npf`
        // defers with `NpfAction::DecodeTrap` without blocking, re-enabling interrupts, clearing
        // `blocking_disallowed`, or leaking spinlock/`ChainLockTransaction` guards.
        let deferred_partial = unwrap_ok!(unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| handle_npf(vmcb, true, &gpa, &traps, &mut packet))
        });
        expect_true!(matches!(deferred_partial, NpfAction::DecodeTrap(t) if t.key() == MEM_KEY));
        expect_eq!(vmcb_page.save.rip, GUEST_RIP);

        // Full 15-byte truncated prefix fails immediately without deferring.
        vmcb_page.control.num_bytes_fetched = 15;
        vmcb_page.control.guest_insn_bytes = [0x66; 15];
        // SAFETY: Trapped `ZX_GUEST_TRAP_MEM` returns `IO_DATA_INTEGRITY` immediately without
        // blocking, re-enabling interrupts, clearing `blocking_disallowed`, or leaking guards.
        expect_err!(
            unsafe {
                with_vmcb(&mut vmcb_page, |vmcb| handle_npf(vmcb, true, &gpa, &traps, &mut packet))
            },
            Status::IO_DATA_INTEGRITY
        );
        expect_eq!(vmcb_page.save.rip, GUEST_RIP);

        // Partial buffer with an overlong encoding (>15 bytes) also fails immediately.
        vmcb_page.control.num_bytes_fetched = 12;
        vmcb_page.control.guest_insn_bytes[..12].copy_from_slice(&[
            0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0xc7, 0x05,
        ]);
        // SAFETY: Trapped `ZX_GUEST_TRAP_MEM` returns `IO_DATA_INTEGRITY` immediately without
        // blocking, re-enabling interrupts, clearing `blocking_disallowed`, or leaking guards.
        expect_err!(
            unsafe {
                with_vmcb(&mut vmcb_page, |vmcb| handle_npf(vmcb, true, &gpa, &traps, &mut packet))
            },
            Status::IO_DATA_INTEGRITY
        );
        expect_eq!(vmcb_page.save.rip, GUEST_RIP);

        // 5. Untrapped GPA beyond `gpa.size()` invalidates `AutoVmcb` and returns `OUT_OF_RANGE`.
        vmcb_page.save.rip = GUEST_RIP;
        vmcb_page.control.exit_info_1 = NPF_WRITE;
        vmcb_page.control.exit_info_2 = gpa.size() as u64;
        // SAFETY: `handle_gpa_page_fault` invalidates `vmcb` before any potentially blocking work.
        let (oor_res, still_valid) = unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| {
                let res = handle_npf(vmcb, true, &gpa, &traps, &mut packet);
                (res, vmcb.is_valid())
            })
        };
        expect_err!(oor_res, Status::OUT_OF_RANGE);
        expect_false!(still_valid);
    }

    /// Verifies `handle_vmmcall` CPL checks, RIP advancement, `AutoVmcb` invalidation, and `RAX`.
    #[test]
    fn vmmcall_handling() {
        const INIT_RIP: u64 = 0x6000;
        const NEXT_RIP: u64 = 0x6003;
        const NOT_PERMITTED: u64 = (-1i64) as u64;
        const NOT_SUPPORTED: u64 = (-95i64) as u64;
        const UNKNOWN_HYPERCALL: u64 = (-1000i64) as u64;

        let gpa = unwrap_ok!(GuestPhysicalAspace::create());
        let mut vmcb_page = PagePtr::<Vmcb>::new();
        assert_ok!(vmcb_page.alloc());
        let mut gs = SvmGuestState::default();

        // 1. CPL 3 rejects with `NOT_PERMITTED` without invalidating `AutoVmcb` and advances RIP.
        vmcb_page.save.cpl = 3;
        vmcb_page.save.rax = 9;
        vmcb_page.save.rip = INIT_RIP;
        vmcb_page.control.next_rip = NEXT_RIP;
        // SAFETY: CPL 3 path never blocks or invalidates `vmcb`.
        let (rax_cpl3, valid_cpl3) = unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| {
                let rax = handle_vmmcall(vmcb, &gs, &gpa);
                (rax, vmcb.is_valid())
            })
        };
        expect_eq!(rax_cpl3, NOT_PERMITTED);
        expect_true!(valid_cpl3);
        expect_eq!(vmcb_page.save.rip, NEXT_RIP);
        // `handle_vmmcall` defers `RAX` writeback to `SvmVcpu::enter` via `VmExitAction::SetRax`.
        expect_eq!(vmcb_page.save.rax, 9u64);

        // 2. CPL 0 unknown hypercall invalidates `AutoVmcb`, advances RIP, and returns
        //    `UNKNOWN_HYPERCALL`.
        vmcb_page.save.cpl = 0;
        vmcb_page.save.rax = 0x1234;
        vmcb_page.save.rip = INIT_RIP;
        vmcb_page.control.next_rip = NEXT_RIP;
        // SAFETY: `handle_hypercall` invalidates `vmcb` before any potentially blocking work.
        let (rax_unknown, valid_unknown) = unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| {
                let rax = handle_vmmcall(vmcb, &gs, &gpa);
                (rax, vmcb.is_valid())
            })
        };
        expect_eq!(rax_unknown, UNKNOWN_HYPERCALL);
        expect_false!(valid_unknown);
        expect_eq!(vmcb_page.save.rip, NEXT_RIP);

        // 3. CPL 0 `CLOCK_PAIRING` with unsupported clock type (`arg[1] = rcx = 1`) invalidates
        //    `AutoVmcb`, advances RIP, and returns `NOT_SUPPORTED`.
        vmcb_page.save.cpl = 0;
        vmcb_page.save.rax = 9;
        vmcb_page.save.rip = INIT_RIP;
        vmcb_page.control.next_rip = NEXT_RIP;
        gs.rcx = 1;
        // SAFETY: `handle_hypercall` invalidates `vmcb` before any potentially blocking work.
        let (rax_clock, valid_clock) = unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| {
                let rax = handle_vmmcall(vmcb, &gs, &gpa);
                (rax, vmcb.is_valid())
            })
        };
        expect_eq!(rax_clock, NOT_SUPPORTED);
        expect_false!(valid_clock);
        expect_eq!(vmcb_page.save.rip, NEXT_RIP);
    }

    /// Verifies `decode_cr_write_insn` for `MOV CR0`/`CR4`, `CLTS`, prefixes, and rejected inputs.
    #[test]
    fn decode_cr_write_insn_cases() {
        expect_true!(
            unwrap_ok!(decode_cr_write_insn(&[0x0f, 0x22, 0xc0], TargetCr::Cr0, true))
                == DecodedCrWrite { kind: CrWriteKind::MovCr(0), len: 3 }
        );
        expect_true!(
            unwrap_ok!(decode_cr_write_insn(&[0x41, 0x0f, 0x22, 0xc0], TargetCr::Cr0, true))
                == DecodedCrWrite { kind: CrWriteKind::MovCr(8), len: 4 }
        );
        expect_true!(
            unwrap_ok!(decode_cr_write_insn(&[0x41, 0x0f, 0x22, 0xe7], TargetCr::Cr4, true))
                == DecodedCrWrite { kind: CrWriteKind::MovCr(15), len: 4 }
        );
        // AMD APM Vol. 3: ModRM `mod` bits are ignored for `MOV CRn, gpr` (including `rm == 4`
        // `RSP` with no SIB byte and `rm == 5` `RBP` with no disp32).
        expect_true!(
            unwrap_ok!(decode_cr_write_insn(&[0x0f, 0x22, 0x03], TargetCr::Cr0, false))
                == DecodedCrWrite { kind: CrWriteKind::MovCr(3), len: 3 }
        );
        expect_true!(
            unwrap_ok!(decode_cr_write_insn(&[0x0f, 0x22, 0x04], TargetCr::Cr0, true))
                == DecodedCrWrite { kind: CrWriteKind::MovCr(4), len: 3 }
        );
        expect_true!(
            unwrap_ok!(decode_cr_write_insn(&[0x0f, 0x22, 0x05], TargetCr::Cr0, true))
                == DecodedCrWrite { kind: CrWriteKind::MovCr(5), len: 3 }
        );
        // `REX.W | REX.X` (`0x4a`) are ignored for `MOV CRn, gpr`.
        expect_true!(
            unwrap_ok!(decode_cr_write_insn(&[0x4a, 0x0f, 0x22, 0xc0], TargetCr::Cr0, true))
                == DecodedCrWrite { kind: CrWriteKind::MovCr(0), len: 4 }
        );
        expect_true!(
            unwrap_ok!(decode_cr_write_insn(&[0x66, 0x2e, 0x0f, 0x22, 0xc1], TargetCr::Cr0, true))
                == DecodedCrWrite { kind: CrWriteKind::MovCr(1), len: 5 }
        );
        let mut exact_max = [0x66u8; 15];
        exact_max[12..15].copy_from_slice(&[0x0f, 0x22, 0xc0]);
        expect_true!(
            unwrap_ok!(decode_cr_write_insn(&exact_max, TargetCr::Cr0, true))
                == DecodedCrWrite { kind: CrWriteKind::MovCr(0), len: 15 }
        );
        expect_true!(
            unwrap_ok!(decode_cr_write_insn(&[0x0f, 0x06], TargetCr::Cr0, true))
                == DecodedCrWrite { kind: CrWriteKind::Clts, len: 2 }
        );
        expect_true!(
            unwrap_ok!(decode_cr_write_insn(&[0x66, 0x0f, 0x06], TargetCr::Cr0, false))
                == DecodedCrWrite { kind: CrWriteKind::Clts, len: 3 }
        );

        // `CLTS` under CR4, `LMSW`, `LOCK MOV CR0` (CR8 alias), non-0x0F opcode, multiple or
        // interleaved `REX` prefixes, and 0x41 outside 64-bit mode (`INC ECX`) are all rejected
        // with `NOT_SUPPORTED`.
        expect_err!(
            decode_cr_write_insn(&[0x0f, 0x06], TargetCr::Cr4, true),
            Status::NOT_SUPPORTED
        );
        expect_err!(
            decode_cr_write_insn(&[0x0f, 0x01, 0xf0], TargetCr::Cr0, true),
            Status::NOT_SUPPORTED
        );
        expect_err!(
            decode_cr_write_insn(&[0xf0, 0x0f, 0x22, 0xc0], TargetCr::Cr0, true),
            Status::NOT_SUPPORTED
        );
        expect_err!(decode_cr_write_insn(&[0x90], TargetCr::Cr0, true), Status::NOT_SUPPORTED);
        expect_err!(
            decode_cr_write_insn(&[0x44, 0x41, 0x0f, 0x22, 0xc0], TargetCr::Cr0, true),
            Status::NOT_SUPPORTED
        );
        expect_err!(
            decode_cr_write_insn(&[0x41, 0x66, 0x0f, 0x22, 0xc0], TargetCr::Cr0, true),
            Status::NOT_SUPPORTED
        );
        expect_err!(
            decode_cr_write_insn(&[0x41, 0x0f, 0x22, 0xc0], TargetCr::Cr0, false),
            Status::NOT_SUPPORTED
        );

        // Wrong CR (`REX.R` -> CR8, or CR4 when expecting CR0), truncated bytes, and >15-byte
        // encodings return `IO_DATA_INTEGRITY`.
        expect_err!(
            decode_cr_write_insn(&[0x44, 0x0f, 0x22, 0xc0], TargetCr::Cr0, true),
            Status::IO_DATA_INTEGRITY
        );
        expect_err!(
            decode_cr_write_insn(&[0x0f, 0x22, 0xe0], TargetCr::Cr0, true),
            Status::IO_DATA_INTEGRITY
        );
        for truncated in [&[][..], &[0x41][..], &[0x0f][..], &[0x0f, 0x22][..], &[0x0f, 0x01][..]] {
            expect_err!(
                decode_cr_write_insn(truncated, TargetCr::Cr0, true),
                Status::IO_DATA_INTEGRITY
            );
        }
        let mut overlong = [0x66u8; 16];
        overlong[13..16].copy_from_slice(&[0x0f, 0x22, 0xc0]);
        expect_err!(
            decode_cr_write_insn(&overlong, TargetCr::Cr0, true),
            Status::IO_DATA_INTEGRITY
        );
    }

    /// Verifies `translate_guest_vaddr` across non-paged, long-mode, PAE, and 32-bit paging modes.
    #[test]
    fn translate_guest_vaddr_modes() {
        const PML4_GPA: u64 = 0x1000;
        const PDPT_GPA: u64 = 0x2000;
        const PD_GPA: u64 = 0x3000;
        const PT_GPA: u64 = 0x4000;
        const PAE_PDPT_GPA: u64 = 0x5020; // 32-byte aligned, non-page-aligned.
        const PD32_GPA: u64 = 0x6000;
        const PT32_GPA: u64 = 0x7000;

        let gpa = unwrap_ok!(GuestPhysicalAspace::create());
        let vmo = unwrap_ok!(create_vmo(page::SIZE * 8));
        let write_u64 = |off: u64, val: u64| vmo.write(off, &val.to_le_bytes());
        let write_u32 = |off: u64, val: u32| vmo.write(off, &val.to_le_bytes());

        // 4-level long-mode tables:
        // - VA 0x0000_0000_0000_1234 -> 4K page at GPA 0x9000 (with PAT/PS and NX bits set).
        // - VA 0xffff_8000_0000_1234 -> canonical high-half 4K page at GPA 0x9000 (PML4[256]).
        // - VA 0x0000_0080_0000_0000 -> reserved `PML4E.PS == 1` (PML4[1]) -> `IO_DATA_INTEGRITY`.
        // - VA 0x0000_0000_0020_5678 -> 2M page at GPA 0x0040_0000.
        // - VA 0x0000_0000_4000_9abc -> 1G page at GPA 0x8000_0000.
        assert_ok!(write_u64(PML4_GPA, PDPT_GPA | X86_MMU_PG_P));
        assert_ok!(write_u64(PML4_GPA + 8, PDPT_GPA | X86_MMU_PG_PS | X86_MMU_PG_P));
        assert_ok!(write_u64(PML4_GPA + 256 * 8, PDPT_GPA | X86_MMU_PG_P));
        assert_ok!(write_u64(PDPT_GPA, PD_GPA | X86_MMU_PG_P));
        assert_ok!(write_u64(
            PDPT_GPA + 8,
            0x8000_0000 | X86_MMU_PG_PS | X86_MMU_PG_P | X86_MMU_PG_NX,
        ));
        assert_ok!(write_u64(PD_GPA, PT_GPA | X86_MMU_PG_P));
        assert_ok!(write_u64(
            PD_GPA + 8,
            0x0040_0000 | X86_MMU_PG_PS | X86_MMU_PG_P | X86_MMU_PG_NX,
        ));
        // Bit 7 on a 4-KiB leaf PTE is `PAT` (same bit as `X86_MMU_PG_PS`) and must be ignored.
        assert_ok!(write_u64(PT_GPA + 8, 0x9000 | X86_MMU_PG_PS | X86_MMU_PG_P | X86_MMU_PG_NX,));

        // 32-bit PAE tables (reuse `PD_GPA` / `PT_GPA`):
        assert_ok!(write_u64(PAE_PDPT_GPA, PD_GPA | X86_MMU_PG_P));

        // 32-bit non-PAE tables:
        // - VA 0x0000_2345 -> 4K page at GPA 0xa000.
        // - VA 0x0041_2345 -> 4M PSE-36 page at GPA 0x0000_0002_0080_0000 (`phys_hi = 0x2`).
        // - VA 0x0080_2345 -> `PDE.PS == 1` ignored when `CR4.PSE == 0` (walks `PT32_GPA`).
        assert_ok!(write_u32(PD32_GPA, (PT32_GPA as u32) | (X86_MMU_PG_P as u32)));
        assert_ok!(write_u32(
            PD32_GPA + 4,
            0x0080_0000u32 | (0x2u32 << 13) | (X86_MMU_PG_PS as u32) | (X86_MMU_PG_P as u32),
        ));
        assert_ok!(write_u32(
            PD32_GPA + 8,
            (PT32_GPA as u32) | (X86_MMU_PG_PS as u32) | (X86_MMU_PG_P as u32),
        ));
        assert_ok!(write_u32(PT32_GPA + 8, 0xa000u32 | (X86_MMU_PG_P as u32)));

        assert_ok!(create_mapping(&gpa.root_vmar(), vmo, 0, MMU_FLAGS));

        // Non-paged mode masks linear address to 32 bits.
        let unpaged = GuestPagingState { cr0: 0, cr3: 0, cr4: 0, efer: 0 };
        expect_eq!(unwrap_ok!(translate_guest_vaddr(&gpa, &unpaged, 0x1_0000_3456)), 0x3456usize);

        // 4-level long mode (include non-zero PCID bits in CR3).
        let lm_cr0 = X86_CR0_PE | X86_CR0_PG;
        let lm = GuestPagingState {
            cr0: lm_cr0,
            cr3: PML4_GPA | 0xabc,
            cr4: X86_CR4_PAE,
            efer: X86_EFER_LME | X86_EFER_LMA,
        };
        expect_eq!(unwrap_ok!(translate_guest_vaddr(&gpa, &lm, 0x1234)), 0x9234usize);
        expect_eq!(
            unwrap_ok!(translate_guest_vaddr(&gpa, &lm, 0xffff_8000_0000_1234)),
            0x9234usize
        );
        expect_eq!(unwrap_ok!(translate_guest_vaddr(&gpa, &lm, 0x0020_5678)), 0x0040_5678usize);
        expect_eq!(unwrap_ok!(translate_guest_vaddr(&gpa, &lm, 0x4000_9abc)), 0x8000_9abcusize);
        expect_err!(
            translate_guest_vaddr(&gpa, &lm, 0x0000_0080_0000_0000),
            Status::IO_DATA_INTEGRITY
        );
        expect_err!(translate_guest_vaddr(&gpa, &lm, 0x2000), Status::NOT_FOUND);
        expect_err!(translate_guest_vaddr(&gpa, &lm, 0x0000_8000_0000_0000), Status::OUT_OF_RANGE);
        let la57 = GuestPagingState { cr4: X86_CR4_PAE | X86_CR4_LA57, ..lm };
        expect_err!(translate_guest_vaddr(&gpa, &la57, 0x1234), Status::NOT_SUPPORTED);

        // 32-bit PAE mode (low 5 bits of CR3 ignored).
        let pae =
            GuestPagingState { cr0: lm_cr0, cr3: PAE_PDPT_GPA | 0x1f, cr4: X86_CR4_PAE, efer: 0 };
        expect_eq!(unwrap_ok!(translate_guest_vaddr(&gpa, &pae, 0x1234)), 0x9234usize);
        expect_eq!(unwrap_ok!(translate_guest_vaddr(&gpa, &pae, 0x0020_5678)), 0x0040_5678usize);
        expect_err!(translate_guest_vaddr(&gpa, &pae, 0x4000_0000), Status::NOT_FOUND);

        // 32-bit non-PAE mode (4K, `CR4.PSE == 0` ignoring `PDE.PS`, and 4M PSE-36).
        let p32 = GuestPagingState { cr0: lm_cr0, cr3: PD32_GPA, cr4: 0, efer: 0 };
        let p32_pse = GuestPagingState { cr4: CR4_PSE_BIT, ..p32 };
        expect_eq!(unwrap_ok!(translate_guest_vaddr(&gpa, &p32, 0x2345)), 0xa345usize);
        expect_eq!(unwrap_ok!(translate_guest_vaddr(&gpa, &p32, 0x0080_2345)), 0xa345usize);
        expect_eq!(
            unwrap_ok!(translate_guest_vaddr(&gpa, &p32_pse, 0x0041_2345)),
            0x0000_0002_0081_2345usize
        );
        expect_err!(translate_guest_vaddr(&gpa, &p32, 0x3000), Status::NOT_FOUND);
        expect_err!(translate_guest_vaddr(&gpa, &p32, 0x00c0_0000), Status::NOT_FOUND);
    }

    /// Verifies guest instruction fetch and lazy MMIO decode across page boundaries and wrapping.
    #[test]
    fn fetch_guest_insn_bytes_boundaries() {
        const PML4_GPA: u64 = 0x1000;
        const PDPT_GPA: u64 = 0x2000;
        const PD_GPA: u64 = 0x3000;
        const PT_GPA: u64 = 0x4000;
        const CODE_A_GPA: u64 = 0x6000;
        const CODE_B_GPA: u64 = 0x5000; // Intentionally non-contiguous with `CODE_A_GPA`.
        const UNCACHED_GPA: u64 = 0x7000;

        let gpa = unwrap_ok!(GuestPhysicalAspace::create());
        let vmo = unwrap_ok!(create_vmo(page::SIZE * 7));
        let write_u64 = |off: u64, val: u64| vmo.write(off, &val.to_le_bytes());

        // Map VA 0x0000 -> `CODE_A_GPA`, VA 0x1000 -> `CODE_B_GPA`, VA 0x2000 -> unmapped,
        // VA 0x3000 -> `CODE_B_GPA`, VA 0x4000 -> `UNCACHED_GPA` (triggers `Status::BAD_STATE`).
        assert_ok!(write_u64(PML4_GPA, PDPT_GPA | X86_MMU_PG_P));
        assert_ok!(write_u64(PDPT_GPA, PD_GPA | X86_MMU_PG_P));
        assert_ok!(write_u64(PD_GPA, PT_GPA | X86_MMU_PG_P));
        assert_ok!(write_u64(PT_GPA, CODE_A_GPA | X86_MMU_PG_P));
        assert_ok!(write_u64(PT_GPA + 8, CODE_B_GPA | X86_MMU_PG_P));
        assert_ok!(write_u64(PT_GPA + 3 * 8, CODE_B_GPA | X86_MMU_PG_P));
        assert_ok!(write_u64(PT_GPA + 4 * 8, UNCACHED_GPA | X86_MMU_PG_P));
        // Also map the highest canonical low-half page `0x0000_7fff_ffff_f000` -> `CODE_A_GPA`.
        assert_ok!(write_u64(PML4_GPA + 255 * 8, PDPT_GPA | X86_MMU_PG_P));
        assert_ok!(write_u64(PDPT_GPA + 511 * 8, PD_GPA | X86_MMU_PG_P));
        assert_ok!(write_u64(PD_GPA + 511 * 8, PT_GPA | X86_MMU_PG_P));
        assert_ok!(write_u64(PT_GPA + 511 * 8, CODE_A_GPA | X86_MMU_PG_P));

        // At `CODE_A_GPA + 0xff8`: prefix of a 12-byte `movq $imm32, (disp32)` (`48 c7 04 25 ...`)
        // for non-canonical cross-page truncation testing; at `CODE_A_GPA + 0xffc`: 4-byte
        // `mov %r12, 0x11(%rax)` (`4c 89 60 11`), followed by 11 bytes at `CODE_B_GPA` for 15-byte
        // cross-page fetch testing.
        assert_ok!(
            vmo.write(CODE_A_GPA + 0xff8, &[0x48, 0xc7, 0x04, 0x25, 0x4c, 0x89, 0x60, 0x11])
        );
        assert_ok!(vmo.write(
            CODE_B_GPA,
            &[0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b],
        ));
        // At `CODE_B_GPA + 0xff2`: 10x `0x66` + `89 05` (16-byte overlong encoding with 14 bytes
        // on page 1 so `first_len < 15`); at `0xffc`: 6-byte `89 05 <disp32>` truncated at page
        // end; at `0xffe`: complete 2-byte `mov [rax], ecx` (`89 08`) ending right before
        // unmapped/uncached page 2.
        assert_ok!(vmo.write(CODE_B_GPA + 0xff2, &[0x66u8; 10]));
        assert_ok!(vmo.write(CODE_B_GPA + 0xffc, &[0x89, 0x05, 0x89, 0x08]));
        assert_ok!(vmo.write(0x10, &[0x90, 0x91, 0x92, 0x93]));
        assert_ok!(create_mapping(&gpa.root_vmar(), vmo, 0, MMU_FLAGS));

        let uncached_vmo = unwrap_ok!(create_vmo(page::SIZE));
        // SAFETY: `uncached_vmo` is a freshly created anonymous paged RAM VMO (not device memory)
        // with no existing mappings, children, or parent, so `ZX_CACHE_POLICY_UNCACHED` introduces
        // no conflicting memory attributes. Its guest mapping in `gpa` is never accessed through
        // conflicting cached aliases and is only rejected by `gpa.read` with `Status::BAD_STATE`.
        assert_ok!(unsafe {
            uncached_vmo.set_mapping_cache_policy(ZX_CACHE_POLICY_UNCACHED as ArchMmuFlags)
        });
        assert_ok!(create_mapping(
            &gpa.root_vmar(),
            uncached_vmo,
            UNCACHED_GPA as usize,
            MMU_FLAGS
        ));

        let mut vmcb = PagePtr::<Vmcb>::new();
        assert_ok!(vmcb.alloc());
        vmcb.save.cr0 = X86_CR0_PE | X86_CR0_PG;
        vmcb.save.cr3 = PML4_GPA;
        vmcb.save.cr4 = X86_CR4_PAE;
        vmcb.save.efer = X86_EFER_LME | X86_EFER_LMA | X86_EFER_SVME;
        vmcb.save.cs.attrib = SEG_ATTRIB_L;

        let mut buf = [0u8; MAX_INSTRUCTION_SIZE as usize];
        // 1. Cross-page fetch spanning non-contiguous GPAs returns all 15 bytes.
        vmcb.save.rip = 0xffc;
        assert_ok!(fetch_guest_insn_bytes(&gpa, &vmcb, &mut buf));
        expect_true!(
            buf == [
                0x4c, 0x89, 0x60, 0x11, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a,
                0x1b,
            ]
        );

        // 2. Exact page-1 fetches ending at the page boundary succeed without touching unmapped,
        //    non-canonical, or uncached page 2; cross-page fetches propagate page-2 errors.
        vmcb.save.rip = 0x1ffe;
        assert_ok!(fetch_guest_insn_bytes(&gpa, &vmcb, &mut buf[..2]));
        expect_true!(buf[..2] == [0x89, 0x08]);
        expect_err!(fetch_guest_insn_bytes(&gpa, &vmcb, &mut buf[..3]), Status::NOT_FOUND);

        vmcb.save.rip = 0x3ffe;
        assert_ok!(fetch_guest_insn_bytes(&gpa, &vmcb, &mut buf[..2]));
        expect_true!(buf[..2] == [0x89, 0x08]);
        expect_err!(fetch_guest_insn_bytes(&gpa, &vmcb, &mut buf[..3]), Status::BAD_STATE);

        vmcb.save.rip = 0x0000_7fff_ffff_fffc;
        assert_ok!(fetch_guest_insn_bytes(&gpa, &vmcb, &mut buf[..4]));
        expect_true!(buf[..4] == [0x4c, 0x89, 0x60, 0x11]);
        expect_err!(fetch_guest_insn_bytes(&gpa, &vmcb, &mut buf[..5]), Status::OUT_OF_RANGE);

        // 3. Lazy `fetch_and_decode_mmio_insn_len` decodes complete page-1 instructions without
        //    touching unmapped, non-canonical, or uncached page 2, detects page-1 overlong
        //    encodings without touching page 2, and propagates page-2 errors on truncation.
        vmcb.save.rip = 0x1ffe;
        expect_eq!(2u8, unwrap_ok!(fetch_and_decode_mmio_insn_len(&gpa, &vmcb, 4, true)));
        vmcb.save.rip = 0x3ffe;
        expect_eq!(2u8, unwrap_ok!(fetch_and_decode_mmio_insn_len(&gpa, &vmcb, 4, true)));
        vmcb.save.rip = 0x0000_7fff_ffff_fffc;
        expect_eq!(4u8, unwrap_ok!(fetch_and_decode_mmio_insn_len(&gpa, &vmcb, 4, true)));
        // Overlong (>15 B) `10 * 0x66 + 89 05 <disp32>` at `0x1ff2` (`first_len == 14 < 15`) ->
        // `IO_DATA_INTEGRITY` without touching unmapped page `0x2000`.
        vmcb.save.rip = 0x1ff2;
        expect_err!(
            fetch_and_decode_mmio_insn_len(&gpa, &vmcb, 4, true),
            Status::IO_DATA_INTEGRITY
        );
        // Truncated 6-byte `89 05 <disp32>` starting at `0x1ffc` / `0x3ffc` and 12-byte `movq`
        // starting at `0x0000_7fff_ffff_fff8` need page 2 -> propagate `NOT_FOUND`, `BAD_STATE`,
        // and `OUT_OF_RANGE`.
        vmcb.save.rip = 0x1ffc;
        expect_err!(fetch_and_decode_mmio_insn_len(&gpa, &vmcb, 4, true), Status::NOT_FOUND);
        vmcb.save.rip = 0x3ffc;
        expect_err!(fetch_and_decode_mmio_insn_len(&gpa, &vmcb, 4, true), Status::BAD_STATE);
        vmcb.save.rip = 0x0000_7fff_ffff_fff8;
        expect_err!(fetch_and_decode_mmio_insn_len(&gpa, &vmcb, 4, true), Status::OUT_OF_RANGE);

        // 4. Compatibility mode (`EFER.LMA == 1 && !CS.L`) wraps `CS.base + RIP` to 32 bits and
        //    walks 4-level 64-bit page tables (VA 0x0ffc -> `CODE_A_GPA + 0xffc`).
        vmcb.save.cs.attrib = 0;
        vmcb.save.cs.base = 0xffff_ff00;
        vmcb.save.rip = 0x10fc;
        assert_ok!(fetch_guest_insn_bytes(&gpa, &vmcb, &mut buf[..6]));
        expect_true!(buf[..6] == [0x4c, 0x89, 0x60, 0x11, 0x11, 0x12]);

        // 5. Non-paged mode wraps `CS.base + RIP` to 32 bits.
        vmcb.save.cr0 = 0;
        vmcb.save.efer = X86_EFER_SVME;
        vmcb.save.cs.base = 0xffff_ff00;
        vmcb.save.rip = 0x110;
        assert_ok!(fetch_guest_insn_bytes(&gpa, &vmcb, &mut buf[..4]));
        expect_true!(buf[..4] == [0x90, 0x91, 0x92, 0x93]);
    }

    /// Verifies `complete_npf_trap_fallback` and `complete_cr_write_fallback` end-to-end.
    #[test]
    fn npf_and_cr_write_fallbacks() {
        const MEM_GPA: usize = 0x8000;
        const BELL_GPA: usize = 0x9000;
        const MEM_KEY: u64 = 0x55;
        const BELL_KEY: u64 = 0x77;
        const NPF_WRITE: u64 = 1 << 1;

        let gpa = unwrap_ok!(GuestPhysicalAspace::create());
        let vmo = unwrap_ok!(create_vmo(page::SIZE * 2));
        // `movq $0, (0x8000)` (12 bytes) placed across the page boundary at 0xffa..0x1006.
        let movq_insn: [u8; 12] =
            [0x48, 0xc7, 0x04, 0x25, 0x00, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
        assert_ok!(vmo.write(0xffa, &movq_insn));
        // `mov [rax], ecx` (2 bytes) at 0x1020 for bell trap test.
        assert_ok!(vmo.write(0x1020, &[0x89, 0x08]));
        // CR write instructions: `mov cr0, r8` (4 B), `clts` (2 B), `mov cr4, r15` (4 B), plus
        // `mov cr0, rax` (3 B) ending right before unmapped page `0x2000`.
        assert_ok!(vmo.write(0x1100, &[0x41, 0x0f, 0x22, 0xc0]));
        assert_ok!(vmo.write(0x1110, &[0x0f, 0x06]));
        assert_ok!(vmo.write(0x1120, &[0x41, 0x0f, 0x22, 0xe7]));
        assert_ok!(vmo.write(0x1ffd, &[0x0f, 0x22, 0xc0]));
        assert_ok!(create_mapping(&gpa.root_vmar(), vmo, 0, MMU_FLAGS));

        let edge_vmo = unwrap_ok!(create_vmo(page::SIZE));
        // `mov [rax], ecx` (2 B) ending right before unmapped page `0x5000`.
        assert_ok!(edge_vmo.write(0xffe, &[0x89, 0x08]));
        assert_ok!(create_mapping(&gpa.root_vmar(), edge_vmo, 0x4000, MMU_FLAGS));

        let trunc_vmo = unwrap_ok!(create_vmo(page::SIZE));
        // Truncated 1-byte prefix of `mov [rax], ecx` right before unmapped page `0x7000`.
        assert_ok!(trunc_vmo.write(0xfff, &[0x89]));
        assert_ok!(create_mapping(&gpa.root_vmar(), trunc_vmo, 0x6000, MMU_FLAGS));

        stack_pin_init!(let traps = TrapMap::new());
        assert_ok!(traps.insert_trap(ZX_GUEST_TRAP_MEM, MEM_GPA, 0x1000, None, MEM_KEY));
        assert_ok!(traps.insert_trap(ZX_GUEST_TRAP_BELL, BELL_GPA, 0x1000, None, BELL_KEY));
        let mem_trap = unwrap_ok!(traps.find_trap(ZX_GUEST_TRAP_BELL, MEM_GPA));
        let bell_trap = unwrap_ok!(traps.find_trap(ZX_GUEST_TRAP_BELL, BELL_GPA));

        let mut vmcb = PagePtr::<Vmcb>::new();
        assert_ok!(vmcb.alloc());
        let mut gs = SvmGuestState::default();
        let mut packet = zx_port_packet_t::default();

        // 1. Cross-page `ZX_GUEST_TRAP_MEM` write in non-paged mode returns `Status::NEXT`,
        //    advances RIP, and clears the interrupt shadow.
        vmcb.control.exit_code = ExitCode::NPF;
        vmcb.control.exit_info_1 = NPF_WRITE;
        vmcb.control.exit_info_2 = MEM_GPA as u64;
        vmcb.control.int_state = INT_STATE_INTERRUPT_SHADOW;
        vmcb.save.efer = X86_EFER_LME | X86_EFER_LMA | X86_EFER_SVME;
        vmcb.save.cs.attrib = SEG_ATTRIB_L;
        vmcb.save.cr0 = X86_CR0_PE | X86_CR0_ET;
        vmcb.save.rip = 0xffa;
        expect_err!(
            complete_npf_trap_fallback(&mut vmcb, &gs, &gpa, mem_trap, &mut packet),
            Status::NEXT
        );
        expect_eq!(vmcb.save.rip, 0x1006);
        expect_eq!(vmcb.control.int_state & INT_STATE_INTERRUPT_SHADOW, 0);
        expect_eq!(packet.key, MEM_KEY);
        expect_eq!(packet.packet_type, zx_packet_type_t::ZX_PKT_TYPE_GUEST_MEM);
        expect_eq!(packet.union[24], 12u8);

        // 1b. Active `event_inj` (`#NPF` during event delivery) returns `NOT_SUPPORTED` without
        //     advancing RIP.
        vmcb.save.rip = 0xffa;
        vmcb.control.event_inj = EventInj::exception(X86_INT_PAGE_FAULT.0, Some(0));
        expect_err!(
            complete_npf_trap_fallback(&mut vmcb, &gs, &gpa, mem_trap, &mut packet),
            Status::NOT_SUPPORTED
        );
        expect_eq!(vmcb.save.rip, 0xffa);
        vmcb.control.event_inj = EventInj::NONE;

        // 2. `ZX_GUEST_TRAP_BELL` read returns `NOT_SUPPORTED` without advancing RIP.
        vmcb.control.exit_info_1 = 0;
        vmcb.control.exit_info_2 = BELL_GPA as u64;
        vmcb.save.rip = 0x1020;
        expect_err!(
            complete_npf_trap_fallback(&mut vmcb, &gs, &gpa, bell_trap, &mut packet),
            Status::NOT_SUPPORTED
        );
        expect_eq!(vmcb.save.rip, 0x1020);

        // 3. `ZX_GUEST_TRAP_BELL` write with no port returns `BAD_STATE` but still advances RIP.
        vmcb.control.exit_info_1 = NPF_WRITE;
        vmcb.save.rip = 0x1020;
        expect_err!(
            complete_npf_trap_fallback(&mut vmcb, &gs, &gpa, bell_trap, &mut packet),
            Status::BAD_STATE
        );
        expect_eq!(vmcb.save.rip, 0x1022);

        // 4. Short MMIO insn ending right before unmapped page `0x5000` succeeds without touching
        //    page 2; unmapped page-1 RIP and truncated cross-page insn into unmapped page `0x7000`
        //    both propagate `NOT_FOUND` without advancing RIP.
        vmcb.control.exit_info_2 = MEM_GPA as u64;
        vmcb.save.rip = 0x4ffe;
        expect_err!(
            complete_npf_trap_fallback(&mut vmcb, &gs, &gpa, mem_trap, &mut packet),
            Status::NEXT
        );
        expect_eq!(vmcb.save.rip, 0x5000);
        vmcb.save.rip = 0x3000;
        expect_err!(
            complete_npf_trap_fallback(&mut vmcb, &gs, &gpa, mem_trap, &mut packet),
            Status::NOT_FOUND
        );
        expect_eq!(vmcb.save.rip, 0x3000);
        vmcb.save.rip = 0x6fff;
        expect_err!(
            complete_npf_trap_fallback(&mut vmcb, &gs, &gpa, mem_trap, &mut packet),
            Status::NOT_FOUND
        );
        expect_eq!(vmcb.save.rip, 0x6fff);

        // 5. `complete_cr_write_fallback`: `MOV CR0, R8` (with `REX.B`), `CLTS`, `MOV CR4, R15`,
        //    page-boundary `MOV CR0, RAX` (before unmapped `0x2000`), cross-page unmapped error,
        //    `next_rip` mismatch, and `CPL != 0` `#GP(0)`. Leave `CR0.PG = 0` so instruction
        //    fetches use identity translation while `EFER.LMA | CS.L` enables 64-bit `REX.B`
        //    decoding (matching `apply_cr0_write`, which requires `PG = 1` in the written value).
        stack_pin_init!(let local_apic = LocalApicState::init());
        vmcb.save.cpl = 0;
        vmcb.save.cr0 = X86_CR0_PE | X86_CR0_ET | X86_CR0_TS;
        vmcb.save.cr4 = X86_CR4_PAE;
        vmcb.control.exit_code = ExitCode::CR0_WRITE;
        vmcb.control.int_state = INT_STATE_INTERRUPT_SHADOW;
        gs.r8 = X86_CR0_PE | X86_CR0_ET | X86_CR0_TS | X86_CR0_WP | X86_CR0_PG;
        vmcb.save.rip = 0x1100;
        vmcb.control.next_rip = 0x1104;
        let flush_cr0 = unwrap_ok!(complete_cr_write_fallback(
            &mut vmcb,
            &gs,
            &gpa,
            &local_apic,
            TargetCr::Cr0
        ));
        expect_true!(flush_cr0);
        expect_eq!(vmcb.save.cr0, gs.r8);
        expect_eq!(vmcb.save.rip, 0x1104);
        expect_eq!(vmcb.control.int_state & INT_STATE_INTERRUPT_SHADOW, 0);

        // `MOV CR0, RAX` ending right before unmapped page `0x2000` succeeds without walking
        // page 2.
        vmcb.save.cr0 = X86_CR0_PE | X86_CR0_ET;
        vmcb.save.rax = X86_CR0_PE | X86_CR0_ET | X86_CR0_WP | X86_CR0_PG;
        vmcb.save.rip = 0x1ffd;
        vmcb.control.next_rip = 0x2000;
        let flush_edge = unwrap_ok!(complete_cr_write_fallback(
            &mut vmcb,
            &gs,
            &gpa,
            &local_apic,
            TargetCr::Cr0
        ));
        expect_true!(flush_edge);
        expect_eq!(vmcb.save.cr0, vmcb.save.rax);
        expect_eq!(vmcb.save.rip, 0x2000);

        // Cross-page CR write crossing into unmapped page `0x2000` propagates `NOT_FOUND`.
        vmcb.save.cr0 = X86_CR0_PE | X86_CR0_ET;
        vmcb.save.rip = 0x1ffe;
        vmcb.control.next_rip = 0x2002;
        expect_err!(
            complete_cr_write_fallback(&mut vmcb, &gs, &gpa, &local_apic, TargetCr::Cr0),
            Status::NOT_FOUND
        );
        expect_eq!(vmcb.save.cr0, X86_CR0_PE | X86_CR0_ET);
        expect_eq!(vmcb.save.rip, 0x1ffe);

        // `CLTS` clears `CR0.TS` without requesting a TLB flush.
        vmcb.save.cr0 = X86_CR0_PE | X86_CR0_ET | X86_CR0_TS;
        vmcb.save.rip = 0x1110;
        vmcb.control.next_rip = 0x1112;
        let flush_clts = unwrap_ok!(complete_cr_write_fallback(
            &mut vmcb,
            &gs,
            &gpa,
            &local_apic,
            TargetCr::Cr0
        ));
        expect_false!(flush_clts);
        expect_eq!(vmcb.save.cr0 & X86_CR0_TS, 0);
        expect_eq!(vmcb.save.rip, 0x1112);

        // `MOV CR4, R15` enabling `CR4.PGE` requests a TLB flush.
        vmcb.control.exit_code = ExitCode::CR4_WRITE;
        gs.r15 = X86_CR4_PAE | X86_CR4_PGE;
        vmcb.save.rip = 0x1120;
        vmcb.control.next_rip = 0x1124;
        let flush_cr4 = unwrap_ok!(complete_cr_write_fallback(
            &mut vmcb,
            &gs,
            &gpa,
            &local_apic,
            TargetCr::Cr4
        ));
        expect_true!(flush_cr4);
        expect_eq!(vmcb.save.cr4, gs.r15);
        expect_eq!(vmcb.save.rip, 0x1124);

        // `next_rip` mismatch (short, longer than decoded, zero, or >15 B) catches concurrent
        // guest code modification.
        vmcb.control.exit_code = ExitCode::CR0_WRITE;
        vmcb.save.cr0 = X86_CR0_PE | X86_CR0_ET;
        vmcb.save.rip = 0x1100;
        for bad_next_rip in [0x1103u64, 0x1105, 0x1100, 0x1110] {
            vmcb.control.next_rip = bad_next_rip;
            expect_err!(
                complete_cr_write_fallback(&mut vmcb, &gs, &gpa, &local_apic, TargetCr::Cr0),
                Status::IO_DATA_INTEGRITY
            );
            expect_eq!(vmcb.save.cr0, X86_CR0_PE | X86_CR0_ET);
            expect_eq!(vmcb.save.rip, 0x1100);
        }

        // Non-64-bit (`!CS.L`) mode wraps `next_rip` modulo 2^32 and rejects nonzero upper 32 bits.
        vmcb.save.cs.attrib = 0;
        vmcb.save.cs.base = 0x1112;
        vmcb.save.cr0 = X86_CR0_PE | X86_CR0_ET | X86_CR0_TS;
        vmcb.save.rip = 0xffff_fffe;
        vmcb.control.next_rip = 0;
        let flush_32 = unwrap_ok!(complete_cr_write_fallback(
            &mut vmcb,
            &gs,
            &gpa,
            &local_apic,
            TargetCr::Cr0
        ));
        expect_false!(flush_32);
        expect_eq!(vmcb.save.cr0 & X86_CR0_TS, 0);
        expect_eq!(vmcb.save.rip, 0);

        vmcb.save.cr0 = X86_CR0_PE | X86_CR0_ET | X86_CR0_TS;
        vmcb.save.rip = 0xffff_fffe;
        vmcb.control.next_rip = 0x1_0000_0000;
        expect_err!(
            complete_cr_write_fallback(&mut vmcb, &gs, &gpa, &local_apic, TargetCr::Cr0),
            Status::IO_DATA_INTEGRITY
        );
        expect_eq!(vmcb.save.cr0 & X86_CR0_TS, X86_CR0_TS);
        expect_eq!(vmcb.save.rip, 0xffff_fffe);
        vmcb.save.cs.attrib = SEG_ATTRIB_L;
        vmcb.save.cs.base = 0;

        // `CPL != 0` injects `#GP(0)` without advancing RIP.
        vmcb.save.cpl = 3;
        vmcb.save.rip = 0x1100;
        vmcb.control.next_rip = 0x1104;
        expect_false!(unwrap_ok!(complete_cr_write_fallback(
            &mut vmcb,
            &gs,
            &gpa,
            &local_apic,
            TargetCr::Cr0
        )));
        expect_eq!(vmcb.save.rip, 0x1100);
        expect_eq!(
            unwrap_some!(unwrap_ok!(local_apic.pop_next_interrupt())),
            X86_INT_GP_FAULT.0 as u32
        );

        // 6. `dispatch_cr_write` without Decode Assists defers at CPL 0 and injects `#GP(0)` at
        //    CPL 3 for both `CR0_WRITE` and `CR4_WRITE`.
        for target_cr in [TargetCr::Cr0, TargetCr::Cr4] {
            vmcb.save.cpl = 0;
            vmcb.save.rip = 0x1100;
            // SAFETY: Returns `DecodeCrWrite` immediately without blocking, re-enabling
            // interrupts, clearing `blocking_disallowed`, or leaking
            // spinlock/`ChainLockTransaction` guards.
            let act = unwrap_ok!(unsafe {
                with_vmcb(&mut vmcb, |auto| {
                    dispatch_cr_write(auto, &gs, &local_apic, target_cr, false)
                })
            });
            expect_true!(matches!(act, VmExitAction::DecodeCrWrite(v) if v == target_cr));
            expect_eq!(vmcb.save.rip, 0x1100);

            vmcb.save.cpl = 3;
            // SAFETY: `inject_gp_fault` acquires and drops an IRQ-safe spinlock without blocking,
            // re-enabling interrupts, clearing `blocking_disallowed`, or leaking guards.
            let gp_act = unwrap_ok!(unsafe {
                with_vmcb(&mut vmcb, |auto| {
                    dispatch_cr_write(auto, &gs, &local_apic, target_cr, false)
                })
            });
            expect_true!(matches!(gp_act, VmExitAction::Continue));
            expect_eq!(vmcb.save.rip, 0x1100);
            expect_eq!(
                unwrap_some!(unwrap_ok!(local_apic.pop_next_interrupt())),
                X86_INT_GP_FAULT.0 as u32
            );
        }
    }
}
