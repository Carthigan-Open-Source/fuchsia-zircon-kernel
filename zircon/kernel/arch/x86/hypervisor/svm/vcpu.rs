// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! AMD SVM virtual CPU implementation (`SvmVcpu`).

use boot_options::BootOptions;
use core::cell::UnsafeCell;
use core::mem::{MaybeUninit, align_of, offset_of, size_of};
use core::ptr::NonNull;
use core::sync::atomic::Ordering;
use kalloc::prelude::*;
use pin_init::{Init, init};
use zr::static_assert;
use zx_status::Status;
use zx_types::{zx_port_packet_t, zx_vaddr_t, zx_vcpu_io_t, zx_vcpu_state_t};

use super::super::common::local_apic::{LocalApicState, LockedVcpuInterruptBitmap};
use super::super::common::pv::pv_clock_update_system_time;
use super::super::common::regs::{apply_user_rflags, read_user_rflags, write_io_rax};
use super::super::common::vcpu_common::mitigate_spectre_v2_return_to_host;
use super::super::common::xcr::{
    ExtendedRegisterState, init_extended_register_state, load_extended_registers,
    save_extended_registers,
};
use super::super::vcpu::{Vcpu, VcpuCallbackPtr};
use super::cpu_state::{SvmVcpuAsid, assign_asid, host_vmcb_pa};
use super::guest::SvmGuestState;
use super::state::SvmState;
use super::vmcb::{
    AutoVmcb, EventInj, ExitCode, INT_STATE_INTERRUPT_SHADOW, INTERCEPT_CR0_WRITE,
    INTERCEPT_CR4_WRITE, INTERCEPT_MISC1_CPUID, INTERCEPT_MISC1_HLT, INTERCEPT_MISC1_INTR,
    INTERCEPT_MISC1_INVD, INTERCEPT_MISC1_INVLPGA, INTERCEPT_MISC1_IOIO_PROT, INTERCEPT_MISC1_IRET,
    INTERCEPT_MISC1_MSR_PROT, INTERCEPT_MISC1_NMI, INTERCEPT_MISC1_PAUSE, INTERCEPT_MISC1_SHUTDOWN,
    INTERCEPT_MISC2_CLGI, INTERCEPT_MISC2_MONITOR, INTERCEPT_MISC2_MWAIT, INTERCEPT_MISC2_RDPRU,
    INTERCEPT_MISC2_SKINIT, INTERCEPT_MISC2_STGI, INTERCEPT_MISC2_VMLOAD, INTERCEPT_MISC2_VMMCALL,
    INTERCEPT_MISC2_VMRUN, INTERCEPT_MISC2_VMSAVE, INTERCEPT_MISC2_XSETBV, INTERCEPT_MISC3_INVLPGB,
    INTERCEPT_MISC3_INVLPGB_ILLEGAL, INTERCEPT_MISC3_TLBSYNC, IntCtl, NESTED_CTL_NP_ENABLE,
    SEG_ATTRIB_DATA_DEFAULT, SEG_ATTRIB_L, SEG_ATTRIB_P, SEG_ATTRIB_S, SEG_ATTRIB_TSS_BUSY,
    SEG_ATTRIB_TYPE_A, SEG_ATTRIB_TYPE_CODE, SEG_ATTRIB_TYPE_W, Segment, TlbControl, Vmcb,
    intercept_dr_read, intercept_dr_write, intercept_exception,
};
use super::vmexit::{
    VmExitAction, complete_cr_write_fallback, complete_npf_trap_fallback, vmexit_handler,
};
use crate::arch_rs::x86::feature::{
    X86_FEATURE_FSGSBASE, X86_FEATURE_INVLPGB, X86_FEATURE_RDTSCP, X86_FEATURE_SVM_PAUSE_FILTER,
    X86_FEATURE_SVM_PAUSE_FILTER_THRESHOLD, X86_FEATURE_SVM_VNMI, x86_feature_test,
};
use crate::arch_rs::x86::interrupts::{
    X86_INT_ALIGNMENT_CHECK, X86_INT_BREAKPOINT, X86_INT_DEBUG, X86_INT_GP_FAULT,
    X86_INT_INVALID_TSS, X86_INT_NMI, X86_INT_OVERFLOW, X86_INT_PAGE_FAULT, X86_INT_PLATFORM_BASE,
    X86_INT_SEGMENT_NOT_PRESENT, X86_INT_STACK_FAULT, X86_INT_VIRT,
};
use crate::arch_rs::x86::registers::{
    HW_DEBUG_REGISTERS_COUNT, X86_CR0_ET, X86_CR0_PE, X86_CR0_PG, X86_CR0_WP, X86_CR4_FSGSBASE,
    X86_CR4_OSFXSR, X86_CR4_OSXSAVE, X86_CR4_PAE, X86_CR4_PGE, X86_DR6_MASK, X86_DR6_USER_MASK,
    X86_EFER_LMA, X86_EFER_LME, X86_EFER_NXE, X86_EFER_SCE, X86_EFER_SVME, X86_FLAGS_IF,
    X86_FLAGS_RESERVED_ONES, X86_FLAGS_TF, X86_MSR_IA32_EFER, X86_MSR_IA32_PAT,
    X86_MSR_IA32_TSC_AUX, disable_debug_state, read_hw_dr0_dr3, write_debug_status,
    write_hw_dr0_dr3, xsave_supported,
};
use crate::arch_rs::x86::thread::{debug_restore_state, track_debug_state};
use crate::arch_rs::x86::x86::{read_msr, write_msr};
use crate::hypervisor::ktrace::ktrace_vcpu_enter;
use crate::hypervisor::page::PagePtr;
use crate::kconcurrent::{
    ChainLockProof, NO_IRQ_SAVE_OPTION, clt_tag, single_chain_lock_guard_owned,
};
use crate::kernel::deferred_deleter::{DeferredDeleteGuard, DeferredDeleteScope, drain_current};
use crate::kernel::mp::INVALID_CPU;
use crate::kernel::thread::{MigrateFn, MigrateStage, Thread};
use crate::kernel::types::PAddr;

/// Pause intercept filter count (matches KVM empirical defaults for spinlock backoff).
const SVM_PAUSE_FILTER_COUNT: u16 = 3000;
/// Pause intercept filter cycle threshold (matches KVM empirical defaults).
const SVM_PAUSE_FILTER_THRESH: u16 = 128;

/// Architectural reset value of `DR7` (bit 10 reserved-1, all breakpoints disabled).
const DR7_RESET_VALUE: u64 = 1 << 10;

/// Debug registers intercepted until the guest first accesses them (lazy per-VCPU `DR0..DR3`
/// switching): `DR0..=DR3` reads and writes, `DR7` writes, and `DR5` writes (which alias `DR7`
/// when `CR4.DE == 0`).
pub(super) const INTERCEPT_DR_LAZY_MASK: u32 = intercept_dr_read(0)
    | intercept_dr_read(1)
    | intercept_dr_read(2)
    | intercept_dr_read(3)
    | intercept_dr_write(0)
    | intercept_dr_write(1)
    | intercept_dr_write(2)
    | intercept_dr_write(3)
    | intercept_dr_write(5)
    | intercept_dr_write(7);

/// Exception vectors temporarily intercepted during a single-step `VMRUN` for software NMI `IRET`
/// completion when hardware `VNMI` is unavailable: `#DB` (post-`IRET` single-step trap or
/// pre-`IRET` execution breakpoint) plus all exceptions `IRET` itself can raise (`#TS`, `#NP`,
/// `#SS`, `#GP`, `#PF`, `#AC`) so synthetic `RFLAGS.TF = 1` is never pushed onto a guest fault
/// frame.
pub(super) const NMI_IRET_STEP_EXCP_MASK: u32 = intercept_exception(X86_INT_DEBUG.0)
    | intercept_exception(X86_INT_INVALID_TSS.0)
    | intercept_exception(X86_INT_SEGMENT_NOT_PRESENT.0)
    | intercept_exception(X86_INT_STACK_FAULT.0)
    | intercept_exception(X86_INT_GP_FAULT.0)
    | intercept_exception(X86_INT_PAGE_FAULT.0)
    | intercept_exception(X86_INT_ALIGNMENT_CHECK.0);

/// Non-conforming, readable, accessed, present code segment attributes in SVM compact format.
const SEG_ATTRIB_CODE_DEFAULT: u16 =
    SEG_ATTRIB_TYPE_A | SEG_ATTRIB_TYPE_W | SEG_ATTRIB_TYPE_CODE | SEG_ATTRIB_S | SEG_ATTRIB_P;

/// Snapshot of guest single-step and sticky `DR6` status bits saved when
/// `arm_deferred_nmi_window` forces `RFLAGS.TF = 1` across an intercepted `IRET` on non-`VNMI`
/// CPUs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ForcedIretStep {
    /// Whether the guest already had `RFLAGS.TF == 1` prior to forcing synthetic single-stepping.
    pub(super) saved_tf: bool,
    /// Pre-existing sticky `DR6` user status bits (`VMCB.save.dr6 & X86_DR6_USER_MASK`) cleared
    /// before `VMRUN` so `complete_nmi_iret_step` observes only newly raised `#DB` causes and
    /// merged back into `VMCB.save.dr6` on every exit path.
    pub(super) saved_dr6_user: u16,
}

static_assert!(X86_DR6_USER_MASK <= u16::MAX as u64);

/// Software NMI masking phase used when hardware Virtual NMI (`VNMI`) is unavailable.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum NmiState {
    /// No NMI is currently being serviced; an NMI may be injected immediately.
    #[default]
    Unmasked,
    /// An NMI has been injected and the guest has not yet reached `IRET` (`INTERCEPT_MISC1_IRET`
    /// is armed).
    Masked,
    /// `ExitCode::IRET` intercepted `IRET` at `iret_rip` and cleared `INTERCEPT_MISC1_IRET` so the
    /// guest can execute `IRET` natively on the next `VMRUN`. NMI injection remains deferred until
    /// `IRET` completes (`guest_rip != iret_rip` or post-`IRET` `ExitCode::EXCP_DB`). When a
    /// pending NMI is latched before `IRET` completes, `forced_step` is `Some(...)` (capturing
    /// pre-existing `RFLAGS.TF` and sticky `DR6` user status bits) and [`NMI_IRET_STEP_EXCP_MASK`]
    /// (`#DB` plus `IRET`-fault vectors `#TS`/`#NP`/`#SS`/`#GP`/`#PF`/`#AC`) regains control
    /// immediately after `IRET` or before any faulting `IRET` pushes synthetic `TF = 1`.
    CompletingIret { iret_rip: u64, forced_step: Option<ForcedIretStep> },
}

/// Software NMI masking and pending-latch state used when hardware Virtual NMI (`VNMI`) is
/// unavailable.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct SoftwareNmiState {
    pub(super) state: NmiState,
    /// Latched NMI deferred while `state != NmiState::Unmasked` (or while `event_inj` is
    /// occupied). Stored here rather than re-tracking into `interrupt_tracker` so a deferred NMI
    /// never starves lower-priority `#GP(0)`/`#UD` exceptions or busy-spins `HLT`.
    pub(super) pending: bool,
}

/// Compact 1-byte discriminant backing [`NmiState`] persisted across `SvmVcpu::enter` iterations.
///
/// `ForcedIretStep` is never persisted because `complete_nmi_iret_step` clears it on every exit
/// path and `svm_maybe_interrupt` arms it only after all fallible operations succeed.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum NmiPhase {
    #[default]
    Unmasked = 0,
    Masked = 1,
    CompletingIret = 2,
}

/// Increments the guest statistic `$name` of the current CPU.
macro_rules! guest_stats_inc {
    ($name:ident) => {
        // Relaxed, as the statistics are independent counters that do not synchronize any other
        // memory.
        $crate::kernel::percpu::PerCpu::get_current()
            .gstats
            .$name
            .fetch_add(1, core::sync::atomic::Ordering::Relaxed)
    };
}

