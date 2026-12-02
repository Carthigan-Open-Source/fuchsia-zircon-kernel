// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Register state saved and restored across AMD SVM guest entry and exit.
//!
//! `svm.S` accesses [`SvmState`] at the offsets defined in `<arch/x86/hypervisor/svm_state.h>`.

use core::mem::offset_of;
use zr::static_assert;

use super::super::common::regs::{edx_eax, split_edx_eax};

// LINT.IfChange(svm_state_offsets)
const SVM_HS_VMCB_PA: usize = 0;
const SVM_HS_XCR0: usize = SVM_HS_VMCB_PA + 8;

const SVM_GS_VMCB_PA: usize = SVM_HS_XCR0 + 8;
const SVM_GS_RCX: usize = SVM_GS_VMCB_PA + 8;
const SVM_GS_RDX: usize = SVM_GS_RCX + 8;
const SVM_GS_RBX: usize = SVM_GS_RDX + 8;
const SVM_GS_RBP: usize = SVM_GS_RBX + 8;
const SVM_GS_RSI: usize = SVM_GS_RBP + 8;
const SVM_GS_RDI: usize = SVM_GS_RSI + 8;
const SVM_GS_R8: usize = SVM_GS_RDI + 8;
const SVM_GS_R9: usize = SVM_GS_R8 + 8;
const SVM_GS_R10: usize = SVM_GS_R9 + 8;
const SVM_GS_R11: usize = SVM_GS_R10 + 8;
const SVM_GS_R12: usize = SVM_GS_R11 + 8;
const SVM_GS_R13: usize = SVM_GS_R12 + 8;
const SVM_GS_R14: usize = SVM_GS_R13 + 8;
const SVM_GS_R15: usize = SVM_GS_R14 + 8;
// LINT.ThenChange(
//   //zircon/kernel/arch/x86/include/arch/x86/hypervisor/svm_state.h:svm_state_offsets
// )

/// Host state needed around an AMD SVM `VMRUN`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct SvmHostState {
    /// Physical address of the current CPU's host VMCB page used with `VMSAVE`/`VMLOAD`.
    ///
    /// This must be a dedicated 4-KiB page distinct from `VM_HSAVE_PA`.
    pub(super) vmcb_pa: u64,

    /// Host `XCR0` saved across guest entry when XSAVE is enabled.
    pub(super) xcr0: u64,
}

/// Guest register state not managed automatically by `VMRUN`/`#VMEXIT`.
///
/// `RAX`, `RSP`, `RIP`, `RFLAGS`, and `CR2` are saved and restored directly in the guest VMCB
/// state-save area by hardware.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct SvmGuestState {
    /// Physical address of the guest VMCB page used with `VMLOAD`/`VMRUN`/`VMSAVE`.
    pub(super) vmcb_pa: u64,

    pub(super) rcx: u64,
    pub(super) rdx: u64,
    pub(super) rbx: u64,
    pub(super) rbp: u64,
    pub(super) rsi: u64,
    pub(super) rdi: u64,
    pub(super) r8: u64,
    pub(super) r9: u64,
    pub(super) r10: u64,
    pub(super) r11: u64,
    pub(super) r12: u64,
    pub(super) r13: u64,
    pub(super) r14: u64,
    pub(super) r15: u64,

    /// Guest `XCR0` value.
    pub(super) xcr0: u64,
}

impl SvmGuestState {
    /// Returns the low 32 bits of RCX.
    #[inline]
    pub(super) fn ecx(&self) -> u32 {
        self.rcx as u32
    }

    /// Returns the low 32 bits of RDX.
    #[inline]
    pub(super) fn edx(&self) -> u32 {
        self.rdx as u32
    }

    /// Returns the low 32 bits of RBX.
    #[inline]
    pub(super) fn ebx(&self) -> u32 {
        self.rbx as u32
    }

    /// Combines `EDX` from `self` and `EAX` from `vmcb_rax` into a 64-bit `EDX:EAX` value
    /// (as used by `wrmsr` and `xsetbv`).
    #[inline]
    pub(super) fn edx_eax(&self, vmcb_rax: u64) -> u64 {
        edx_eax(self.edx(), vmcb_rax as u32)
    }

    /// Splits `value` into `EDX:EAX`, writing the low 32 bits into `vmcb_rax` and high 32 bits
    /// into `self.rdx` (zero-extending both registers to match `rdmsr`).
    #[inline]
    pub(super) fn set_edx_eax(&mut self, vmcb_rax: &mut u64, value: u64) {
        (*vmcb_rax, self.rdx) = split_edx_eax(value);
    }
}

/// Register and VMCB pointer state passed to [`svm_enter_asm`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct SvmState {
    pub(super) host_state: SvmHostState,
    pub(super) guest_state: SvmGuestState,
}

static_assert!(offset_of!(SvmState, host_state.vmcb_pa) == SVM_HS_VMCB_PA);
static_assert!(offset_of!(SvmState, host_state.xcr0) == SVM_HS_XCR0);