/// Initializes a freshly zeroed [`Vmcb`] and [`SvmState`] for either the BSP (64-bit long mode)
/// or an AP (16-bit real mode).
///
/// # Safety
///
/// - `extended_register_init` must have completed on every online CPU (establishing
///   `CR4.OSXSAVE == 1` on each CPU when `xsave_supported()` is true), and CPL must be 0.
/// - `extended_register_state` must be zeroed on entry so [`init_extended_register_state`]
///   populates a valid XSAVE/FXSAVE image (an all-zeroes buffer faults `#GP(0)` on `xrstors`).
///
/// # Postconditions
///
/// `vmcb_init` only stores `vmcb_pa`, `iopm_pa`, `msrpm_pa`, and `npt_pml4` as integer fields in
/// `svm_state` and `vmcb`; before executing `VMRUN` on the initialized VMCB, the caller must have
/// passed the 4-KiB-aligned physical address of `vmcb` together with valid 4-KiB-aligned
/// guest-owned `iopm_pa`, `msrpm_pa`, and `npt_pml4` pages that remain live for the VCPU's
/// lifetime.
#[expect(
    clippy::too_many_arguments,
    reason = "initializes VMCB control/save areas, SvmState, and XSAVE image in one pass"
)]
unsafe fn vmcb_init(
    vmcb: &mut Vmcb,
    vmcb_pa: PAddr,
    is_base_processor: bool,
    entry: usize,
    iopm_pa: PAddr,
    msrpm_pa: PAddr,
    npt_pml4: PAddr,
    svm_state: &mut SvmState,
    extended_register_state: &mut ExtendedRegisterState,
) {
    // Control area: intercept `CR0` writes (required so AMD Decode Assists, when available,
    // populates `EXITINFO1` for `MOV CR0`, whereas `CR0_SEL_WRITE` leaves `EXITINFO1 == 0`) and
    // `CR4` writes, lazy `DR0..DR3`/`DR5`/`DR7` accesses (so guests cannot observe stale host
    // `DR0..DR3` or clobber host debug state), `INVD` (preventing guests from discarding dirty
    // host cache lines), `RDPRU` (hidden from guest CPUID), external/NMI/hypervisor/I/O/MSR
    // events, and all SVM instructions (since `EFER.SVME` must remain set in `VMCB.save.efer`).
    // Keep `intercept_exceptions = 0` so guest exceptions are delivered natively via the guest
    // IDT.
    vmcb.control.intercept_cr = INTERCEPT_CR0_WRITE | INTERCEPT_CR4_WRITE;
    vmcb.control.intercept_dr = INTERCEPT_DR_LAZY_MASK;
    vmcb.control.intercept_exceptions = 0;
    vmcb.control.intercept_misc1 = INTERCEPT_MISC1_INTR
        | INTERCEPT_MISC1_NMI
        | INTERCEPT_MISC1_CPUID
        | INTERCEPT_MISC1_INVD
        | INTERCEPT_MISC1_PAUSE
        | INTERCEPT_MISC1_HLT
        | INTERCEPT_MISC1_INVLPGA
        | INTERCEPT_MISC1_IOIO_PROT
        | INTERCEPT_MISC1_MSR_PROT
        | INTERCEPT_MISC1_SHUTDOWN;
    vmcb.control.intercept_misc2 = INTERCEPT_MISC2_VMRUN
        | INTERCEPT_MISC2_VMMCALL
        | INTERCEPT_MISC2_VMLOAD
        | INTERCEPT_MISC2_VMSAVE
        | INTERCEPT_MISC2_STGI
        | INTERCEPT_MISC2_CLGI
        | INTERCEPT_MISC2_SKINIT
        | INTERCEPT_MISC2_MONITOR
        | INTERCEPT_MISC2_MWAIT
        | INTERCEPT_MISC2_XSETBV
        | INTERCEPT_MISC2_RDPRU;
    vmcb.control.intercept_misc3 = if x86_feature_test(X86_FEATURE_INVLPGB) {
        INTERCEPT_MISC3_INVLPGB | INTERCEPT_MISC3_INVLPGB_ILLEGAL | INTERCEPT_MISC3_TLBSYNC
    } else {
        0
    };

    if x86_feature_test(X86_FEATURE_SVM_PAUSE_FILTER) {
        vmcb.control.pause_filter_count = SVM_PAUSE_FILTER_COUNT;
    }
    if x86_feature_test(X86_FEATURE_SVM_PAUSE_FILTER_THRESHOLD) {
        vmcb.control.pause_filter_thresh = SVM_PAUSE_FILTER_THRESH;
    }

    vmcb.control.iopm_base_pa = iopm_pa.0 as u64;
    vmcb.control.msrpm_base_pa = msrpm_pa.0 as u64;
    vmcb.control.tsc_offset = 0;
    vmcb.control.guest_asid = 0; // Populated by `assign_asid` before every `VMRUN`.
    vmcb.control.tlb_control = TlbControl::DO_NOTHING;

    // Virtualize guest RFLAGS.IF and CR8/V_TPR via `V_INTR_MASKING = 1` so guest `CR8` cannot
    // mask host interrupts. `svm_enter_asm` sets host `RFLAGS.IF = 1` under `GIF = 0` so physical
    // `INTR` remains unmasked during `VMRUN`. Enable hardware Virtual NMI (`V_NMI_ENABLE`) when
    // supported so the CPU tracks NMI masking natively across `IRET`.
    let mut int_ctl = IntCtl::default();
    int_ctl.set_v_intr_masking(true);
    if x86_feature_test(X86_FEATURE_SVM_VNMI) {
        int_ctl.0 |= IntCtl::V_NMI_ENABLE;
    }
    vmcb.control.int_ctl = int_ctl;
    vmcb.control.int_state = 0;

    vmcb.control.nested_ctl = NESTED_CTL_NP_ENABLE;
    vmcb.control.n_cr3 = npt_pml4.0 as u64;
    vmcb.control.event_inj = EventInj::NONE;
    vmcb.control.clean = 0;

    // State save area: control registers and EFER.
    // Match Intel VMX's guest-visible `CR0_READ_SHADOW` (`ET | WP`, omitting `CR0.NE`). Unlike VMX
    // (`IA32_VMX_CR0_FIXED0`), AMD SVM permits `CR0.NE = 0` in `VMCB.save.cr0`, so guests start
    // with identical initial CR0 (`0x80010011` on BSP) and can exercise `0 -> 1` transitions.
    let mut cr0 = X86_CR0_ET | X86_CR0_WP;
    if is_base_processor {
        cr0 |= X86_CR0_PE | X86_CR0_PG;
    }
    vmcb.save.cr0 = cr0;
    vmcb.save.cr3 = 0;

    // Never set `X86_CR4_VMXE` on AMD (reserved bit -> `VMEXIT_INVALID`).
    let mut cr4 = X86_CR4_OSFXSR;
    if x86_feature_test(X86_FEATURE_FSGSBASE) {
        cr4 |= X86_CR4_FSGSBASE;
    }
    if xsave_supported() {
        cr4 |= X86_CR4_OSXSAVE;
    }
    if is_base_processor {
        cr4 |= X86_CR4_PAE | X86_CR4_PGE;
    }
    vmcb.save.cr4 = cr4;

    // SAFETY: `IA32_PAT` and `IA32_EFER` are architecturally present on all x86-64 CPUs, and
    // reading them at CPL 0 has no side effects.
    let (host_pat, host_efer) =
        unsafe { (read_msr(X86_MSR_IA32_PAT), read_msr(X86_MSR_IA32_EFER)) };
    vmcb.save.g_pat = host_pat;

    // `EFER.SVME` must remain set in `VMCB.save.efer` (AMD APM Vol. 2, Section 15.5.1).
    let mut guest_efer =
        (host_efer & (X86_EFER_SCE | X86_EFER_LME | X86_EFER_LMA | X86_EFER_NXE)) | X86_EFER_SVME;
    if !is_base_processor {
        guest_efer &= !(X86_EFER_LME | X86_EFER_LMA);
    }
    vmcb.save.efer = guest_efer;

    // Segment registers in compact 12-bit SVM attribute format.
    let data_seg = Segment { selector: 0, attrib: SEG_ATTRIB_DATA_DEFAULT, limit: 0xffff, base: 0 };
    vmcb.save.es = data_seg;
    vmcb.save.ss = data_seg;
    vmcb.save.ds = data_seg;
    vmcb.save.fs = data_seg;
    vmcb.save.gs = data_seg;

    if is_base_processor {
        vmcb.save.cs = Segment {
            selector: 0,
            attrib: SEG_ATTRIB_CODE_DEFAULT | SEG_ATTRIB_L,
            limit: 0xffff,
            base: 0,
        };
        vmcb.save.rip = entry as u64;
    } else {
        // APs start in 16-bit real mode with entry specified via CS:0.
        vmcb.save.cs = Segment {
            selector: (entry >> 4) as u16,
            attrib: SEG_ATTRIB_CODE_DEFAULT,
            limit: 0xffff,
            base: entry as u64,
        };
        vmcb.save.rip = 0;
    }

    vmcb.save.tr =
        Segment { selector: 0, attrib: SEG_ATTRIB_TSS_BUSY | SEG_ATTRIB_P, limit: 0xffff, base: 0 };
    vmcb.save.ldtr =
        Segment { selector: 0, attrib: SEG_ATTRIB_TYPE_W | SEG_ATTRIB_P, limit: 0xffff, base: 0 };
    vmcb.save.gdtr = Segment { selector: 0, attrib: 0, limit: 0xffff, base: 0 };
    vmcb.save.idtr = Segment { selector: 0, attrib: 0, limit: 0xffff, base: 0 };

    vmcb.save.cpl = 0;
    vmcb.save.dr6 = X86_DR6_MASK;
    vmcb.save.dr7 = DR7_RESET_VALUE;
    vmcb.save.rflags = X86_FLAGS_RESERVED_ONES;
    vmcb.save.rsp = 0;
    vmcb.save.rax = 0;

    svm_state.guest_state.vmcb_pa = vmcb_pa.0 as u64;
    // SAFETY: Caller guarantees `extended_register_init` has completed on every online CPU
    // (establishing `CR4.OSXSAVE == 1` on each CPU when `xsave_supported()` is true), CPL is 0,
    // and `extended_register_state` is zeroed.
    if let Some((host_xcr0, guest_xcr0)) =
        unsafe { init_extended_register_state(extended_register_state) }
    {
        svm_state.host_state.xcr0 = host_xcr0;
        svm_state.guest_state.xcr0 = guest_xcr0;
    }
}

/// Arms the software NMI exit window for a deferred NMI when hardware `VNMI` is unavailable.
///
/// While `nmi_state` is [`NmiState::CompletingIret`], the intercepted `IRET` has not yet executed:
/// instead of re-arming `INTERCEPT_MISC1_IRET` (which would trap before `IRET` again), snapshot
/// pre-existing `RFLAGS.TF` and sticky `DR6` user status bits, clear sticky `DR6` user status
/// bits, force single-stepping (`RFLAGS.TF = 1`), and intercept [`NMI_IRET_STEP_EXCP_MASK`] (`#DB`
/// plus `IRET`-fault vectors `#TS`/`#NP`/`#SS`/`#GP`/`#PF`/`#AC`) so the guest executes `IRET`
/// natively and immediately exits after `IRET` (or before any faulting `IRET` pushes synthetic
/// `TF = 1`).
///
/// While `nmi_state` is [`NmiState::Unmasked`], delivery is deferred solely by
/// [`INT_STATE_INTERRUPT_SHADOW`] (`STI` / `MOV SS`): arm `VINTR` so hardware exits after the
/// 1-instruction shadow finishes when `RFLAGS.IF == 1` (plus `INTERCEPT_MISC1_IRET` when
/// `RFLAGS.IF == 0`).
fn arm_deferred_nmi_window(vmcb: &mut AutoVmcb, nmi_state: &mut NmiState) {
    match *nmi_state {
        NmiState::CompletingIret { iret_rip, forced_step } => {
            let raw = vmcb.vmcb_mut();
            let step = forced_step.unwrap_or_else(|| {
                let saved_tf = (raw.save.rflags & X86_FLAGS_TF) != 0;
                let saved_dr6_user = (raw.save.dr6 & X86_DR6_USER_MASK) as u16;
                raw.save.dr6 &= !X86_DR6_USER_MASK;
                ForcedIretStep { saved_tf, saved_dr6_user }
            });
            raw.save.rflags |= X86_FLAGS_TF;
            raw.control.intercept_exceptions |= NMI_IRET_STEP_EXCP_MASK;
            *nmi_state = NmiState::CompletingIret { iret_rip, forced_step: Some(step) };
        }
        NmiState::Masked => {
            vmcb.vmcb_mut().control.intercept_misc1 |= INTERCEPT_MISC1_IRET;
        }
        NmiState::Unmasked => {
            if (vmcb.vmcb().save.rflags & X86_FLAGS_IF) == 0 {
                vmcb.vmcb_mut().control.intercept_misc1 |= INTERCEPT_MISC1_IRET;
            }
            vmcb.interrupt_window_exiting(true);
        }
    }
}

/// Pops the highest-priority pending non-NMI exception vector (`< X86_INT_PLATFORM_BASE`,
/// excluding `X86_INT_NMI`) while already holding the interrupt tracker lock, rejecting reserved
/// vectors in `(X86_INT_VIRT, X86_INT_PLATFORM_BASE)`.
#[inline]
fn pop_pending_exception_locked(
    bm: &mut LockedVcpuInterruptBitmap<'_>,
) -> Result<Option<u32>, Status> {
    const NMI: u32 = X86_INT_NMI.0 as u32;
    const VIRT: u32 = X86_INT_VIRT.0 as u32;
    const PLATFORM_BASE: u32 = X86_INT_PLATFORM_BASE.0 as u32;

    let Some(vector) = bm.pop_in_range(NMI + 1, PLATFORM_BASE).or_else(|| bm.pop_in_range(0, NMI))
    else {
        return Ok(None);
    };
    if vector > VIRT {
        core::hint::cold_path();
        return Err(Status::NOT_SUPPORTED);
    }
    Ok(Some(vector))
}

/// VMCB and software-NMI mutations computed under a single `interrupt_tracker` lock acquisition.
#[derive(Default)]
struct InterruptPlan {
    inject_vector: Option<u32>,
    arm_vintr: bool,
    latch_vnmi: bool,
    sw_nmi_injected: bool,
    sw_nmi_deferred: bool,
}

/// Injects a pending NMI, external interrupt, or exception into the guest VMCB, or arms the
/// corresponding SVM intercept window (`V_IRQ` + `INTERCEPT_VINTR`, hardware `IntCtl::V_NMI`, or
/// software `INTERCEPT_IRET` / post-`IRET` single-step / shadow `VINTR` for NMI).
///
/// Executes in bounded O(1) time under a single `interrupt_tracker` lock acquisition (popping
/// `X86_INT_NMI` at most once so a concurrent NMI flood cannot livelock with interrupts disabled),
/// checks pending synchronous exceptions (`< X86_INT_PLATFORM_BASE`) even when external interrupts
/// are masked (`RFLAGS.IF == 0` or interrupt shadow) or an NMI is deferred by interrupt shadow so
/// masked IRQs / shadow-deferred NMIs never starve `#GP(0)` / `#UD`, and arms `VINTR` whenever
/// an external interrupt remains queued across an NMI or event injection.
fn svm_maybe_interrupt(
    vmcb: &mut AutoVmcb,
    local_apic_state: &LocalApicState,
    nmi: &mut SoftwareNmiState,
    use_vnmi: bool,
) -> Result<(), Status> {
    const NMI: u32 = X86_INT_NMI.0 as u32;
    const PLATFORM_BASE: u32 = X86_INT_PLATFORM_BASE.0 as u32;
    const MAX_VECTOR: u32 = u8::MAX as u32 + 1;

    let raw = vmcb.vmcb();
    let event_inj_valid = raw.control.event_inj.is_valid();
    let int_ctl = raw.control.int_ctl.0;
    let interrupt_shadow = (raw.control.int_state & INT_STATE_INTERRUPT_SHADOW) != 0;
    let can_inject_external_int = (raw.save.rflags & X86_FLAGS_IF) != 0 && !interrupt_shadow;

    let (plan, status) = local_apic_state.interrupt_tracker.with_lock(|bm| {
        let mut plan = InterruptPlan::default();

        // When software NMI tracking has a latched pending NMI and NMIs are now unmasked with no
        // interrupt shadow and an empty `event_inj`, deliver it ahead of lower-priority interrupts
        // and exceptions.
        if !use_vnmi
            && nmi.pending
            && nmi.state == NmiState::Unmasked
            && !interrupt_shadow
            && !event_inj_valid
        {
            plan.inject_vector = Some(NMI);
            plan.sw_nmi_injected = true;
            LocalApicState::clear_lower_priority_exceptions_locked(bm);
            plan.arm_vintr = bm.pending_in_range(PLATFORM_BASE, MAX_VECTOR);
            return (plan, Ok(()));
        }

        if !bm.is_pending() {
            return (plan, Ok(()));
        }

        // 1. Check NMI at most once (O(1) bounded under concurrent `zx_vcpu_interrupt(vcpu, 2)`).
        if bm.try_pop(NMI) {
            if use_vnmi {
                // Architecturally x86 latches at most one pending NMI; coalesce into
                // `IntCtl::V_NMI` instead of re-tracking into `interrupt_tracker`.
                plan.latch_vnmi = true;
            } else if nmi.state == NmiState::Unmasked && !interrupt_shadow && !event_inj_valid {
                plan.inject_vector = Some(NMI);
                plan.sw_nmi_injected = true;
                LocalApicState::clear_lower_priority_exceptions_locked(bm);
                plan.arm_vintr = bm.pending_in_range(PLATFORM_BASE, MAX_VECTOR);
                return (plan, Ok(()));
            } else {
                // Defer/coalesce into `nmi.pending` instead of re-tracking into
                // `interrupt_tracker` so pending `#GP(0)`/`#UD` exceptions and external interrupts
                // are not starved and `HLT` inside an NMI handler does not busy-spin.
                plan.sw_nmi_deferred = true;
            }
        }

        // If an unmasked hardware `V_NMI` is newly or already latched with an empty `event_inj`
        // and no interrupt shadow, hardware will deliver it ahead of lower-priority interrupts and
        // exceptions on `VMRUN`. Still arm `VINTR` if an external IRQ is pending so it is not
        // stranded after the guest returns from the NMI handler via native `IRET`. (During
        // `INT_STATE_INTERRUPT_SHADOW`, hardware suppresses `V_NMI`, so fall through to inject any
        // queued fault without discarding it.)
        if use_vnmi
            && ((int_ctl & IntCtl::V_NMI) != 0 || plan.latch_vnmi)
            && (int_ctl & IntCtl::V_NMI_MASK) == 0
            && !interrupt_shadow
            && !event_inj_valid
        {
            LocalApicState::clear_lower_priority_exceptions_locked(bm);
            plan.arm_vintr = bm.pending_in_range(PLATFORM_BASE, MAX_VECTOR);
            return (plan, Ok(()));
        }

        // 2. Inspect non-NMI external interrupts (`[PLATFORM_BASE, 256)`) and synchronous
        //    exceptions (`< PLATFORM_BASE`, excluding NMI).
        if event_inj_valid {
            // Preserve any event already queued for re-injection from `EXITINTINFO`.
            plan.arm_vintr = bm.pending_in_range(PLATFORM_BASE, MAX_VECTOR);
            return (plan, Ok(()));
        }

        let ext_vector = if can_inject_external_int {
            bm.pop_in_range(PLATFORM_BASE, MAX_VECTOR)
        } else {
            // External interrupts are masked (`RFLAGS.IF == 0` or interrupt shadow): arm `VINTR`
            // if an external interrupt is queued while still draining any pending synchronous
            // exception (`#GP(0)` / `#UD`) so masked IRQs never starve exceptions.
            plan.arm_vintr = bm.pending_in_range(PLATFORM_BASE, MAX_VECTOR);
            None
        };
        let next_vector = match ext_vector {
            Some(v) => Some(v),
            None => match pop_pending_exception_locked(bm) {
                Ok(v) => v,
                Err(err) => return (plan, Err(err)),
            },
        };
        if let Some(vector) = next_vector {
            plan.inject_vector = Some(vector);
            LocalApicState::clear_lower_priority_exceptions_locked(bm);
            if ext_vector.is_some() {
                plan.arm_vintr = bm.pending_in_range(PLATFORM_BASE, MAX_VECTOR);
            }
        }
        (plan, Ok(()))
    });

    // Preserve any NMI already popped from `interrupt_tracker` before propagating a reserved-vector
    // error, while deferring `arm_deferred_nmi_window` until after `status?` so synthetic
    // `RFLAGS.TF = 1` and `NMI_IRET_STEP_EXCP_MASK` never leak on an error return.
    if plan.latch_vnmi {
        vmcb.vmcb_mut().control.int_ctl.0 |= IntCtl::V_NMI;
    }
    if plan.sw_nmi_deferred {
        nmi.pending = true;
    }
    status?;

    if plan.arm_vintr {
        vmcb.interrupt_window_exiting(true);
    }
    if let Some(vector) = plan.inject_vector {
        vmcb.issue_interrupt(vector);
    }
    if plan.sw_nmi_injected {
        nmi.pending = false;
        nmi.state = NmiState::Masked;
        vmcb.vmcb_mut().control.intercept_misc1 |= INTERCEPT_MISC1_IRET;
        if !plan.arm_vintr {
            vmcb.interrupt_window_exiting(false);
        }
        return Ok(());
    }

    if !use_vnmi {
        if vmcb.vmcb().control.event_inj.is_valid() {
            // Hardware delivers `event_inj` before executing `save.rip`, so an intercepted `IRET`
            // at `iret_rip` will not run on this `VMRUN`. Revert `CompletingIret` back to `Masked`
            // + `INTERCEPT_MISC1_IRET` so synthetic `TF = 1` is never pushed onto the injected
            // event's stack frame and NMIs remain masked until the handler executes `IRET`.
            if matches!(nmi.state, NmiState::CompletingIret { .. }) {
                nmi.state = NmiState::Masked;
                vmcb.vmcb_mut().control.intercept_misc1 |= INTERCEPT_MISC1_IRET;
            } else if nmi.pending {
                vmcb.vmcb_mut().control.intercept_misc1 |= INTERCEPT_MISC1_IRET;
            }
        } else if nmi.pending {
            arm_deferred_nmi_window(vmcb, &mut nmi.state);
        }
    }

    Ok(())
}

/// Completes interrupted event delivery recorded in `VMCB.control.exit_int_info`.
///
/// Always clears `exit_int_info`. Re-queues hardware interrupts, NMIs, and fault exceptions into
/// `VMCB.control.event_inj` (preserving hardware `V_NMI_MASK` when `use_vnmi` is true, or arming
/// software NMI `IRET` interception otherwise), while dropping `TYPE_SOFT_INT` (`INT n`) and
/// trap-class `#BP`/`#OF` when `VMCB.save.rip` was not advanced (`next_rip == 0 || next_rip ==
/// save.rip`), matching AMD APM Vol. 2 Section 15.7.2 / 15.33.1 so the guest cleanly re-executes
/// the instruction after `#NPF` resolution.
fn svm_complete_interrupts(vmcb: &mut AutoVmcb, nmi_state: &mut NmiState, use_vnmi: bool) {
    let raw = vmcb.vmcb_mut();
    let exit_code = raw.control.exit_code;
    if exit_code == ExitCode::INVALID
        || exit_code == ExitCode::BUSY
        || !raw.control.exit_int_info.is_valid()
    {
        return;
    }
    core::hint::cold_path();
    let reinj = raw.control.exit_int_info;
    raw.control.exit_int_info = EventInj::NONE;
    let event_type = reinj.event_type();
    if event_type == EventInj::TYPE_SOFT_INT {
        return;
    }
    if event_type == EventInj::TYPE_EXCEPTION
        && (reinj.vector() == X86_INT_BREAKPOINT.0 || reinj.vector() == X86_INT_OVERFLOW.0)
        && (raw.control.next_rip == 0 || raw.control.next_rip == raw.save.rip)
    {
        return;
    }
    raw.control.event_inj = reinj;
    if event_type == EventInj::TYPE_NMI {
        if use_vnmi {
            raw.control.int_ctl.0 |= IntCtl::V_NMI_MASK;
        } else {
            *nmi_state = NmiState::Masked;
            raw.control.intercept_misc1 |= INTERCEPT_MISC1_IRET;
        }
    }
}

/// Thread-owned mutable scalar and lazy-allocation SVM VCPU state stored behind
/// [`SvmVcpu::thread_state`].
///
/// Cold fields (`guest_dr`, software NMI fallback state) come first so they sit in the tail of
/// `Vcpu`'s cache line 0 (alongside `VcpuCommon` and `SvmVcpu::vmcb_page`), pushing hot per-entry
/// fields (`vcpu_asid`, `guest_tsc_aux`) into cache line 1+ away from cross-CPU `kick`/`interrupt`
/// writes to `VcpuCommon`.
#[repr(C)]
struct SvmThreadState {
    // Cold fields (24 bytes):
    guest_dr: Option<kalloc::Box<[u64; HW_DEBUG_REGISTERS_COUNT]>>,
    nmi_iret_rip: u64,
    nmi_phase: NmiPhase,
    nmi_pending: bool,
    // Hot per-entry fields (32 bytes, starting at offset 24):
    vcpu_asid: SvmVcpuAsid,
    guest_tsc_aux: u64,
}

impl SvmThreadState {
    const fn new() -> Self {
        Self {
            guest_dr: None,
            nmi_iret_rip: 0,
            nmi_phase: NmiPhase::Unmasked,
            nmi_pending: false,
            vcpu_asid: SvmVcpuAsid::new(),
            guest_tsc_aux: 0,
        }
    }

    #[inline]
    fn nmi_state(&self) -> SoftwareNmiState {
        let state = match self.nmi_phase {
            NmiPhase::Unmasked => NmiState::Unmasked,
            NmiPhase::Masked => NmiState::Masked,
            NmiPhase::CompletingIret => {
                NmiState::CompletingIret { iret_rip: self.nmi_iret_rip, forced_step: None }
            }
        };
        SoftwareNmiState { state, pending: self.nmi_pending }
    }

    #[inline]
    fn set_nmi_state(&mut self, nmi: SoftwareNmiState) {
        self.nmi_pending = nmi.pending;
        match nmi.state {
            NmiState::Unmasked => self.nmi_phase = NmiPhase::Unmasked,
            NmiState::Masked => self.nmi_phase = NmiPhase::Masked,
            NmiState::CompletingIret { iret_rip, forced_step } => {
                debug_assert!(forced_step.is_none());
                self.nmi_iret_rip = iret_rip;
                self.nmi_phase = NmiPhase::CompletingIret;
            }
        }
    }
}

/// AMD SVM-specific per-VCPU state stored inline inside [`Vcpu`]'s `VcpuStorage`.
///
/// Keeping [`VcpuCommon`] and the 64-byte-aligned `ExtendedRegisterState` on `Vcpu` keeps
/// `SvmVcpu` 8-byte aligned (224 bytes, matching `VmxVcpu`'s 224 bytes so `size_of::<Vcpu>()`
/// does not grow). Placing `vmcb_page` (16 B) and `thread_state`'s cold prefix (24 B) before
/// `thread_state.vcpu_asid` and `svm_state` fills the remainder of `Vcpu`'s 64-byte cache line 0
/// (`24 + 16 + 24 = 64`), isolating hot per-`VMRUN` fields from cross-CPU `VcpuCommon` atomic
/// writes (`kick` / `interrupt`). Guest `DR0..DR3` storage is allocated lazily on the first
/// intercepted debug register access (`guest_dr: Some(...)`). Unlike
/// [`VmxVcpu`](super::super::vmx::vcpu::VmxVcpu), an SVM VMCB is plain wired RAM with no per-CPU
/// hardware residency, so `SvmVcpu` requires neither a `context_switch_fn` nor hardware VMCB
/// migration nor a cross-CPU `Drop` IPI.
#[repr(C)]
pub(in super::super) struct SvmVcpu {
    // Safety invariant: Once initialized by `SvmVcpu::init`, owns an allocated 4-KiB wired VMCB
    // page accessed exclusively by the VCPU's thread while holding `VcpuInUseGuard`, or during
    // single-owner `finish_create` and `Drop`.
    vmcb_page: UnsafeCell<PagePtr<Vmcb>>,
    // Safety invariant: Accessed exclusively by the VCPU's thread while holding `VcpuInUseGuard`,
    // or during single-owner `finish_create` and `Drop`.
    thread_state: UnsafeCell<SvmThreadState>,
    // Safety invariant: Accessed exclusively by the VCPU's thread while holding `VcpuInUseGuard`,
    // or during single-owner `finish_create` and `Drop`.
    svm_state: UnsafeCell<SvmState>,
}

static_assert!(size_of::<SvmVcpu>() == 224);
static_assert!(align_of::<SvmVcpu>() == 8);

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<PagePtr<Vmcb>>();
    assert_send_sync::<SvmState>();
    assert_send_sync::<SvmThreadState>();
    assert_send_sync::<SvmVcpu>();
};

// SAFETY: `SvmVcpu` auto-implements `Send` from its fields (`PagePtr<Vmcb>`, `SvmState`, and
// `SvmThreadState` are all `Send`, asserted above), and cross-thread destruction via `Vcpu`'s
// `PinnedDrop::drop` frees `vmcb_page` (thread-safe PMM) and any lazily allocated `guest_dr` box
// (thread-safe kernel heap) after `Vcpu::teardown_shared` unregisters `migrate_fn`. For `Sync`,
// `SvmVcpu` exposes no safe `&self` methods that access its `UnsafeCell` fields (including on any
// standalone instance constructed via `SvmVcpu::init`): every `UnsafeCell` access occurs only
// under `VcpuCommon::enter_our_thread`'s `VcpuInUseGuard` exclusivity witness or during
// single-owner `finish_create`/`Drop`, and `SvmVcpu::migrate` projects only `Vcpu::common_ptr`
// without ever touching `SvmVcpu`.
unsafe impl Sync for SvmVcpu {}

/// Lazily allocates private guest `DR0..DR3` storage (initialized to zeroes) and clears
/// `VMCB.control.intercept_dr` so the next `VMRUN` loads `guest_dr` into hardware `DR0..DR3` and
/// executes the intercepted debug register instruction natively without advancing RIP.
///
/// Must be called with interrupts and preemption enabled (after `AutoVmcb` drops).
fn enable_guest_dr(
    vmcb: &mut Vmcb,
    guest_dr: &mut Option<kalloc::Box<[u64; HW_DEBUG_REGISTERS_COUNT]>>,
) -> Result<(), Status> {
    if guest_dr.is_none() {
        *guest_dr = Some(
            kalloc::Box::try_new([0u64; HW_DEBUG_REGISTERS_COUNT])
                .map_err(|_| Status::NO_MEMORY)?,
        );
    }
    vmcb.control.intercept_dr = 0;
    Ok(())
}

impl SvmVcpu {
    /// Byte offset within `SvmVcpu` where hot per-`VMRUN` fields (`vcpu_asid`, `guest_tsc_aux`,
    /// `svm_state`) begin; verified in [`Vcpu`](super::super::vcpu::Vcpu) to lie outside cache
    /// line 0.
    pub(in super::super) const HOT_FIELDS_OFFSET: usize =
        offset_of!(Self, thread_state) + offset_of!(SvmThreadState, vcpu_asid);

    /// Allocates the 4-KiB wired VMCB page and returns an in-place initializer for an `SvmVcpu`.
    ///
    /// # Safety-usable invariant
    ///
    /// - On `Ok(init)`, the initialized `SvmVcpu` owns an allocated, zero-initialized 4-KiB wired
    ///   `vmcb_page` whose physical address is non-zero, 4-KiB-aligned, and within the physmap.
    pub(in super::super) fn init() -> Result<impl Init<Self>, Status> {
        let mut vmcb_page: PagePtr<Vmcb> = PagePtr::new();
        vmcb_page.alloc()?;
        Ok(init!(Self {
            vmcb_page: UnsafeCell::new(vmcb_page),
            thread_state: UnsafeCell::new(SvmThreadState::new()),
            svm_state: UnsafeCell::new(SvmState::default()),
        }))
    }

    /// Initializes the VMCB and registers `thread`'s migrate callback.
    ///
    /// # Safety
    ///
    /// - `vcpu` must be pinned at its final address for the lifetime of the owning `Vcpu`, with no
    ///   `&mut` references created to the `Vcpu` or its `Guest` until `Vcpu::recycle` ->
    ///   `teardown_shared` completes; before dropping `vcpu`, the owning `Vcpu` must run
    ///   `Vcpu::teardown_shared`.
    /// - `vcpu_ptr` must be the root `UniquePtr` pointer for `vcpu` (non-null, properly aligned
    ///   for `Vcpu`, pointing to the start of `*vcpu` with provenance over the entire `Vcpu`).
    /// - `vcpu.svm()` must have been initialized by [`Self::init`] (so `vmcb_page` is allocated),
    ///   and this function must be called at most once before `vcpu` is published to any other
    ///   thread, with exclusive write access to `vcpu.svm()` (`vmcb_page` and `svm_state`) and to
    ///   `vcpu.extended_register_state()` (which must be zeroed on entry).
    /// - `svm_guest` must belong to `vcpu.common().guest()`, whose `SvmGuestState` keeps SVM
    ///   enabled on all online CPUs with allocated IOPM and MSRPM pages.
    /// - `thread` must be the live current thread matching `vcpu.common().thread` (not erased from
    ///   thread lists).
    /// - Must be called in a normal thread context (`!ints_disabled()`, `!blocking_disallowed()`,
    ///   no spinlocks, scheduler `queue_lock_`, or active `ChainLockTransaction` held), at CPL 0,
    ///   with `%gs.base` initialized to the calling CPU's `x86_percpu`, `extended_register_init`
    ///   completed on every online CPU (establishing `CR4.OSXSAVE == 1` on each CPU when
    ///   `xsave_supported()` is true), and `thread_lists_init` completed.
    pub(in super::super) unsafe fn finish_create(
        vcpu: &Vcpu,
        vcpu_ptr: *const Vcpu,
        svm_guest: &SvmGuestState,
        entry: zx_vaddr_t,
        thread: NonNull<Thread>,
    ) -> Result<(), Status> {
        let common = vcpu.common();
        let svm = vcpu.svm();
        let extended_register_state = vcpu.extended_register_state().get();
        debug_assert_eq!(vcpu_ptr.addr(), core::ptr::from_ref(vcpu).addr());
        let arch_aspace = common.guest().physical_aspace().arch_aspace();
        assert!(
            arch_aspace.x86_aspace().is_npt(),
            "SVM VCPU requires an NptPolicy guest physical address space"
        );
        let npt_pml4 = arch_aspace.arch_table_phys();

        // SAFETY: Caller guarantees exclusive pre-publication write access to `vcpu.svm()`
        // (`vmcb_page` and `svm_state`) and zeroed `extended_register_state`, `Self::init`
        // allocated `vmcb_page`, `svm_guest` and `arch_aspace` outlive this VCPU, and caller
        // guarantees CPL 0 and `extended_register_init` completed on every online CPU.
        unsafe {
            let vmcb_page = &mut *svm.vmcb_page.get();
            let vmcb_pa = vmcb_page.physical_address();
            vmcb_init(
                vmcb_page,
                vmcb_pa,
                common.is_bsp(),
                entry,
                svm_guest.iopm_address(),
                svm_guest.msrpm_address(),
                npt_pml4,
                &mut *svm.svm_state.get(),
                &mut *extended_register_state,
            );
        }

        let vcpu_cb_ptr = VcpuCallbackPtr(vcpu_ptr);
        let migrate_fn = MigrateFn::new(move |thread: &Thread, stage: MigrateStage| {
            let vcpu_ptr = vcpu_cb_ptr.as_ptr();
            // SAFETY: `vcpu_ptr` is non-null, properly aligned for `Vcpu`, and points to the start
            // of the live pinned `Vcpu`'s root allocation, and `Vcpu::recycle` (`teardown_shared`)
            // clears `thread`'s migrate function before `Vcpu` is dropped (unless `thread` has
            // already exited). Projecting only `common` without forming `&Vcpu` or `&SvmVcpu`
            // stays disjoint from any `&mut Vmcb` (`vmcb_page`), `&svm::state::SvmGuestState`,
            // `&mut svm::state::SvmGuestState`, `&mut thread_state.guest_dr`, or
            // `&mut PvClockState` held by the VCPU thread across blocking/preemptible paths (sound
            // under both Stacked Borrows and Tree Borrows). `Thread` invokes its migrate callback
            // lock held, interrupts disabled (for `Save` and `Restore`), and
            // `Thread::get_list_lock()` held (for `Exiting`).
            unsafe { Self::migrate(vcpu_ptr, thread, stage) };
        });

        let old_migrate = {
            ksync::lock!(let mut list_guard = Thread::get_list_lock().lock());
            // SAFETY: `thread` is the live current thread, and `Thread::get_list_lock()` disables
            // interrupts so `thread` cannot migrate or exit while `list_guard` is held.
            let thread_ref = unsafe { thread.as_ref() };
            single_chain_lock_guard_owned!(
                thread_guard,
                thread_ref,
                NO_IRQ_SAVE_OPTION,
                clt_tag!("Vcpu::Create")
            );
            // Record the initial running CPU under `thread`'s lock before registering `migrate_fn`
            // so `VcpuCommon::interrupt_cpu` (`kick`/`interrupt`) can IPI this CPU immediately.
            common
                .last_cpu()
                .store(thread_guard.proof().scheduler_state().last_cpu(), Ordering::Relaxed);
            // SAFETY: Caller guarantees `thread_lists_init` has completed, `thread_ref` is the
            // live current thread (not erased from thread lists), and no scheduler `queue_lock_`
            // is held.
            unsafe {
                thread_guard
                    .proof()
                    .set_migrate_fn_locked(Some(migrate_fn), list_guard.as_mut().token_mut())
            }
        };
        drop(old_migrate);
        Ok(())
    }