static_assert!(offset_of!(SvmState, guest_state.vmcb_pa) == SVM_GS_VMCB_PA);
static_assert!(offset_of!(SvmState, guest_state.rcx) == SVM_GS_RCX);
static_assert!(offset_of!(SvmState, guest_state.rdx) == SVM_GS_RDX);
static_assert!(offset_of!(SvmState, guest_state.rbx) == SVM_GS_RBX);
static_assert!(offset_of!(SvmState, guest_state.rbp) == SVM_GS_RBP);
static_assert!(offset_of!(SvmState, guest_state.rsi) == SVM_GS_RSI);
static_assert!(offset_of!(SvmState, guest_state.rdi) == SVM_GS_RDI);
static_assert!(offset_of!(SvmState, guest_state.r8) == SVM_GS_R8);
static_assert!(offset_of!(SvmState, guest_state.r9) == SVM_GS_R9);
static_assert!(offset_of!(SvmState, guest_state.r10) == SVM_GS_R10);
static_assert!(offset_of!(SvmState, guest_state.r11) == SVM_GS_R11);
static_assert!(offset_of!(SvmState, guest_state.r12) == SVM_GS_R12);
static_assert!(offset_of!(SvmState, guest_state.r13) == SVM_GS_R13);
static_assert!(offset_of!(SvmState, guest_state.r14) == SVM_GS_R14);
static_assert!(offset_of!(SvmState, guest_state.r15) == SVM_GS_R15);

// Implemented in assembly (`svm/svm.S`).
unsafe extern "C" {
    /// Enters an AMD SVM guest via `VMRUN` and returns upon `#VMEXIT`.
    ///
    /// Executes `clgi`, sets host `RFLAGS.IF = 1` via `sti` while `GIF == 0` (so physical `INTR`s
    /// remain unmasked in guest mode when `V_INTR_MASKING = 1`), saves additional host state to
    /// `svm_state.host_state.vmcb_pa`, loads additional guest state from
    /// `svm_state.guest_state.vmcb_pa`, loads guest GPRs, executes `vmrun`, saves additional guest
    /// state and guest GPRs, restores additional host state, zeroes guest-controlled GPRs,
    /// optionally refills the return address stack via `x86_ras_fill` when `fill_ras` is `true`,
    /// restores host `RFLAGS` and callee-saved registers, ensures `RFLAGS.IF = 0` via `cli`, and
    /// unconditionally executes `stgi` before returning.
    ///
    /// `svm_enter_asm` does *not* save or restore x87/SSE/AVX/`MXCSR`, `XCR0`, debug registers
    /// (`DR0..DR7` - note `#VMEXIT` resets hardware `DR7` to `0x400`, whereas `ExitCode::INVALID`
    /// preserves pre-entry `DR7`), host `CR2` (`VMRUN` loads guest `CR2` from the guest VMCB into
    /// hardware `CR2` and `#VMEXIT` saves guest `CR2` back to the guest VMCB while leaving guest
    /// `CR2` in hardware `CR2` per AMD APM Vol. 2 Sections 15.5.1, 15.6, and 15.25.8; this is safe
    /// in Zircon because host `CR2` is read only in page-fault handlers before interrupts are
    /// enabled, matching `vmx_enter_asm`), or non-`VMSAVE` MSRs (such as `IA32_TSC_AUX`). Callers
    /// are responsible for switching those around `svm_enter_asm`.
    ///
    /// # Safety
    ///
    /// - Caller must execute at `CPL == 0` with `GIF == 1` on entry, interrupts disabled
    ///   (`RFLAGS.IF == 0`), preemption disabled (e.g., under an active `AutoVmcb`), and
    ///   `RFLAGS.DF == 0`.
    /// - When `fill_ras` is `true`, at least 328 bytes of kernel stack headroom must be available
    ///   below `%rsp` on entry (64 bytes for `svm_enter_asm`'s saved frame and return address at
    ///   `call x86_ras_fill`, plus the 264 bytes below `%rsp` required by `x86_ras_fill` in
    ///   `zircon/kernel/arch/x86/src/x86.rs`).
    /// - SVM must be enabled on the current CPU (`EFER.SVME == 1`) with `VM_HSAVE_PA` set to the
    ///   non-zero, 4-KiB-aligned physical address (`< MAXPHYADDR`) of this CPU's dedicated wired
    ///   RAM HSAVE page.
    /// - `svm_state` must be non-null, properly aligned, mapped, fully initialized for all fields
    ///   read before `vmrun` (`host_state.vmcb_pa`, `guest_state.vmcb_pa`, and guest GPRs), valid
    ///   for reads and writes for the duration of this call, and not concurrently accessed (even
    ///   via raw pointers).
    /// - `svm_state.host_state.vmcb_pa` must be the non-zero, 4-KiB-aligned physical address
    ///   (`< MAXPHYADDR`) of this CPU's dedicated wired RAM host VMCB page (distinct from
    ///   `VM_HSAVE_PA` and from the guest VMCB), fetched on this CPU inside the same
    ///   interrupts-disabled section (`host_vmcb_pa()`), with no concurrent access.
    /// - `svm_state.guest_state.vmcb_pa` must be the non-zero, 4-KiB-aligned physical address
    ///   (`< MAXPHYADDR`) of a wired RAM guest VMCB page with exclusive access by this CPU and no
    ///   enclosing `noalias` Rust `&Vmcb` or `&mut Vmcb` reference live during this call, and
    ///   either:
    ///   - a valid guest VMCB whose control area:
    ///     - enables `NESTED_CTL_NP_ENABLE` (for memory isolation and hardware host `IA32_PAT`
    ///       restore), `INTERCEPT_MISC1_INTR` (with `IntCtl::V_INTR_MASKING` so host IPIs and timer
    ///       interrupts exit via `#VMEXIT(VMEXIT_INTR)` while host `RFLAGS.IF == 1`), and
    ///       `INTERCEPT_MISC1_NMI` (so host NMIs exit via `#VMEXIT(VMEXIT_NMI)` and fire at `stgi`
    ///       rather than entering the guest IDT);
    ///     - follows the ASID/TLB/clean-bit protocol: `guest_asid` and `tlb_control` were obtained
    ///       from `assign_asid` on this physical CPU with interrupts held disabled continuously
    ///       from that call through this one; `VMCB_CLEAN_ASID` is cleared whenever `guest_asid`
    ///       changes; all `control.clean` bits are cleared on the VMCB's first run and whenever
    ///       `assign_asid` reports `clean_all == true` (CPU change, per AMD APM Vol. 2 Section
    ///       15.15); `SvmVcpuAsid::note_tlb_flushed` is called only after this call returns with
    ///       `exit_code != ExitCode::INVALID && exit_code != ExitCode::BUSY`; and on
    ///       `ExitCode::INTR`, host interrupts are re-enabled (dropping `AutoVmcb`) before
    ///       re-entering `VMRUN` so pending LAPIC interrupts are acknowledged and cannot deadlock
    ///       `sync_exec`; and
    ///     - configures `n_cr3`, `iopm_base_pa`, `msrpm_base_pa`, and intercepts so the guest
    ///       cannot violate host memory safety; or
    ///   - a wired 4-KiB VMCB with canonical `VMLOAD` fields guaranteed to fail AMD SVM
    ///     consistency checks with `ExitCode::INVALID` before executing any guest instruction
    ///     (AMD APM Vol. 2, Section 15.5).
    ///
    /// # Postconditions
    ///
    /// - Returns with `GIF == 1`, `RFLAGS.IF == 0`, `RFLAGS.DF == 0`, host `%gs.base` and
    ///   `VMSAVE`/`VMLOAD` state restored, callee-saved GPRs restored, and (when `fill_ras` is
    ///   `true`) the return address stack refilled via `x86_ras_fill` before `stgi` and `ret`.
    /// - On normal `#VMEXIT`, hardware resets `DR7` to `0x400` (`DR7.GD == 0`); on
    ///   `ExitCode::INVALID` before guest entry, hardware preserves the caller's pre-entry `DR7`.
    pub(super) fn svm_enter_asm(svm_state: *mut SvmState, fill_ras: bool);
}