    /// Updates `common.last_cpu` across thread migrations (so `VcpuCommon::interrupt_cpu` can IPI
    /// the running CPU on `kick`/`interrupt` without hardware VMCB migration) and nulls
    /// `common.thread` during `MigrateStage::Exiting`.
    ///
    /// # Safety
    ///
    /// - `vcpu_ptr` must be non-null, properly aligned for `Vcpu`, and point to the start of a
    ///   live initialized, pinned [`Vcpu`] that remains live for this call with no `&mut` aliases
    ///   covering `common`. (Disjoint borrows of `vmcb_page` / `Vmcb`, `svm.svm_state.guest_state`,
    ///   `thread_state.guest_dr`, or `pv_clock_state` on the VCPU thread are permitted because this
    ///   function projects only to `common` without forming `&Vcpu` or `&SvmVcpu`, making it sound
    ///   under both Stacked Borrows and Tree Borrows.)
    /// - `thread` must be the thread of the VCPU, and the caller must be its migrate function
    ///   invoked with `thread`'s lock held, interrupts disabled (for `Save` and `Restore`), and
    ///   `Thread::get_list_lock()` held (for `Exiting`).
    unsafe fn migrate(vcpu_ptr: *const Vcpu, thread: &Thread, stage: MigrateStage) {
        // SAFETY: Caller guarantees `vcpu_ptr` is non-null, properly aligned for `Vcpu`, and
        // points to the start of a live initialized `Vcpu` with no `&mut` aliases on `common`;
        // projecting `common` avoids forming `&Vcpu` or `&SvmVcpu`.
        let common = unsafe { &*Vcpu::common_ptr(vcpu_ptr) };
        debug_assert!(common.thread_is_our_thread(thread));
        // SAFETY: Caller guarantees `thread` is our live thread whose lock is exclusively held
        // for the entire duration of this call; this function neither releases `thread`'s lock nor
        // creates any other aliasing `ChainLockProof` for `thread`.
        let thread_proof = unsafe { ChainLockProof::assume_held_unchecked(thread) };

        match stage {
            MigrateStage::Save => {
                // An SVM VMCB is plain wired RAM with no per-CPU hardware residency; only clear
                // `last_cpu` so `VcpuCommon::interrupt_cpu` does not IPI the source CPU.
                common.last_cpu().store(INVALID_CPU, Ordering::Relaxed);
            }
            MigrateStage::Restore => {
                // Record the destination CPU for `VcpuCommon::interrupt_cpu`; per-CPU ASID
                // allocation and TLB flushing happen automatically on the next `VMRUN` via
                // `assign_asid`.
                let last_cpu = common.last_cpu();
                debug_assert!(last_cpu.load(Ordering::Relaxed) == INVALID_CPU);
                last_cpu.store(thread_proof.scheduler_state().last_cpu(), Ordering::Relaxed);
            }
            MigrateStage::Exiting => {
                // SAFETY: Caller guarantees `MigrateStage::Exiting` runs with both
                // `Thread::get_list_lock()` and `thread`'s lock held, and `thread` is
                // `common.thread` so `thread_proof` is for `common.thread`.
                unsafe { common.clear_thread_on_exit(thread_proof) };
            }
        }
    }

    /// # Safety
    ///
    /// - Must be called by the thread of the VCPU (holding `VcpuInUseGuard`, so `current_get()` is
    ///   a live, non-aliasing `Thread`) with interrupts and preemption disabled while `vmcb` is
    ///   valid. The caller must keep interrupts and preemption continuously disabled until a
    ///   matching [`Self::save_extended_registers`] call restores host `XCR0` and host extended
    ///   register state before re-enabling interrupts or preemption or context-switching.
    /// - CPL must be 0, `CR0.EM == 0`, `CR0.TS == 0`, and `extended_register_init` must have
    ///   completed on every online CPU (establishing `CR4.OSXSAVE == 1` on each CPU when
    ///   `xsave_supported()` is true).
    /// - `vcpu.extended_register_state()` must contain a valid XSAVE/FXSAVE image previously
    ///   populated by `init_extended_register_state` (in `vmcb_init`) or
    ///   `save_extended_registers` (an all-zeroes buffer faults `#GP(0)` on `xrstors`), and
    ///   hardware `XCR0` must currently match host `XCR0` (a superset of `xcomp_bv`).
    unsafe fn load_extended_registers(vcpu: &Vcpu, vmcb: &AutoVmcb) {
        let svm_state = vcpu.svm().svm_state.get();
        // SAFETY: Only the current thread accesses `svm_state` and `extended_register_state`
        // while interrupts and preemption are disabled, `extended_register_state` holds a valid
        // XSAVE/FXSAVE image, `|| vmcb.vmcb().save.cr4` is a plain RAM load (without altering
        // interrupts, control/extended registers, or either XSAVE buffer), and caller upholds all
        // `common::xcr::load_extended_registers` preconditions, including keeping interrupts and
        // preemption disabled until a matching `save_extended_registers`.
        unsafe {
            let guest_xcr0 = (*svm_state).guest_state.xcr0;
            if let Some(host_xcr0) = load_extended_registers(
                &*vcpu.extended_register_state().get(),
                || vmcb.vmcb().save.cr4,
                guest_xcr0,
            ) {
                (*svm_state).host_state.xcr0 = host_xcr0;
            }
        }
    }

    /// # Safety
    ///
    /// - Must be called by the thread of the VCPU (holding `VcpuInUseGuard`, so `current_get()` is
    ///   a live, non-aliasing `Thread`) with interrupts and preemption continuously disabled since
    ///   the matching `load_extended_registers` call while `vmcb` remains valid (so
    ///   `svm_state.host_state.xcr0` holds the saved host `XCR0`, a superset of the host thread
    ///   buffer's `xcomp_bv`, and the current thread's extended register buffer still holds the
    ///   saved host XSAVE/FXSAVE image).
    /// - CPL must be 0, `CR0.EM == 0`, `CR0.TS == 0`, and `extended_register_init` must have
    ///   completed on every online CPU (establishing `CR4.OSXSAVE == 1` on each CPU when
    ///   `xsave_supported()` is true).
    unsafe fn save_extended_registers(vcpu: &Vcpu, vmcb: &AutoVmcb) {
        let svm_state = vcpu.svm().svm_state.get();
        // SAFETY: Only the current thread accesses `svm_state` and `extended_register_state`
        // while interrupts and preemption are continuously disabled since
        // `load_extended_registers`, `|| vmcb.vmcb().save.cr4` is a plain RAM load (without
        // altering interrupts, control/extended registers, or either XSAVE buffer), and caller
        // guarantees a matching `load_extended_registers` saved `host_state.xcr0` and upholds
        // `common::xcr::save_extended_registers` preconditions.
        unsafe {
            let host_xcr0 = (*svm_state).host_state.xcr0;
            if let Some(guest_xcr0) = save_extended_registers(
                &mut *vcpu.extended_register_state().get(),
                || vmcb.vmcb().save.cr4,
                host_xcr0,
            ) {
                (*svm_state).guest_state.xcr0 = guest_xcr0;
            }
        }
    }

    /// Enters the guest via `VMRUN`, returning once the guest traps, faults, or is kicked.
    ///
    /// # Safety
    ///
    /// - [`Self::finish_create`] must have completed on `vcpu` (so `vmcb_page` is allocated and
    ///   initialized, `extended_register_state` holds a valid XSAVE/FXSAVE image, and the migrate
    ///   callback is registered on `common.thread`).
    /// - The owning `Guest`'s `SvmGuestState` must remain active on all online CPUs (keeping
    ///   `EFER.SVME`, `VM_HSAVE_PA`, and per-CPU host VMCB pages valid).
    /// - Must be called in normal kernel thread execution at CPL 0 with `GIF == 1`,
    ///   `current_thread` in `THREAD_RUNNING` state with rescheduling permitted, `CR0.EM == 0`,
    ///   `CR0.TS == 0`, `DR7.GD == 0`, validated `current_thread.debug_state` when
    ///   `track_debug_state` is true and hardware `DR7` breakpoints disabled when
    ///   `!track_debug_state`, hardware `XCR0` matching host `XCR0`, `extended_register_init`
    ///   completed on every online CPU, and `%gs.base`, the host IDT, and the local APIC
    ///   initialized.
    pub(in super::super) unsafe fn enter(
        vcpu: &Vcpu,
        packet: &mut zx_port_packet_t,
    ) -> Result<(), Status> {
        let common = vcpu.common();
        let svm = vcpu.svm();
        let local_apic_state = vcpu.local_apic_state();
        let pv_clock_state = vcpu.pv_clock_state();
        let (_in_use, current_thread) = common.enter_our_thread()?;
        lockdep::assert_no_locks_held();
        // Ensure a `DeferredDeleteScope` is active across the loop (a no-op when nested inside the
        // `zx_vcpu_enter` syscall root scope) so any `RefPtr` dropped inside `vmexit_handler` while
        // `AutoVmcb` keeps `ints_disabled()` (for example `pv_clock_*` or `PageRequest::wait`)
        // appends to the scope instead of hitting `enqueue_without_scope` with interrupts disabled.
        // Declared before `_defer` and outside the loop so `AutoVmcb` drops (re-enabling
        // interrupts) before `_deferred_delete` drains if outermost.
        let mut delete_scope = MaybeUninit::<DeferredDeleteScope>::uninit();
        // SAFETY: `delete_scope` is fresh stack storage that is not active on any thread, and
        // `_deferred_delete` drops normally at function exit on the same thread after any inner
        // `AutoVmcb` has dropped (restoring interrupts). `enter_our_thread` verified an initialized
        // `Thread` in blockable thread context (`!blocking_disallowed()`) with interrupts enabled
        // and no spinlocks or `ChainLockTransaction` held, `lockdep::assert_no_locks_held()` checks
        // no lockdep-tracked locks are held, and `SvmVcpu::enter` is a top-level guest-entry loop
        // called without locks conflicting with queued destructors.
        let _deferred_delete = unsafe { DeferredDeleteGuard::enter(&mut delete_scope) };

        let swap_tsc_aux = x86_feature_test(X86_FEATURE_RDTSCP);
        let use_vnmi = x86_feature_test(X86_FEATURE_SVM_VNMI);
        let fill_ras = !BootOptions::get().x86_disable_spec_mitigations;
        let _defer = zr::defer(|| {
            mitigate_spectre_v2_return_to_host();
        });

        loop {
            // Check kill/suspend signal before disabling interrupts.
            // SAFETY: `current_thread` is the live current thread, and this temporary `&Thread` is
            // dropped before `vmexit_handler` can block, reschedule, or migrate `current_thread`.
            if let Err(err) = unsafe { current_thread.as_ref() }.check_kill_or_suspend_signal() {
                core::hint::cold_path();
                return Err(err);
            }
            // Drain any deferred deletions (such as `VmObject`s dropped by `pv_clock_*` or
            // `PageRequest::wait` during a prior VM exit) outside `AutoVmcb` with interrupts
            // enabled before entering the guest indefinitely or running the next VM exit (where
            // `AutoVmcb::invalidate` leaves interrupts disabled until `AutoVmcb` drops).
            lockdep::assert_no_locks_held();
            // SAFETY: `_in_use` (`enter_our_thread()`'s runtime `assert!`) verified an initialized
            // `Thread` in blockable thread context (`!blocking_disallowed()`) with interrupts
            // enabled and no spinlocks or `ChainLockTransaction` held (and any prior iteration's
            // `AutoVmcb` has dropped); `lockdep::assert_no_locks_held()` above checks no
            // lockdep-tracked locks are held (when lockdep is enabled), and `SvmVcpu::enter` is a
            // top-level guest-entry loop called without locks conflicting with queued destructors;
            // any active `DeferredDeleteScope` has no aliasing Rust references (the temporary
            // `&Thread` above has already ended).
            unsafe { drain_current() };

            let exit_action = {
                // Read `vmcb_pa` directly from the `PagePtr` header without creating `&mut Vmcb`
                // so root physmap provenance remains intact across hardware `VMRUN` writes.
                // SAFETY: `_in_use` guarantees exclusive access to `vmcb_page` on this thread;
                // `Self::init`'s `# Safety-usable invariant` guarantees `vmcb_pa` is a non-zero,
                // 4-KiB-aligned physmap address of a live wired RAM page with no other `&Vmcb` or
                // `&mut Vmcb` aliases; `common.enter_our_thread()` established `!ints_disabled()`,
                // `!blocking_disallowed()`, and `num_spinlocks_held() == 0` (no active
                // `ChainLockTransaction` or outer `AutoVmcb`), restored at the end of every loop
                // iteration; this block never blocks or re-enables interrupts while `vmcb` is
                // valid (except inside `AutoVmcb::dispatch_pending_interrupt_and_invalidate`); and
                // `vmcb` drops on this thread at the end of the block.
                let mut vmcb = unsafe {
                    let vmcb_pa = (*svm.vmcb_page.get()).physical_address();
                    AutoVmcb::new(vmcb_pa)
                };

                if common.check_and_clear_kicked() {
                    core::hint::cold_path();
                    return Err(Status::CANCELED);
                }

                // SAFETY: `_in_use` guarantees exclusive access to `thread_state` on this thread.
                let mut nmi = unsafe { (*svm.thread_state.get()).nmi_state() };
                if let Err(err) =
                    svm_maybe_interrupt(&mut vmcb, local_apic_state, &mut nmi, use_vnmi)
                {
                    core::hint::cold_path();
                    // SAFETY: `_in_use` guarantees exclusive access to `thread_state` on this
                    // thread; `svm_maybe_interrupt` arms `forced_step` only after all fallible
                    // operations succeed, so `nmi.state` has `forced_step == None`.
                    unsafe { (*svm.thread_state.get()).set_nmi_state(nmi) };
                    return Err(err);
                }

                // SAFETY: Only this thread accesses `pv_clock_state` while holding `_in_use`.
                pv_clock_update_system_time(unsafe { &mut *pv_clock_state });

                // Allocate or reuse per-CPU ASID. Synchronous `broadcast_svm_tlb_shootdown` IPIs
                // advance every online CPU's `SvmPerCpuAsid` generation while `NUM_GUESTS > 0`,
                // and `assign_asid` holds interrupts disabled through `clgi; vmrun` so shootdowns
                // cannot race between ASID selection and `VMRUN`.
                // SAFETY: `_in_use` guarantees exclusive access to `thread_state` on this thread.
                let vcpu_asid = unsafe { &mut (*svm.thread_state.get()).vcpu_asid };
                let asid = assign_asid(vcpu_asid);
                let guest_asid = vcpu_asid.asid();

                {
                    let raw = vmcb.vmcb_mut();
                    raw.control.guest_asid = guest_asid;
                    raw.control.tlb_control = asid.tlb_control;
                    // Clear all VMCB clean bits (`0`), satisfying AMD APM Vol. 2 Section 15.15
                    // when `asid.clean_all` is true (first run or physical CPU change) as well as
                    // on `guest_asid` updates.
                    let _clean_all: bool = asid.clean_all;
                    raw.control.clean = 0;
                }

                let svm_state = svm.svm_state.get();
                // SAFETY: `vmcb` disables interrupts and preemption, `Guest` keeps `NUM_GUESTS > 0`
                // so `host_vmcb_pa()` is valid on the current CPU, and `_in_use` guarantees
                // exclusive access to `svm_state`.
                unsafe {
                    (*svm_state).host_state.vmcb_pa = host_vmcb_pa().0 as u64;
                }

                // Load guest extended registers and guest `XCR0` tightly around `svm_enter_asm`
                // with interrupts and preemption disabled so host context switches never run
                // `xsaves`/`xrstors` with guest FPU state or a guest-narrowed hardware `XCR0`.
                // SAFETY: `_in_use` guarantees this is the VCPU's thread (`current_get()` is live
                // and non-aliasing), `vmcb` disables interrupts and preemption, hardware `XCR0`
                // matches host `XCR0` (restored immediately after every `svm_enter_asm` before
                // `vmexit_handler` or `vmcb.invalidate()`), `extended_register_state` holds a
                // valid XSAVE/FXSAVE image (populated in `vmcb_init` and updated only by
                // `save_extended_registers`), and caller guarantees CPL 0, `CR0.EM == 0`,
                // `CR0.TS == 0`, and `extended_register_init` completed on every online CPU.
                unsafe { Self::load_extended_registers(vcpu, &vmcb) };

                // Swap `IA32_TSC_AUX` tightly around `svm_enter_asm` with interrupts disabled so
                // host context switches never observe guest `IA32_TSC_AUX`.
                let host_tsc_aux = if swap_tsc_aux {
                    // SAFETY: `X86_FEATURE_RDTSCP` is supported, CPL is 0, interrupts are
                    // disabled, `_in_use` grants exclusive access to `thread_state`, and
                    // `guest_tsc_aux[63:32] == 0` MBZ because it starts at `0` and is updated only
                    // from `read_msr(X86_MSR_IA32_TSC_AUX)` below.
                    unsafe {
                        let host = read_msr(X86_MSR_IA32_TSC_AUX);
                        write_msr(X86_MSR_IA32_TSC_AUX, (*svm.thread_state.get()).guest_tsc_aux);
                        host
                    }
                } else {
                    0
                };

                // Lazily switch hardware `DR0..DR3` / `DR7` tightly around `svm_enter_asm`.
                // Hardware VMRUN/VMEXIT saves/restores only guest `DR6`/`DR7` and resets hardware
                // `DR7 = 0x400` on normal exit, leaving physical `DR0..DR3` and `DR6` untouched.
                // SAFETY: `_in_use` grants exclusive access to `thread_state` on this thread, and
                // `current_thread` is live with interrupts/preemption disabled by `vmcb`.
                let guest_dr = unsafe { (*svm.thread_state.get()).guest_dr.as_deref_mut() };
                // SAFETY: `current_thread` is the live, non-null, properly aligned, initialized
                // current thread running on this CPU with interrupts/preemption disabled by `vmcb`.
                let host_tracks_debug = unsafe { track_debug_state(current_thread.as_ptr()) };
                if guest_dr.is_some() || host_tracks_debug {
                    core::hint::cold_path();
                    // SAFETY: CPL is 0, host `DR7.GD == 0`, and interrupts/preemption are
                    // disabled. When `host_tracks_debug` is true, `disable_debug_state()` disables
                    // hardware `DR7` before writing guest `DR0..DR3`; when `!host_tracks_debug`,
                    // caller's `# Safety` guarantees hardware `DR7` is already disabled by
                    // Zircon's `debug_context_switch` invariant.
                    unsafe {
                        if host_tracks_debug {
                            disable_debug_state();
                        }
                        if let Some(dr) = guest_dr.as_deref() {
                            write_hw_dr0_dr3(dr);
                        }
                    }
                }

                ktrace_vcpu_enter();
                guest_stats_inc!(vm_entries);
                // SAFETY: Caller guarantees CPL 0, `GIF == 1`, and SVM enabled on all online CPUs
                // with dedicated `VM_HSAVE_PA` pages while `Guest` is alive; `RFLAGS.DF == 0` is
                // maintained by the x86-64 SysV ABI; at least 328 bytes of kernel stack headroom
                // remain when `fill_ras` is `true` (64 B in `svm_enter_asm` plus 264 B for
                // `x86_ras_fill`); `vmcb` disables interrupts and preemption; `_in_use` guarantees
                // exclusive access to `*svm_state` with no concurrent access (and the temporary
                // `&mut SvmState` ends on return before subsequent `svm_state` / `thread_state`
                // accesses); `host_state.vmcb_pa` was fetched via `host_vmcb_pa()` in this same
                // critical section; `vmcb.enter` sets `guest_state.vmcb_pa` and ensures no live
                // `&Vmcb` or `&mut Vmcb` borrow; and `vmcb_init` + `assign_asid` configured
                // `NESTED_CTL_NP_ENABLE`, `INTERCEPT_MISC1_INTR`, `INTERCEPT_MISC1_NMI`,
                // `V_INTR_MASKING`, IOPM/MSRPM, ASID/`tlb_control`, and `clean = 0`.
                unsafe { vmcb.enter(&mut *svm_state, fill_ras) };
                guest_stats_inc!(vm_exits);

                if guest_dr.is_some() || host_tracks_debug {
                    core::hint::cold_path();
                    // SAFETY: CPL is 0, hardware `DR7` is disabled with `DR7.GD == 0` (normal
                    // `#VMEXIT` resets hardware `DR7 = 0x400`, and `ExitCode::INVALID` preserves
                    // the pre-entry disabled `DR7`), interrupts and preemption remain continuously
                    // disabled, and `current_thread` is live, non-null, properly aligned, and
                    // initialized with validated `debug_state` when `host_tracks_debug` is true.
                    unsafe {
                        if let Some(dr) = guest_dr {
                            *dr = read_hw_dr0_dr3();
                            if !host_tracks_debug {
                                // Clear physical `DR0..DR3` so guest breakpoint addresses never
                                // leak to host threads or other VCPUs sharing this CPU.
                                write_hw_dr0_dr3(&[0; HW_DEBUG_REGISTERS_COUNT]);
                            }
                        }
                        if host_tracks_debug {
                            debug_restore_state(current_thread.as_ptr());
                        }
                    }
                }

                if !host_tracks_debug && vmcb.vmcb().save.dr6 != X86_DR6_MASK {
                    core::hint::cold_path();
                    // SAFETY: CPL is 0, hardware `DR7` is disabled with `DR7.GD == 0` (normal
                    // `#VMEXIT` resets hardware `DR7 = 0x400`, and `ExitCode::INVALID` preserves
                    // the pre-entry disabled `DR7`), and interrupts/preemption remain continuously
                    // disabled. Hardware `#VMEXIT` saves guest `DR6` into `VMCB.save.dr6` while
                    // leaving physical `DR6` untouched (AMD APM Vol. 2 Section 15.6); reset
                    // physical `DR6` to `X86_DR6_MASK` so guest status bits never leak to host
                    // threads without `track_debug_state`.
                    unsafe { write_debug_status(X86_DR6_MASK) };
                }

                if swap_tsc_aux {
                    // SAFETY: As above; restores host `IA32_TSC_AUX` before any interrupt or exit
                    // handler runs (`read_msr(X86_MSR_IA32_TSC_AUX)` returns zero upper 32 bits).
                    unsafe {
                        (*svm.thread_state.get()).guest_tsc_aux = read_msr(X86_MSR_IA32_TSC_AUX);
                        write_msr(X86_MSR_IA32_TSC_AUX, host_tsc_aux);
                    }
                }

                // Save guest extended registers and restore host `XCR0` and host extended
                // registers before `vmexit_handler` (which may invalidate `AutoVmcb`, re-enable
                // interrupts, block, or reschedule).
                // SAFETY: Matches `Self::load_extended_registers` directly above with interrupts
                // and preemption continuously disabled (no `vmcb.invalidate()` or context switch
                // intervened), so the current thread's extended register buffer still holds the
                // saved host image and `svm_state.host_state.xcr0` holds the saved host `XCR0`.
                unsafe { Self::save_extended_registers(vcpu, &vmcb) };

                // Clear `pending_flush` only when `VMRUN` did not abort before applying
                // `VMCB.control.tlb_control` (AMD APM Vol. 2 Sections 15.5.1 and 15.16).
                let exit_code = vmcb.vmcb().control.exit_code;
                if exit_code != ExitCode::INVALID && exit_code != ExitCode::BUSY {
                    // SAFETY: `_in_use` guarantees exclusive access to `thread_state` on this
                    // thread.
                    unsafe { (*svm.thread_state.get()).vcpu_asid.note_tlb_flushed() };
                }

                // Re-queue any interrupted event delivery recorded in `EXITINTINFO` before running
                // `vmexit_handler` so it is preserved even if `enter` returns to userspace.
                svm_complete_interrupts(&mut vmcb, &mut nmi.state, use_vnmi);

                // Hoist `host_xcr0` (captured by `load_extended_registers` when `xsave_supported()`
                // is true) before forming `&mut (*svm_state).guest_state` so no whole-`Vcpu` or
                // `svm_state.host_state` access overlaps the `&mut` references passed to
                // `vmexit_handler` (sound under both Stacked Borrows and Tree Borrows).
                // SAFETY: `_in_use` guarantees exclusive access to `svm_state`.
                let host_xcr0 = unsafe { (*svm_state).host_state.xcr0 };
                // SAFETY: `common`, `local_apic_state`, and `pv_clock_state` were projected before
                // forming `&mut (*svm_state).guest_state` and `&mut *pv_clock_state`; `_in_use`
                // grants exclusive non-reentrant access to `svm_state.guest_state`,
                // `pv_clock_state`, and `local_apic_state.timer` (outside `deadline_callback`),
                // and `local_apic_state` is an initialized pinned field of `vcpu` whose `timer` is
                // canceled in `Vcpu::recycle` before any `&mut` covers `Vcpu` or
                // `local_apic_state`. `vmcb` has not been invalidated, interrupts and preemption
                // are disabled, no spinlocks, thread lock, or active `ChainLockTransaction` are
                // held (`common.enter_our_thread()`), `svm_enter_asm` restored host `RFLAGS`
                // (`DF == 0`) and `%gs.base`, `DR7.GD == 0`, and caller guarantees CPL 0,
                // `current_thread` in `THREAD_RUNNING` state with rescheduling permitted, and
                // initialized `PerCpu` / host IDT / local APIC.
                let action = unsafe {
                    vmexit_handler(
                        &mut vmcb,
                        &mut (*svm_state).guest_state,
                        host_xcr0,
                        &mut nmi,
                        common,
                        local_apic_state,
                        &mut *pv_clock_state,
                        packet,
                    )
                };
                // SAFETY: `_in_use` guarantees exclusive access to `thread_state` on this thread,
                // and `complete_nmi_iret_step` cleared `forced_step` on every exit path.
                unsafe { (*svm.thread_state.get()).set_nmi_state(nmi) };
                action
            };

            // Apply deferred post-exit actions now that `AutoVmcb` has dropped.
            match exit_action {
                Ok(VmExitAction::Continue) => {}
                Ok(VmExitAction::SetRax(new_rax)) => {
                    core::hint::cold_path();
                    // SAFETY: `_in_use` guarantees exclusive access to `vmcb_page` on this thread,
                    // and `AutoVmcb` was dropped above.
                    unsafe { (&mut *svm.vmcb_page.get()).save.rax = new_rax };
                }
                Ok(VmExitAction::FlushTlb) => {
                    core::hint::cold_path();
                    // SAFETY: `_in_use` guarantees exclusive access to `thread_state` on this
                    // thread.
                    unsafe { (*svm.thread_state.get()).vcpu_asid.request_tlb_flush() };
                }
                Ok(VmExitAction::EnableGuestDr) => {
                    core::hint::cold_path();
                    // SAFETY: `_in_use` guarantees exclusive access to `vmcb_page` and
                    // `thread_state` on this thread, and `AutoVmcb` dropped above so interrupts
                    // and preemption are enabled for kernel heap allocation.
                    let (vmcb, guest_dr) = unsafe {
                        (&mut *svm.vmcb_page.get(), &mut (*svm.thread_state.get()).guest_dr)
                    };
                    enable_guest_dr(vmcb, guest_dr)?;
                }
                Ok(VmExitAction::DecodeNpfTrap(trap)) => {
                    core::hint::cold_path();
                    // SAFETY: `svm.vmcb_page.get()` and `svm.svm_state.get()` return non-null,
                    // aligned pointers to distinct, live, initialized `UnsafeCell` fields of `svm`
                    // (disjoint from `common` projected above). `_in_use` guarantees exclusive
                    // non-reentrant access on this thread, and `AutoVmcb` dropped above (ending
                    // its physmap `NonNull<Vmcb>` alias and `svm_enter_asm` window, restoring
                    // interrupts/preemption/blocking with no spinlocks or `ChainLockTransaction`
                    // held). While preemptible/blocking inside `complete_npf_trap_fallback`,
                    // `SvmVcpu::migrate` projects only `Vcpu::common_ptr` and IRQ handlers /
                    // `LocalApicState::deadline_callback` never access `vmcb_page` or `svm_state`.
                    // Both borrows end when `complete_npf_trap_fallback` returns, before the next
                    // `AutoVmcb::new` or `_in_use` drop.
                    let (vmcb, guest_state) = unsafe {
                        (&mut **svm.vmcb_page.get(), &(*svm.svm_state.get()).guest_state)
                    };
                    if let Err(err) = complete_npf_trap_fallback(
                        vmcb,
                        guest_state,
                        common.guest().physical_aspace(),
                        trap,
                        packet,
                    ) {
                        return if err == Status::NEXT { Ok(()) } else { Err(err) };
                    }
                }
                Ok(VmExitAction::DecodeCrWrite(target_cr)) => {
                    core::hint::cold_path();
                    // SAFETY: `svm.vmcb_page.get()` and `svm.svm_state.get()` return non-null,
                    // aligned pointers to distinct, live, initialized `UnsafeCell` fields of `svm`
                    // (disjoint from `common` and `local_apic_state` projected above). `_in_use`
                    // guarantees exclusive non-reentrant access on this thread, and `AutoVmcb`
                    // dropped above (ending its physmap `NonNull<Vmcb>` alias and `svm_enter_asm`
                    // window, restoring interrupts/preemption/blocking with no spinlocks or
                    // `ChainLockTransaction` held). While preemptible/blocking inside
                    // `complete_cr_write_fallback`, `SvmVcpu::migrate` projects only
                    // `Vcpu::common_ptr` and IRQ handlers / `LocalApicState::deadline_callback`
                    // never access `vmcb_page` or `svm_state`. Both borrows end when
                    // `complete_cr_write_fallback` returns, before `request_tlb_flush()`, the next
                    // `AutoVmcb::new`, or `_in_use` drop.
                    let (vmcb, guest_state) = unsafe {
                        (&mut **svm.vmcb_page.get(), &(*svm.svm_state.get()).guest_state)
                    };
                    let flush_tlb = complete_cr_write_fallback(
                        vmcb,
                        guest_state,
                        common.guest().physical_aspace(),
                        local_apic_state,
                        target_cr,
                    )?;
                    if flush_tlb {
                        // SAFETY: `svm.thread_state.get()` is non-null, aligned, live, and
                        // initialized; `_in_use` guarantees exclusive access on this thread; no
                        // IRQ handler, `deadline_callback`, or `SvmVcpu::migrate` touches
                        // `thread_state`; and the temporary `&mut SvmVcpuAsid` ends on return.
                        unsafe { (*svm.thread_state.get()).vcpu_asid.request_tlb_flush() };
                    }
                }
                Err(err) => {
                    core::hint::cold_path();
                    return if err == Status::NEXT { Ok(()) } else { Err(err) };
                }
            }
        }
    }

    /// Reads the VCPU's register state.
    pub(in super::super) fn read_state(vcpu: &Vcpu) -> Result<zx_vcpu_state_t, Status> {
        let svm = vcpu.svm();
        let (_in_use, _) = vcpu.common().enter_our_thread()?;
        // SAFETY: `_in_use` guarantees exclusive access to `svm_state` and `vmcb_page` on this
        // thread; SVM VMCBs live in plain wired RAM and require no hardware VMCS access.
        let (gs, vmcb) = unsafe { (&(*svm.svm_state.get()).guest_state, &**svm.vmcb_page.get()) };
        Ok(zx_vcpu_state_t {
            rax: vmcb.save.rax,
            rcx: gs.rcx,
            rdx: gs.rdx,
            rbx: gs.rbx,
            rsp: vmcb.save.rsp,
            rbp: gs.rbp,
            rsi: gs.rsi,
            rdi: gs.rdi,
            r8: gs.r8,
            r9: gs.r9,
            r10: gs.r10,
            r11: gs.r11,
            r12: gs.r12,
            r13: gs.r13,
            r14: gs.r14,
            r15: gs.r15,
            rflags: read_user_rflags(vmcb.save.rflags),
        })
    }

    /// Writes the VCPU's register state.
    pub(in super::super) fn write_state(
        vcpu: &Vcpu,
        vcpu_state: &zx_vcpu_state_t,
    ) -> Result<(), Status> {
        let svm = vcpu.svm();
        let (_in_use, _) = vcpu.common().enter_our_thread()?;
        // SAFETY: `_in_use` guarantees exclusive access to `svm_state` and `vmcb_page` on this
        // thread.
        let (gs, vmcb) =
            unsafe { (&mut (*svm.svm_state.get()).guest_state, &mut **svm.vmcb_page.get()) };
        vmcb.save.rax = vcpu_state.rax;
        gs.rcx = vcpu_state.rcx;
        gs.rdx = vcpu_state.rdx;
        gs.rbx = vcpu_state.rbx;
        vmcb.save.rsp = vcpu_state.rsp;
        gs.rbp = vcpu_state.rbp;
        gs.rsi = vcpu_state.rsi;
        gs.rdi = vcpu_state.rdi;
        gs.r8 = vcpu_state.r8;
        gs.r9 = vcpu_state.r9;
        gs.r10 = vcpu_state.r10;
        gs.r11 = vcpu_state.r11;
        gs.r12 = vcpu_state.r12;
        gs.r13 = vcpu_state.r13;
        gs.r14 = vcpu_state.r14;
        gs.r15 = vcpu_state.r15;
        if let Some(user_flags) = apply_user_rflags(|| vmcb.save.rflags, vcpu_state.rflags) {
            vmcb.save.rflags = user_flags;
        }
        Ok(())
    }