/// Unit tests for [`SvmGuestState`] register accessors.
#[cfg(ktest)]
#[unittest::suite(name = "x86_svm_state")]
mod tests {
    use unittest::expect_eq;

    use super::SvmGuestState;

    /// Verifies 32-bit GPR extractors and `EDX:EAX` split/combine helpers on `SvmGuestState`.
    #[test]
    fn guest_state_register_helpers() {
        let mut gs = SvmGuestState {
            rcx: 0xffff_ffff_1234_5678,
            rdx: 0xdead_beef_89ab_cdef,
            rbx: 0x1122_3344_5566_7788,
            ..SvmGuestState::default()
        };

        expect_eq!(gs.ecx(), 0x1234_5678);
        expect_eq!(gs.edx(), 0x89ab_cdef);
        expect_eq!(gs.ebx(), 0x5566_7788);

        // `edx_eax` masks off the upper 32 bits of both `gs.rdx` and `vmcb_rax`.
        let mut vmcb_rax = 0xaaaa_bbbb_0123_4567u64;
        expect_eq!(gs.edx_eax(vmcb_rax), 0x89ab_cdef_0123_4567);

        // `set_edx_eax` zero-extends both halves into 64-bit registers.
        gs.set_edx_eax(&mut vmcb_rax, 0xfedc_ba98_7654_3210);
        expect_eq!(vmcb_rax, 0x0000_0000_7654_3210);
        expect_eq!(gs.rdx, 0x0000_0000_fedc_ba98);
        expect_eq!(gs.edx_eax(vmcb_rax), 0xfedc_ba98_7654_3210);

        gs.set_edx_eax(&mut vmcb_rax, 0);
        expect_eq!(vmcb_rax, 0);
        expect_eq!(gs.rdx, 0);
    }
}