    /// Writes the VCPU's pending I/O state.
    pub(in super::super) fn write_io_state(
        vcpu: &Vcpu,
        io_state: &zx_vcpu_io_t,
    ) -> Result<(), Status> {
        let svm = vcpu.svm();
        let (_in_use, _) = vcpu.common().enter_our_thread()?;
        // SAFETY: `_in_use` guarantees exclusive access to `vmcb_page` on this thread.
        let vmcb = unsafe { &mut *svm.vmcb_page.get() };
        write_io_rax(&mut vmcb.save.rax, io_state)
    }
}

/// Unit tests for AMD SVM VMCB initialization, interrupt/NMI injection, and lazy DR setup.
#[cfg(ktest)]
#[unittest::suite(name = "x86_svm")]
mod tests {
    use core::pin::Pin;
    use pin_init::stack_pin_init;
    use unittest::{
        assert_ok, expect_eq, expect_err, expect_false, expect_true, unwrap_ok, unwrap_some,
    };
    use zx_status::Status;

    use super::super::super::common::xcr::ExtendedRegisterState;
    use super::super::state::SvmState;
    use super::super::vmcb::{
        EventInj, ExitCode, INT_STATE_INTERRUPT_SHADOW, INTERCEPT_CR0_WRITE, INTERCEPT_CR4_WRITE,
        INTERCEPT_MISC1_CR0_SEL_WRITE, INTERCEPT_MISC1_INTR, INTERCEPT_MISC1_INVD,
        INTERCEPT_MISC1_IRET, INTERCEPT_MISC1_NMI, INTERCEPT_MISC1_VINTR, INTERCEPT_MISC2_RDPRU,
        INTERCEPT_MISC2_VMRUN, INTERCEPT_MISC3_INVLPGB, INTERCEPT_MISC3_INVLPGB_ILLEGAL,
        INTERCEPT_MISC3_TLBSYNC, IntCtl, NESTED_CTL_NP_ENABLE, Vmcb, intercept_dr_read,
        intercept_dr_write, intercept_exception, with_vmcb,
    };
    use super::{
        DR7_RESET_VALUE, ForcedIretStep, INTERCEPT_DR_LAZY_MASK, NMI_IRET_STEP_EXCP_MASK, NmiState,
        SoftwareNmiState, enable_guest_dr, svm_complete_interrupts, svm_maybe_interrupt, vmcb_init,
    };
    use crate::arch_rs::x86::feature::{X86_FEATURE_INVLPGB, x86_feature_test};
    use crate::arch_rs::x86::hypervisor::common::local_apic::LocalApicState;
    use crate::arch_rs::x86::interrupts::{
        X86_INT_ALIGNMENT_CHECK, X86_INT_BREAKPOINT, X86_INT_DEBUG, X86_INT_GP_FAULT,
        X86_INT_INVALID_OP, X86_INT_NMI, X86_INT_OVERFLOW, X86_INT_PLATFORM_BASE, X86_INT_VIRT,
    };
    use crate::arch_rs::x86::registers::{
        HW_DEBUG_REGISTERS_COUNT, X86_CR0_ET, X86_CR0_PE, X86_CR0_PG, X86_CR0_WP, X86_CR4_OSFXSR,
        X86_CR4_PAE, X86_CR4_PGE, X86_CR4_VMXE, X86_DR6_B0, X86_DR6_MASK, X86_EFER_LMA,
        X86_EFER_LME, X86_EFER_SVME, X86_FLAGS_IF, X86_FLAGS_TF,
    };
    use crate::hypervisor::page::PagePtr;
    use crate::kernel::types::PAddr;

    /// Verifies `vmcb_init` control intercepts and save state for BSP (64-bit) and AP (16-bit).
    #[test]
    fn vmcb_init_bsp_and_ap() {
        let mut vmcb_page = PagePtr::<Vmcb>::new();
        assert_ok!(vmcb_page.alloc());
        let vmcb_pa = vmcb_page.physical_address();
        let iopm_pa = PAddr(0x10000);
        let msrpm_pa = PAddr(0x20000);
        let npt_pml4 = PAddr(0x30000);

        let mut xsave = Pin::into_inner(unwrap_ok!(kalloc::Box::try_pin_init(pin_init::zeroed::<
            ExtendedRegisterState,
        >())));
        let mut state = SvmState::default();

        // BSP: 64-bit long mode at `0x40_1000`.
        // SAFETY: Kernel unit tests run at CPL 0 after `extended_register_init` has completed on
        // every online CPU, and `xsave` is zeroed.
        unsafe {
            vmcb_init(
                &mut vmcb_page,
                vmcb_pa,
                true,
                0x40_1000,
                iopm_pa,
                msrpm_pa,
                npt_pml4,
                &mut state,
                &mut xsave,
            );
        }
        let expected_misc3 = if x86_feature_test(X86_FEATURE_INVLPGB) {
            INTERCEPT_MISC3_INVLPGB | INTERCEPT_MISC3_INVLPGB_ILLEGAL | INTERCEPT_MISC3_TLBSYNC
        } else {
            0
        };
        expect_eq!(vmcb_page.control.intercept_cr, INTERCEPT_CR0_WRITE | INTERCEPT_CR4_WRITE);
        expect_eq!(vmcb_page.control.intercept_dr, INTERCEPT_DR_LAZY_MASK);
        expect_eq!(vmcb_page.control.intercept_exceptions, 0u32);
        expect_eq!(vmcb_page.control.intercept_misc1 & INTERCEPT_MISC1_CR0_SEL_WRITE, 0u32);
        expect_true!((vmcb_page.control.intercept_misc1 & INTERCEPT_MISC1_INVD) != 0);
        expect_true!((vmcb_page.control.intercept_misc1 & INTERCEPT_MISC1_INTR) != 0);
        expect_true!((vmcb_page.control.intercept_misc1 & INTERCEPT_MISC1_NMI) != 0);
        expect_true!((vmcb_page.control.intercept_misc2 & INTERCEPT_MISC2_VMRUN) != 0);
        expect_true!((vmcb_page.control.intercept_misc2 & INTERCEPT_MISC2_RDPRU) != 0);
        expect_eq!(vmcb_page.control.intercept_misc3, expected_misc3);
        expect_true!(vmcb_page.control.int_ctl.v_intr_masking());
        expect_eq!(vmcb_page.control.nested_ctl, NESTED_CTL_NP_ENABLE);
        expect_eq!(vmcb_page.control.n_cr3, npt_pml4.0 as u64);
        expect_eq!(vmcb_page.control.iopm_base_pa, iopm_pa.0 as u64);
        expect_eq!(vmcb_page.control.msrpm_base_pa, msrpm_pa.0 as u64);
        expect_eq!(vmcb_page.save.cr0, X86_CR0_ET | X86_CR0_WP | X86_CR0_PE | X86_CR0_PG);
        expect_true!((vmcb_page.save.cr4 & (X86_CR4_OSFXSR | X86_CR4_PAE | X86_CR4_PGE)) != 0);
        expect_eq!(vmcb_page.save.cr4 & X86_CR4_VMXE, 0u64);
        expect_true!((vmcb_page.save.efer & X86_EFER_SVME) != 0);
        expect_true!(vmcb_page.save.cs.is_long_mode());
        expect_eq!(vmcb_page.save.rip, 0x40_1000u64);
        expect_eq!(vmcb_page.save.dr6, X86_DR6_MASK);
        expect_eq!(vmcb_page.save.dr7, DR7_RESET_VALUE);
        expect_eq!(state.guest_state.vmcb_pa, vmcb_pa.0 as u64);

        // AP: 16-bit real mode with entry via `CS:0` at `0x8000`.
        let mut ap_vmcb = PagePtr::<Vmcb>::new();
        assert_ok!(ap_vmcb.alloc());
        let ap_pa = ap_vmcb.physical_address();
        let mut ap_xsave =
            Pin::into_inner(unwrap_ok!(kalloc::Box::try_pin_init(pin_init::zeroed::<
                ExtendedRegisterState,
            >())));
        let mut ap_state = SvmState::default();
        // SAFETY: As above.
        unsafe {
            vmcb_init(
                &mut ap_vmcb,
                ap_pa,
                false,
                0x8000,
                iopm_pa,
                msrpm_pa,
                npt_pml4,
                &mut ap_state,
                &mut ap_xsave,
            );
        }
        expect_eq!(ap_vmcb.control.intercept_cr, INTERCEPT_CR0_WRITE | INTERCEPT_CR4_WRITE);
        expect_eq!(ap_vmcb.control.intercept_misc1 & INTERCEPT_MISC1_CR0_SEL_WRITE, 0u32);
        expect_eq!(ap_vmcb.control.intercept_misc3, expected_misc3);
        expect_eq!(ap_vmcb.save.cr0, X86_CR0_ET | X86_CR0_WP);
        expect_eq!(ap_vmcb.save.cr4 & (X86_CR4_PAE | X86_CR4_PGE | X86_CR4_VMXE), 0u64);
        expect_true!((ap_vmcb.save.efer & X86_EFER_SVME) != 0);
        expect_eq!(ap_vmcb.save.efer & (X86_EFER_LME | X86_EFER_LMA), 0u64);
        expect_false!(ap_vmcb.save.cs.is_long_mode());
        expect_eq!(ap_vmcb.save.cs.selector, 0x0800u16);
        expect_eq!(ap_vmcb.save.cs.base, 0x8000u64);
        expect_eq!(ap_vmcb.save.rip, 0u64);
    }

    /// Verifies external IRQ injection, VINTR windows, and masked-IRQ exception priority.
    #[test]
    fn external_interrupt_and_vintr_windows() {
        const EXT_VEC: u32 = X86_INT_PLATFORM_BASE.0 as u32;
        const GP_VEC: u32 = X86_INT_GP_FAULT.0 as u32;
        const UD_VEC: u32 = X86_INT_INVALID_OP.0 as u32;
        const RESERVED_VEC: u32 = X86_INT_VIRT.0 as u32 + 1;

        let mut vmcb_page = PagePtr::<Vmcb>::new();
        assert_ok!(vmcb_page.alloc());
        stack_pin_init!(let local_apic = LocalApicState::init());
        let mut nmi = SoftwareNmiState::default();

        // 1. External interrupt while `RFLAGS.IF == 0` arms VINTR and keeps vector queued.
        assert_ok!(local_apic.interrupt_tracker.track(EXT_VEC));
        vmcb_page.save.rflags = 0;
        vmcb_page.control.int_state = 0;
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        assert_ok!(unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| {
                svm_maybe_interrupt(vmcb, &local_apic, &mut nmi, false)
            })
        });
        expect_false!(vmcb_page.control.event_inj.is_valid());
        expect_true!((vmcb_page.control.intercept_misc1 & INTERCEPT_MISC1_VINTR) != 0);
        expect_true!(vmcb_page.control.int_ctl.v_irq());

        // 2. Masked external interrupt (`IF == 0` and interrupt shadow) must NOT starve a pending
        //    synchronous exception (`#GP(0)` / `#UD`): arm VINTR while still injecting the fault.
        for (rflags, int_state, excp_vec, expected_inj) in [
            (0u64, 0u64, GP_VEC, EventInj::exception(GP_VEC as u8, Some(0))),
            (
                X86_FLAGS_IF,
                INT_STATE_INTERRUPT_SHADOW,
                UD_VEC,
                EventInj::exception(UD_VEC as u8, None),
            ),
        ] {
            assert_ok!(local_apic.interrupt_tracker.track(excp_vec));
            // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks on return.
            assert_ok!(unsafe {
                with_vmcb(&mut vmcb_page, |vmcb| {
                    vmcb.interrupt_window_exiting(false);
                    vmcb.vmcb_mut().control.event_inj = EventInj::NONE;
                    vmcb.vmcb_mut().save.rflags = rflags;
                    vmcb.vmcb_mut().control.int_state = int_state;
                    svm_maybe_interrupt(vmcb, &local_apic, &mut nmi, false)
                })
            });
            expect_eq!(vmcb_page.control.event_inj.0, expected_inj.0);
            expect_true!((vmcb_page.control.intercept_misc1 & INTERCEPT_MISC1_VINTR) != 0);
            expect_true!(local_apic.interrupt_tracker.pending_in_range(EXT_VEC, EXT_VEC + 1));
        }

        // 3. External interrupt during interrupt shadow with no exception arms VINTR only.
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        assert_ok!(unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| {
                vmcb.interrupt_window_exiting(false);
                vmcb.vmcb_mut().control.event_inj = EventInj::NONE;
                vmcb.vmcb_mut().save.rflags = X86_FLAGS_IF;
                vmcb.vmcb_mut().control.int_state = INT_STATE_INTERRUPT_SHADOW;
                svm_maybe_interrupt(vmcb, &local_apic, &mut nmi, false)
            })
        });
        expect_false!(vmcb_page.control.event_inj.is_valid());
        expect_true!((vmcb_page.control.intercept_misc1 & INTERCEPT_MISC1_VINTR) != 0);

        // 4. External interrupt with `IF == 1` and no shadow injects directly into `event_inj`
        //    and clears lower-priority exceptions.
        local_apic.inject_gp_fault();
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        assert_ok!(unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| {
                vmcb.interrupt_window_exiting(false);
                vmcb.vmcb_mut().save.rflags = X86_FLAGS_IF;
                vmcb.vmcb_mut().control.int_state = 0;
                svm_maybe_interrupt(vmcb, &local_apic, &mut nmi, false)
            })
        });
        expect_true!(vmcb_page.control.event_inj.is_valid());
        expect_eq!(vmcb_page.control.event_inj.vector(), EXT_VEC as u8);
        expect_eq!(vmcb_page.control.event_inj.event_type(), EventInj::TYPE_INTR);
        expect_true!(unwrap_ok!(local_apic.pop_next_interrupt()).is_none());

        // 5. Existing valid `event_inj` is preserved while arming VINTR for a pending external IRQ.
        assert_ok!(local_apic.interrupt_tracker.track(EXT_VEC + 1));
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        assert_ok!(unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| {
                svm_maybe_interrupt(vmcb, &local_apic, &mut nmi, false)
            })
        });
        expect_eq!(vmcb_page.control.event_inj.vector(), EXT_VEC as u8);
        expect_true!((vmcb_page.control.intercept_misc1 & INTERCEPT_MISC1_VINTR) != 0);
        expect_eq!(unwrap_some!(unwrap_ok!(local_apic.pop_next_interrupt())), EXT_VEC + 1);

        // 6. Reserved vector in `(X86_INT_VIRT, X86_INT_PLATFORM_BASE)` returns `NOT_SUPPORTED`.
        assert_ok!(local_apic.interrupt_tracker.track(RESERVED_VEC));
        vmcb_page.control.event_inj = EventInj::NONE;
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        expect_err!(
            unsafe {
                with_vmcb(&mut vmcb_page, |vmcb| {
                    svm_maybe_interrupt(vmcb, &local_apic, &mut nmi, false)
                })
            },
            Status::NOT_SUPPORTED
        );
    }

    /// Verifies software NMI masking, coalescing, deferred exit windows, and `CompletingIret`.
    #[test]
    fn software_nmi_masking_and_deferral() {
        const EXT_VEC: u32 = X86_INT_PLATFORM_BASE.0 as u32;
        const NMI_VEC: u32 = X86_INT_NMI.0 as u32;
        const GP_VEC: u32 = X86_INT_GP_FAULT.0 as u32;
        const UD_VEC: u32 = X86_INT_INVALID_OP.0 as u32;
        const RESERVED_VEC: u32 = X86_INT_VIRT.0 as u32 + 1;
        const IRET_RIP: u64 = 0x6000;

        expect_true!(
            (NMI_IRET_STEP_EXCP_MASK & intercept_exception(X86_INT_ALIGNMENT_CHECK.0)) != 0
        );

        let mut vmcb_page = PagePtr::<Vmcb>::new();
        assert_ok!(vmcb_page.alloc());
        stack_pin_init!(let local_apic = LocalApicState::init());
        let mut nmi = SoftwareNmiState::default();

        // 1. Unmasked NMI injects directly, transitions to `Masked`, and arms `INTERCEPT_IRET`;
        //    if an external IRQ is simultaneously pending, it also arms VINTR and keeps it queued.
        assert_ok!(local_apic.interrupt_tracker.track(NMI_VEC));
        assert_ok!(local_apic.interrupt_tracker.track(EXT_VEC));
        vmcb_page.control.event_inj = EventInj::NONE;
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        assert_ok!(unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| {
                vmcb.interrupt_window_exiting(false);
                svm_maybe_interrupt(vmcb, &local_apic, &mut nmi, false)
            })
        });
        expect_eq!(vmcb_page.control.event_inj.0, EventInj::nmi().0);
        expect_true!(nmi == SoftwareNmiState { state: NmiState::Masked, pending: false });
        expect_true!((vmcb_page.control.intercept_misc1 & INTERCEPT_MISC1_IRET) != 0);
        expect_true!((vmcb_page.control.intercept_misc1 & INTERCEPT_MISC1_VINTR) != 0);
        expect_true!(vmcb_page.control.int_ctl.v_irq());
        expect_eq!(unwrap_some!(unwrap_ok!(local_apic.pop_next_interrupt())), EXT_VEC);

        // 2. Deferred NMI while `Masked` + simultaneous `#GP(0)`: latches `nmi.pending`, empties
        //    tracker, arms `INTERCEPT_IRET`, and injects `#GP(0)` without starving.
        assert_ok!(local_apic.interrupt_tracker.track(NMI_VEC));
        local_apic.inject_gp_fault();
        vmcb_page.control.event_inj = EventInj::NONE;
        vmcb_page.control.intercept_misc1 &= !INTERCEPT_MISC1_IRET;
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        assert_ok!(unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| {
                svm_maybe_interrupt(vmcb, &local_apic, &mut nmi, false)
            })
        });
        expect_eq!(vmcb_page.control.event_inj.0, EventInj::exception(GP_VEC as u8, Some(0)).0);
        expect_true!((vmcb_page.control.intercept_misc1 & INTERCEPT_MISC1_IRET) != 0);
        expect_true!(nmi == SoftwareNmiState { state: NmiState::Masked, pending: true });
        expect_true!(unwrap_ok!(local_apic.pop_next_interrupt()).is_none());

        // 3. Another NMI while `Masked` and `nmi.pending == true` coalesces and still pops `#UD`.
        assert_ok!(local_apic.interrupt_tracker.track(NMI_VEC));
        assert_ok!(local_apic.interrupt_tracker.track(UD_VEC));
        vmcb_page.control.event_inj = EventInj::NONE;
        vmcb_page.control.intercept_misc1 &= !INTERCEPT_MISC1_IRET;
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        assert_ok!(unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| {
                svm_maybe_interrupt(vmcb, &local_apic, &mut nmi, false)
            })
        });
        expect_eq!(vmcb_page.control.event_inj.0, EventInj::exception(UD_VEC as u8, None).0);
        expect_true!((vmcb_page.control.intercept_misc1 & INTERCEPT_MISC1_IRET) != 0);
        expect_true!(nmi == SoftwareNmiState { state: NmiState::Masked, pending: true });
        expect_true!(unwrap_ok!(local_apic.pop_next_interrupt()).is_none());

        // 4. Lone latched NMI while `Masked` with empty tracker and empty `event_inj` arms
        //    `INTERCEPT_MISC1_IRET` via `arm_deferred_nmi_window` without injecting an event.
        vmcb_page.control.event_inj = EventInj::NONE;
        vmcb_page.control.intercept_misc1 &= !INTERCEPT_MISC1_IRET;
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        assert_ok!(unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| {
                svm_maybe_interrupt(vmcb, &local_apic, &mut nmi, false)
            })
        });
        expect_false!(vmcb_page.control.event_inj.is_valid());
        expect_true!((vmcb_page.control.intercept_misc1 & INTERCEPT_MISC1_IRET) != 0);

        // 5. While `CompletingIret` is active, a pending NMI snapshots `(saved_tf,
        //    saved_dr6_user)`, clears sticky `DR6` user bits, forces `RFLAGS.TF = 1` +
        //    `NMI_IRET_STEP_EXCP_MASK`, and leaves `INTERCEPT_MISC1_IRET` clear.
        nmi = SoftwareNmiState {
            state: NmiState::CompletingIret { iret_rip: IRET_RIP, forced_step: None },
            pending: false,
        };
        assert_ok!(local_apic.interrupt_tracker.track(NMI_VEC));
        vmcb_page.control.event_inj = EventInj::NONE;
        vmcb_page.control.intercept_misc1 &= !INTERCEPT_MISC1_IRET;
        vmcb_page.control.intercept_exceptions = 0;
        vmcb_page.save.rflags = X86_FLAGS_IF;
        vmcb_page.save.dr6 = X86_DR6_MASK | X86_DR6_B0;
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        assert_ok!(unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| {
                svm_maybe_interrupt(vmcb, &local_apic, &mut nmi, false)
            })
        });
        expect_false!(vmcb_page.control.event_inj.is_valid());
        expect_false!((vmcb_page.control.intercept_misc1 & INTERCEPT_MISC1_IRET) != 0);
        expect_true!((vmcb_page.save.rflags & X86_FLAGS_TF) != 0);
        expect_eq!(vmcb_page.save.dr6, X86_DR6_MASK);
        expect_eq!(vmcb_page.control.intercept_exceptions, NMI_IRET_STEP_EXCP_MASK);
        let expected_step = ForcedIretStep { saved_tf: false, saved_dr6_user: X86_DR6_B0 as u16 };
        expect_true!(
            nmi == SoftwareNmiState {
                state: NmiState::CompletingIret {
                    iret_rip: IRET_RIP,
                    forced_step: Some(expected_step),
                },
                pending: true,
            }
        );
        expect_true!(unwrap_ok!(local_apic.pop_next_interrupt()).is_none());

        // Re-running while `forced_step` is already `Some` (with forced `TF == 1` and cleared
        // `DR6`) preserves the original `saved_tf == false` and `saved_dr6_user`.
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        assert_ok!(unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| {
                svm_maybe_interrupt(vmcb, &local_apic, &mut nmi, false)
            })
        });
        expect_true!(
            nmi == SoftwareNmiState {
                state: NmiState::CompletingIret {
                    iret_rip: IRET_RIP,
                    forced_step: Some(expected_step),
                },
                pending: true,
            }
        );

        // Re-running with empty tracker after an early exit cleared `forced_step` and restored
        // `RFLAGS.TF` must re-arm `TF` and `NMI_IRET_STEP_EXCP_MASK` from `nmi.pending`.
        nmi.state = NmiState::CompletingIret { iret_rip: IRET_RIP, forced_step: None };
        vmcb_page.save.rflags = X86_FLAGS_IF;
        vmcb_page.save.dr6 = X86_DR6_MASK;
        vmcb_page.control.intercept_exceptions = 0;
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        assert_ok!(unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| {
                svm_maybe_interrupt(vmcb, &local_apic, &mut nmi, false)
            })
        });
        expect_true!((vmcb_page.save.rflags & X86_FLAGS_TF) != 0);
        expect_eq!(vmcb_page.control.intercept_exceptions, NMI_IRET_STEP_EXCP_MASK);
        expect_true!(
            nmi == SoftwareNmiState {
                state: NmiState::CompletingIret {
                    iret_rip: IRET_RIP,
                    forced_step: Some(ForcedIretStep { saved_tf: false, saved_dr6_user: 0 }),
                },
                pending: true,
            }
        );

        // Pre-existing `RFLAGS.TF == 1` records `saved_tf == true`.
        nmi = SoftwareNmiState {
            state: NmiState::CompletingIret { iret_rip: IRET_RIP, forced_step: None },
            pending: true,
        };
        vmcb_page.save.rflags = X86_FLAGS_IF | X86_FLAGS_TF;
        vmcb_page.save.dr6 = X86_DR6_MASK;
        vmcb_page.control.intercept_exceptions = 0;
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        assert_ok!(unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| {
                svm_maybe_interrupt(vmcb, &local_apic, &mut nmi, false)
            })
        });
        expect_true!(
            nmi == SoftwareNmiState {
                state: NmiState::CompletingIret {
                    iret_rip: IRET_RIP,
                    forced_step: Some(ForcedIretStep { saved_tf: true, saved_dr6_user: 0 }),
                },
                pending: true,
            }
        );

        // Error return (reserved vector) must not leak forced `TF = 1` or exception intercepts.
        nmi = SoftwareNmiState {
            state: NmiState::CompletingIret { iret_rip: IRET_RIP, forced_step: None },
            pending: true,
        };
        assert_ok!(local_apic.interrupt_tracker.track(RESERVED_VEC));
        vmcb_page.control.event_inj = EventInj::NONE;
        vmcb_page.save.rflags = X86_FLAGS_IF;
        vmcb_page.control.intercept_exceptions = 0;
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        expect_err!(
            unsafe {
                with_vmcb(&mut vmcb_page, |vmcb| {
                    svm_maybe_interrupt(vmcb, &local_apic, &mut nmi, false)
                })
            },
            Status::NOT_SUPPORTED
        );
        expect_eq!(vmcb_page.save.rflags & X86_FLAGS_TF, 0u64);
        expect_eq!(vmcb_page.control.intercept_exceptions, 0u32);
        expect_true!(
            nmi == SoftwareNmiState {
                state: NmiState::CompletingIret { iret_rip: IRET_RIP, forced_step: None },
                pending: true,
            }
        );

        // 6. External interrupt injected while `CompletingIret` reverts to `Masked` +
        //    `INTERCEPT_IRET` without forcing `TF = 1` or `NMI_IRET_STEP_EXCP_MASK`.
        assert_ok!(local_apic.interrupt_tracker.track(EXT_VEC));
        vmcb_page.control.event_inj = EventInj::NONE;
        vmcb_page.control.intercept_misc1 &= !INTERCEPT_MISC1_IRET;
        vmcb_page.control.intercept_exceptions = 0;
        vmcb_page.save.rflags = X86_FLAGS_IF;
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        assert_ok!(unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| {
                svm_maybe_interrupt(vmcb, &local_apic, &mut nmi, false)
            })
        });
        expect_eq!(vmcb_page.control.event_inj.vector(), EXT_VEC as u8);
        expect_true!((vmcb_page.control.intercept_misc1 & INTERCEPT_MISC1_IRET) != 0);
        expect_eq!(vmcb_page.save.rflags & X86_FLAGS_TF, 0u64);
        expect_eq!(vmcb_page.control.intercept_exceptions, 0u32);
        expect_true!(nmi == SoftwareNmiState { state: NmiState::Masked, pending: true });

        // 7. Once `Unmasked` with `nmi.pending == true`: occupied `event_inj` arms `INTERCEPT_IRET`
        //    without clobbering `event_inj`, and empty `event_inj` delivers the latched NMI while
        //    arming VINTR if an external IRQ is simultaneously pending.
        nmi = SoftwareNmiState { state: NmiState::Unmasked, pending: true };
        vmcb_page.control.event_inj = EventInj::exception(X86_INT_DEBUG.0, None);
        vmcb_page.control.intercept_misc1 &= !INTERCEPT_MISC1_IRET;
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        assert_ok!(unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| {
                svm_maybe_interrupt(vmcb, &local_apic, &mut nmi, false)
            })
        });
        expect_eq!(vmcb_page.control.event_inj.0, EventInj::exception(X86_INT_DEBUG.0, None).0);
        expect_true!((vmcb_page.control.intercept_misc1 & INTERCEPT_MISC1_IRET) != 0);
        expect_true!(nmi == SoftwareNmiState { state: NmiState::Unmasked, pending: true });

        local_apic.inject_gp_fault();
        assert_ok!(local_apic.interrupt_tracker.track(EXT_VEC));
        vmcb_page.control.event_inj = EventInj::NONE;
        vmcb_page.control.intercept_misc1 &= !INTERCEPT_MISC1_IRET;
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        assert_ok!(unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| {
                vmcb.interrupt_window_exiting(false);
                svm_maybe_interrupt(vmcb, &local_apic, &mut nmi, false)
            })
        });
        expect_eq!(vmcb_page.control.event_inj.0, EventInj::nmi().0);
        expect_true!((vmcb_page.control.intercept_misc1 & INTERCEPT_MISC1_IRET) != 0);
        expect_true!((vmcb_page.control.intercept_misc1 & INTERCEPT_MISC1_VINTR) != 0);
        expect_true!(vmcb_page.control.int_ctl.v_irq());
        expect_true!(nmi == SoftwareNmiState { state: NmiState::Masked, pending: false });
        expect_eq!(unwrap_some!(unwrap_ok!(local_apic.pop_next_interrupt())), EXT_VEC);
        expect_true!(unwrap_ok!(local_apic.pop_next_interrupt()).is_none());

        // 8. `INT_STATE_INTERRUPT_SHADOW` (`STI` / `MOV SS`) must also defer software NMI
        //    injection (both fresh `try_pop(NMI)` and latched `nmi.pending`): arm a 1-instruction
        //    `VINTR` exit window when `Unmasked` with `RFLAGS.IF == 1` (plus `INTERCEPT_IRET` when
        //    `RFLAGS.IF == 0`), never starve pending `#GP(0)`, and clear stale `VINTR` when the NMI
        //    finally delivers with no pending external IRQ.
        nmi = SoftwareNmiState { state: NmiState::Unmasked, pending: false };
        assert_ok!(local_apic.interrupt_tracker.track(NMI_VEC));
        vmcb_page.control.event_inj = EventInj::NONE;
        vmcb_page.control.intercept_misc1 &= !INTERCEPT_MISC1_IRET;
        vmcb_page.save.rflags = X86_FLAGS_IF;
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        assert_ok!(unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| {
                vmcb.interrupt_window_exiting(false);
                vmcb.vmcb_mut().control.int_state = INT_STATE_INTERRUPT_SHADOW;
                svm_maybe_interrupt(vmcb, &local_apic, &mut nmi, false)
            })
        });
        expect_false!(vmcb_page.control.event_inj.is_valid());
        expect_true!(nmi == SoftwareNmiState { state: NmiState::Unmasked, pending: true });
        expect_true!((vmcb_page.control.intercept_misc1 & INTERCEPT_MISC1_VINTR) != 0);
        expect_true!(vmcb_page.control.int_ctl.v_irq());
        expect_eq!(vmcb_page.control.intercept_misc1 & INTERCEPT_MISC1_IRET, 0u32);
        expect_true!(unwrap_ok!(local_apic.pop_next_interrupt()).is_none());

        // Shadow-deferred latched unmasked NMI must still let pending `#GP(0)` inject cleanly.
        local_apic.inject_gp_fault();
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        assert_ok!(unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| {
                vmcb.interrupt_window_exiting(false);
                svm_maybe_interrupt(vmcb, &local_apic, &mut nmi, false)
            })
        });
        expect_eq!(vmcb_page.control.event_inj.0, EventInj::exception(GP_VEC as u8, Some(0)).0);
        expect_true!(nmi == SoftwareNmiState { state: NmiState::Unmasked, pending: true });
        expect_true!((vmcb_page.control.intercept_misc1 & INTERCEPT_MISC1_IRET) != 0);
        expect_true!(unwrap_ok!(local_apic.pop_next_interrupt()).is_none());

        // Under `RFLAGS.IF == 0` (`MOV SS` with interrupts disabled), arm both `VINTR` and
        // `INTERCEPT_IRET`.
        vmcb_page.control.event_inj = EventInj::NONE;
        vmcb_page.control.intercept_misc1 &= !INTERCEPT_MISC1_IRET;
        vmcb_page.save.rflags = 0;
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        assert_ok!(unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| {
                vmcb.interrupt_window_exiting(false);
                svm_maybe_interrupt(vmcb, &local_apic, &mut nmi, false)
            })
        });
        expect_false!(vmcb_page.control.event_inj.is_valid());
        expect_true!((vmcb_page.control.intercept_misc1 & INTERCEPT_MISC1_VINTR) != 0);
        expect_true!(vmcb_page.control.int_ctl.v_irq());
        expect_true!((vmcb_page.control.intercept_misc1 & INTERCEPT_MISC1_IRET) != 0);
        expect_true!(nmi == SoftwareNmiState { state: NmiState::Unmasked, pending: true });

        // Once the shadow clears with no pending external IRQ, inject NMI and clear stale `VINTR`.
        vmcb_page.control.intercept_misc1 &= !INTERCEPT_MISC1_IRET;
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        assert_ok!(unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| {
                vmcb.vmcb_mut().control.int_state = 0;
                svm_maybe_interrupt(vmcb, &local_apic, &mut nmi, false)
            })
        });
        expect_eq!(vmcb_page.control.event_inj.0, EventInj::nmi().0);
        expect_true!((vmcb_page.control.intercept_misc1 & INTERCEPT_MISC1_IRET) != 0);
        expect_eq!(vmcb_page.control.intercept_misc1 & INTERCEPT_MISC1_VINTR, 0u32);
        expect_false!(vmcb_page.control.int_ctl.v_irq());
        expect_true!(nmi == SoftwareNmiState { state: NmiState::Masked, pending: false });
    }

    /// Verifies hardware `VNMI` injection, coalescing, VINTR arming, and masked exception progress.
    #[test]
    fn hardware_vnmi_injection_and_coalescing() {
        const EXT_VEC: u32 = X86_INT_PLATFORM_BASE.0 as u32;
        const NMI_VEC: u32 = X86_INT_NMI.0 as u32;
        const GP_VEC: u32 = X86_INT_GP_FAULT.0 as u32;
        const UD_VEC: u32 = X86_INT_INVALID_OP.0 as u32;

        let mut vmcb_page = PagePtr::<Vmcb>::new();
        assert_ok!(vmcb_page.alloc());
        stack_pin_init!(let local_apic = LocalApicState::init());
        let mut nmi = SoftwareNmiState::default();

        // 1. Immediate `V_NMI` (`V_NMI_MASK == 0`, empty `event_inj`) sets `IntCtl::V_NMI`
        //    without `INTERCEPT_IRET` and clears lower-priority `#GP(0)`.
        assert_ok!(local_apic.interrupt_tracker.track(NMI_VEC));
        local_apic.inject_gp_fault();
        vmcb_page.control.event_inj = EventInj::NONE;
        vmcb_page.control.intercept_misc1 &= !INTERCEPT_MISC1_IRET;
        vmcb_page.control.int_ctl = IntCtl(IntCtl::V_NMI_ENABLE);
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        assert_ok!(unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| svm_maybe_interrupt(vmcb, &local_apic, &mut nmi, true))
        });
        expect_false!(vmcb_page.control.event_inj.is_valid());
        expect_false!((vmcb_page.control.intercept_misc1 & INTERCEPT_MISC1_IRET) != 0);
        expect_true!((vmcb_page.control.int_ctl.0 & IntCtl::V_NMI) != 0);
        expect_true!(nmi == SoftwareNmiState::default());
        expect_true!(unwrap_ok!(local_apic.pop_next_interrupt()).is_none());

        // 2. Duplicate NMI while `V_NMI` is already latched (`V_NMI_MASK == 0`) coalesces.
        assert_ok!(local_apic.interrupt_tracker.track(NMI_VEC));
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        assert_ok!(unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| svm_maybe_interrupt(vmcb, &local_apic, &mut nmi, true))
        });
        expect_false!((vmcb_page.control.intercept_misc1 & INTERCEPT_MISC1_IRET) != 0);
        expect_true!((vmcb_page.control.int_ctl.0 & IntCtl::V_NMI) != 0);
        expect_true!(unwrap_ok!(local_apic.pop_next_interrupt()).is_none());

        // 3. Already-latched unmasked `V_NMI` with empty `event_inj` takes priority over `#GP(0)`.
        local_apic.inject_gp_fault();
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        assert_ok!(unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| svm_maybe_interrupt(vmcb, &local_apic, &mut nmi, true))
        });
        expect_false!(vmcb_page.control.event_inj.is_valid());
        expect_true!(unwrap_ok!(local_apic.pop_next_interrupt()).is_none());

        // 4. When `V_NMI_MASK == 1`, latching or coalescing `V_NMI` still pops and injects
        //    pending `#GP(0)` / `#UD` exceptions without starving.
        for (int_ctl, excp_vec, expected_inj) in [
            (
                IntCtl(IntCtl::V_NMI_ENABLE | IntCtl::V_NMI_MASK),
                GP_VEC,
                EventInj::exception(GP_VEC as u8, Some(0)),
            ),
            (
                IntCtl(IntCtl::V_NMI_ENABLE | IntCtl::V_NMI_MASK | IntCtl::V_NMI),
                UD_VEC,
                EventInj::exception(UD_VEC as u8, None),
            ),
        ] {
            assert_ok!(local_apic.interrupt_tracker.track(NMI_VEC));
            assert_ok!(local_apic.interrupt_tracker.track(excp_vec));
            vmcb_page.control.event_inj = EventInj::NONE;
            vmcb_page.control.int_ctl = int_ctl;
            // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks on return.
            assert_ok!(unsafe {
                with_vmcb(&mut vmcb_page, |vmcb| {
                    svm_maybe_interrupt(vmcb, &local_apic, &mut nmi, true)
                })
            });
            expect_true!((vmcb_page.control.int_ctl.0 & IntCtl::V_NMI) != 0);
            expect_eq!(vmcb_page.control.event_inj.0, expected_inj.0);
            expect_true!(unwrap_ok!(local_apic.pop_next_interrupt()).is_none());
        }

        // 5. Occupied `event_inj` latches `V_NMI` without disturbing `event_inj`.
        assert_ok!(local_apic.interrupt_tracker.track(NMI_VEC));
        vmcb_page.control.event_inj = EventInj::interrupt(EXT_VEC as u8);
        vmcb_page.control.int_ctl = IntCtl(IntCtl::V_NMI_ENABLE);
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        assert_ok!(unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| svm_maybe_interrupt(vmcb, &local_apic, &mut nmi, true))
        });
        expect_eq!(vmcb_page.control.event_inj.vector(), EXT_VEC as u8);
        expect_true!((vmcb_page.control.int_ctl.0 & IntCtl::V_NMI) != 0);
        expect_true!(unwrap_ok!(local_apic.pop_next_interrupt()).is_none());

        // 6. Newly popped `V_NMI` + pending external IRQ arms VINTR while keeping the IRQ queued
        //    so it is not stranded after the guest returns from the NMI handler via native `IRET`.
        assert_ok!(local_apic.interrupt_tracker.track(NMI_VEC));
        assert_ok!(local_apic.interrupt_tracker.track(EXT_VEC));
        vmcb_page.control.event_inj = EventInj::NONE;
        vmcb_page.control.int_ctl = IntCtl(IntCtl::V_NMI_ENABLE);
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        assert_ok!(unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| {
                vmcb.interrupt_window_exiting(false);
                svm_maybe_interrupt(vmcb, &local_apic, &mut nmi, true)
            })
        });
        expect_false!(vmcb_page.control.event_inj.is_valid());
        expect_true!((vmcb_page.control.int_ctl.0 & IntCtl::V_NMI) != 0);
        expect_true!((vmcb_page.control.intercept_misc1 & INTERCEPT_MISC1_VINTR) != 0);
        expect_true!(vmcb_page.control.int_ctl.v_irq());
        expect_true!(local_apic.interrupt_tracker.pending_in_range(EXT_VEC, EXT_VEC + 1));

        // 7. Already-latched unmasked `V_NMI` + pending external IRQ also arms VINTR without
        //    consuming the external IRQ.
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        assert_ok!(unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| {
                vmcb.interrupt_window_exiting(false);
                svm_maybe_interrupt(vmcb, &local_apic, &mut nmi, true)
            })
        });
        expect_false!(vmcb_page.control.event_inj.is_valid());
        expect_true!((vmcb_page.control.int_ctl.0 & IntCtl::V_NMI) != 0);
        expect_true!((vmcb_page.control.intercept_misc1 & INTERCEPT_MISC1_VINTR) != 0);
        expect_true!(vmcb_page.control.int_ctl.v_irq());
        expect_eq!(unwrap_some!(unwrap_ok!(local_apic.pop_next_interrupt())), EXT_VEC);

        // 8. `INT_STATE_INTERRUPT_SHADOW` (`STI` / `MOV SS`) suppresses `V_NMI` in hardware, so
        //    `svm_maybe_interrupt` must not discard pending `#GP(0)` / `#UD` (neither on newly
        //    popped `NMI` nor with `V_NMI` already latched) until the shadow clears.
        assert_ok!(local_apic.interrupt_tracker.track(NMI_VEC));
        local_apic.inject_gp_fault();
        vmcb_page.control.event_inj = EventInj::NONE;
        vmcb_page.control.int_ctl = IntCtl(IntCtl::V_NMI_ENABLE);
        vmcb_page.save.rflags = X86_FLAGS_IF;
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        assert_ok!(unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| {
                vmcb.interrupt_window_exiting(false);
                vmcb.vmcb_mut().control.int_state = INT_STATE_INTERRUPT_SHADOW;
                svm_maybe_interrupt(vmcb, &local_apic, &mut nmi, true)
            })
        });
        expect_true!((vmcb_page.control.int_ctl.0 & IntCtl::V_NMI) != 0);
        expect_eq!(vmcb_page.control.event_inj.0, EventInj::exception(GP_VEC as u8, Some(0)).0);
        expect_true!(unwrap_ok!(local_apic.pop_next_interrupt()).is_none());

        assert_ok!(local_apic.interrupt_tracker.track(UD_VEC));
        vmcb_page.control.event_inj = EventInj::NONE;
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        assert_ok!(unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| svm_maybe_interrupt(vmcb, &local_apic, &mut nmi, true))
        });
        expect_true!((vmcb_page.control.int_ctl.0 & IntCtl::V_NMI) != 0);
        expect_eq!(vmcb_page.control.event_inj.0, EventInj::exception(UD_VEC as u8, None).0);
        expect_true!(unwrap_ok!(local_apic.pop_next_interrupt()).is_none());

        // Once the shadow clears, latched unmasked `V_NMI` retakes priority over `#GP(0)`.
        local_apic.inject_gp_fault();
        vmcb_page.control.event_inj = EventInj::NONE;
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        assert_ok!(unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| {
                vmcb.vmcb_mut().control.int_state = 0;
                svm_maybe_interrupt(vmcb, &local_apic, &mut nmi, true)
            })
        });
        expect_false!(vmcb_page.control.event_inj.is_valid());
        expect_true!((vmcb_page.control.int_ctl.0 & IntCtl::V_NMI) != 0);
        expect_true!(unwrap_ok!(local_apic.pop_next_interrupt()).is_none());
    }

    /// Verifies `svm_complete_interrupts` drops `TYPE_SOFT_INT` and unadvanced `#BP`/`#OF`.
    #[test]
    fn exit_int_info_completion() {
        const GUEST_RIP: u64 = 0x4000;

        let mut vmcb_page = PagePtr::<Vmcb>::new();
        assert_ok!(vmcb_page.alloc());
        let mut nmi_state = NmiState::Unmasked;

        // 1. Software interrupt (`INT n`) and unadvanced `#BP`/`#OF` clear without re-injection.
        for (exit_int, next_rip) in [
            (EventInj::soft_int(0x80), 0u64),
            (EventInj::soft_int(0x80), GUEST_RIP + 2),
            (EventInj::exception(X86_INT_BREAKPOINT.0, None), 0u64),
            (EventInj::exception(X86_INT_BREAKPOINT.0, None), GUEST_RIP),
            (EventInj::exception(X86_INT_OVERFLOW.0, None), 0u64),
            (EventInj::exception(X86_INT_OVERFLOW.0, None), GUEST_RIP),
        ] {
            vmcb_page.save.rip = GUEST_RIP;
            vmcb_page.control.next_rip = next_rip;
            vmcb_page.control.exit_code = ExitCode::NPF;
            vmcb_page.control.event_inj = EventInj::NONE;
            vmcb_page.control.exit_int_info = exit_int;
            // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks on return.
            unsafe {
                with_vmcb(&mut vmcb_page, |vmcb| {
                    svm_complete_interrupts(vmcb, &mut nmi_state, false);
                });
            }
            expect_false!(vmcb_page.control.exit_int_info.is_valid());
            expect_false!(vmcb_page.control.event_inj.is_valid());
        }

        // 2. External interrupts, fault exceptions, and advanced `#BP`/`#OF` are re-injected.
        for (exit_int, next_rip) in [
            (EventInj::interrupt(X86_INT_PLATFORM_BASE.0), 0u64),
            (EventInj::exception(X86_INT_GP_FAULT.0, Some(0)), 0u64),
            (EventInj::exception(X86_INT_BREAKPOINT.0, None), GUEST_RIP + 1),
            (EventInj::exception(X86_INT_OVERFLOW.0, None), GUEST_RIP + 1),
        ] {
            vmcb_page.save.rip = GUEST_RIP;
            vmcb_page.control.next_rip = next_rip;
            vmcb_page.control.exit_code = ExitCode::NPF;
            vmcb_page.control.event_inj = EventInj::NONE;
            vmcb_page.control.exit_int_info = exit_int;
            // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks on return.
            unsafe {
                with_vmcb(&mut vmcb_page, |vmcb| {
                    svm_complete_interrupts(vmcb, &mut nmi_state, false);
                });
            }
            expect_false!(vmcb_page.control.exit_int_info.is_valid());
            expect_eq!(vmcb_page.control.event_inj.0, exit_int.0);
        }

        // 3. Interrupted NMI delivery re-injects and updates software or hardware NMI masking.
        vmcb_page.control.exit_code = ExitCode::NPF;
        vmcb_page.control.event_inj = EventInj::NONE;
        vmcb_page.control.exit_int_info = EventInj::nmi();
        vmcb_page.control.intercept_misc1 &= !INTERCEPT_MISC1_IRET;
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| {
                svm_complete_interrupts(vmcb, &mut nmi_state, false);
            });
        }
        expect_false!(vmcb_page.control.exit_int_info.is_valid());
        expect_eq!(vmcb_page.control.event_inj.0, EventInj::nmi().0);
        expect_true!(nmi_state == NmiState::Masked);
        expect_true!((vmcb_page.control.intercept_misc1 & INTERCEPT_MISC1_IRET) != 0);

        nmi_state = NmiState::Unmasked;
        vmcb_page.control.exit_code = ExitCode::NPF;
        vmcb_page.control.event_inj = EventInj::NONE;
        vmcb_page.control.exit_int_info = EventInj::nmi();
        vmcb_page.control.intercept_misc1 &= !INTERCEPT_MISC1_IRET;
        vmcb_page.control.int_ctl = IntCtl(IntCtl::V_NMI_ENABLE);
        // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks across return.
        unsafe {
            with_vmcb(&mut vmcb_page, |vmcb| {
                svm_complete_interrupts(vmcb, &mut nmi_state, true);
            });
        }
        expect_false!(vmcb_page.control.exit_int_info.is_valid());
        expect_eq!(vmcb_page.control.event_inj.0, EventInj::nmi().0);
        expect_true!(nmi_state == NmiState::Unmasked);
        expect_false!((vmcb_page.control.intercept_misc1 & INTERCEPT_MISC1_IRET) != 0);
        expect_true!((vmcb_page.control.int_ctl.0 & IntCtl::V_NMI_MASK) != 0);

        // 4. `ExitCode::INVALID` and `ExitCode::BUSY` leave `event_inj` untouched.
        for bad_exit in [ExitCode::INVALID, ExitCode::BUSY] {
            vmcb_page.control.exit_code = bad_exit;
            vmcb_page.control.event_inj = EventInj::NONE;
            vmcb_page.control.exit_int_info = EventInj::interrupt(X86_INT_PLATFORM_BASE.0);
            // SAFETY: Closure never blocks, re-enables interrupts, or holds spinlocks on return.
            unsafe {
                with_vmcb(&mut vmcb_page, |vmcb| {
                    svm_complete_interrupts(vmcb, &mut nmi_state, false);
                });
            }
            expect_false!(vmcb_page.control.event_inj.is_valid());
        }
    }

    /// Verifies `INTERCEPT_DR_LAZY_MASK` and `enable_guest_dr` lazy DR0..DR3 allocation.
    #[test]
    fn lazy_dr_intercept_and_enable() {
        for dr in 0u8..=3 {
            expect_true!((INTERCEPT_DR_LAZY_MASK & intercept_dr_read(dr)) != 0);
            expect_true!((INTERCEPT_DR_LAZY_MASK & intercept_dr_write(dr)) != 0);
        }
        expect_true!((INTERCEPT_DR_LAZY_MASK & intercept_dr_write(5)) != 0);
        expect_true!((INTERCEPT_DR_LAZY_MASK & intercept_dr_write(7)) != 0);
        expect_eq!(INTERCEPT_DR_LAZY_MASK & intercept_dr_read(6), 0u32);
        expect_eq!(INTERCEPT_DR_LAZY_MASK & intercept_dr_write(6), 0u32);

        let mut vmcb_page = PagePtr::<Vmcb>::new();
        assert_ok!(vmcb_page.alloc());
        vmcb_page.control.intercept_dr = INTERCEPT_DR_LAZY_MASK;
        vmcb_page.save.rip = 0x7000;

        let mut guest_dr: Option<kalloc::Box<[u64; HW_DEBUG_REGISTERS_COUNT]>> = None;
        assert_ok!(enable_guest_dr(&mut vmcb_page, &mut guest_dr));
        expect_eq!(vmcb_page.control.intercept_dr, 0u32);
        expect_eq!(vmcb_page.save.rip, 0x7000u64);
        let dr = unwrap_some!(guest_dr.as_deref_mut());
        expect_true!(*dr == [0u64; HW_DEBUG_REGISTERS_COUNT]);
        dr[0] = 0xdead_beef;

        // Calling `enable_guest_dr` again is idempotent and preserves existing `guest_dr` values.
        vmcb_page.control.intercept_dr = INTERCEPT_DR_LAZY_MASK;
        assert_ok!(enable_guest_dr(&mut vmcb_page, &mut guest_dr));
        expect_eq!(vmcb_page.control.intercept_dr, 0u32);
        let dr = unwrap_some!(guest_dr.as_deref());
        expect_eq!(dr[0], 0xdead_beefu64);
    }
}
