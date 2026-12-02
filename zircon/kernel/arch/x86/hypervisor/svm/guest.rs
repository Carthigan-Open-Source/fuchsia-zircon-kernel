// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! AMD SVM per-guest state (SVM lifecycle, 12 KiB IOPM, and 8 KiB MSRPM).

use zx_status::Status;

use super::cpu_state::{alloc_svm_state, broadcast_svm_tlb_shootdown, free_svm_state};
use crate::arch_rs::x86::feature::{X86_FEATURE_RDTSCP, x86_feature_test};
use crate::arch_rs::x86::registers::{
    X86_MSR_IA32_CSTAR, X86_MSR_IA32_FMASK, X86_MSR_IA32_FS_BASE, X86_MSR_IA32_GS_BASE,
    X86_MSR_IA32_KERNEL_GS_BASE, X86_MSR_IA32_LSTAR, X86_MSR_IA32_PAT, X86_MSR_IA32_STAR,
    X86_MSR_IA32_SYSENTER_CS, X86_MSR_IA32_SYSENTER_EIP, X86_MSR_IA32_SYSENTER_ESP,
    X86_MSR_IA32_TSC_AUX,
};
use crate::hypervisor::page::ContiguousPages;
use crate::kernel::types::PAddr;

/// Size of the AMD SVM MSR Permission Map (MSRPM) in bytes (2 contiguous 4-KiB pages).
const MSRPM_SIZE: usize = ContiguousPages::<2>::SIZE;

zr::static_assert!(ContiguousPages::<3>::SIZE == 12 * 1024);
zr::static_assert!(MSRPM_SIZE == 8 * 1024);

/// Clears the read and write intercept bits for `msr` in an 8-KiB AMD SVM MSRPM so guest `RDMSR`
/// and `WRMSR` instructions execute directly without causing `#VMEXIT`.
///
/// Layout per AMD APM Vol. 2, Section 15.11:
///
/// - `0x0000_0000..=0x0000_1FFF`: byte offsets `0x0000..0x0800`
/// - `0xC000_0000..=0xC000_1FFF`: byte offsets `0x0800..0x1000`
/// - `0xC001_0000..=0xC001_1FFF`: byte offsets `0x1000..0x1800`
///
/// Within each 2-KiB range, MSR `base + offset` occupies two bits: bit `2 * offset` intercepts
/// `RDMSR` and bit `2 * offset + 1` intercepts `WRMSR`.
fn msrpm_clear_msr(msrpm: &mut [u8; MSRPM_SIZE], msr: u32) {
    let (block_base, offset) = match msr {
        0x0000_0000..=0x0000_1fff => (0x0000usize, msr as usize),
        0xc000_0000..=0xc000_1fff => (0x0800usize, (msr - 0xc000_0000) as usize),
        0xc001_0000..=0xc001_1fff => (0x1000usize, (msr - 0xc001_0000) as usize),
        _ => panic!("MSR {msr:#x} is outside AMD SVM MSRPM ranges"),
    };
    let byte_index = block_base + (offset / 4);
    let bit_shift = (offset % 4) * 2;
    msrpm[byte_index] &= !(0b11u8 << bit_shift);
}

/// Initializes an 8-KiB AMD SVM MSRPM to intercept all MSRs except those saved/restored by
/// `VMSAVE`/`VMLOAD`, `VMCB.save.g_pat`, and (when `allow_tsc_aux` is true, matching
/// `X86_FEATURE_RDTSCP`) the manual `IA32_TSC_AUX` swap.
///
/// `IA32_EFER` (`0xC000_0080`) intentionally remains intercepted for both reads and writes so the
/// guest never observes `EFER.SVME` and cannot clear `EFER.SVME` or set reserved bits.
fn init_msrpm(msrpm: &mut [u8; MSRPM_SIZE], allow_tsc_aux: bool) {
    msrpm.fill(u8::MAX);

    // Saved/restored automatically by VMSAVE/VMLOAD in `svm_enter_asm`.
    msrpm_clear_msr(msrpm, X86_MSR_IA32_SYSENTER_CS);
    msrpm_clear_msr(msrpm, X86_MSR_IA32_SYSENTER_ESP);
    msrpm_clear_msr(msrpm, X86_MSR_IA32_SYSENTER_EIP);
    msrpm_clear_msr(msrpm, X86_MSR_IA32_STAR);
    msrpm_clear_msr(msrpm, X86_MSR_IA32_LSTAR);
    msrpm_clear_msr(msrpm, X86_MSR_IA32_CSTAR);
    msrpm_clear_msr(msrpm, X86_MSR_IA32_FMASK);
    msrpm_clear_msr(msrpm, X86_MSR_IA32_FS_BASE);
    msrpm_clear_msr(msrpm, X86_MSR_IA32_GS_BASE);
    msrpm_clear_msr(msrpm, X86_MSR_IA32_KERNEL_GS_BASE);

    // Saved/restored automatically by hardware in `VMCB.save.g_pat` when Nested Paging is enabled.
    msrpm_clear_msr(msrpm, X86_MSR_IA32_PAT);

    // Swapped manually around `svm_enter_asm` only when `X86_FEATURE_RDTSCP` is present; keep
    // `IA32_TSC_AUX` intercepted otherwise so a guest cannot read or clobber host state.
    if allow_tsc_aux {
        msrpm_clear_msr(msrpm, X86_MSR_IA32_TSC_AUX);
    }
}

/// AMD SVM-specific state owned by a [`Guest`](super::super::guest::Guest).
///
/// Holds one reference on the global per-CPU SVM state (`alloc_svm_state` / `free_svm_state`),
/// the 12 KiB I/O Permission Map (IOPM), and the 8 KiB MSR Permission Map (MSRPM). Dropping
/// `SvmGuestState` calls `free_svm_state` before freeing `iopm` and `msrpm`.
pub(in super::super) struct SvmGuestState {
    iopm: ContiguousPages<3>,
    msrpm: ContiguousPages<2>,
}

impl SvmGuestState {
    /// Initializes AMD SVM state for a new guest.
    ///
    /// # Safety
    ///
    /// - The caller must have verified `SvmInfo::read()`.
    /// - `LK_INIT_LEVEL_KERNEL` initialization must have completed.
    /// - No CPU may be unplugged or hotplug-onlined for the entire span from entry of
    ///   `SvmGuestState::create` (including failure rollback if IOPM/MSRPM allocation fails) until
    ///   `SvmGuestState::drop` returns (see [`alloc_svm_state`] and [`free_svm_state`]).
    /// - Every [`SvmVcpu`](super::vcpu::SvmVcpu) created for this guest must be dropped before
    ///   this `SvmGuestState` is dropped.
    ///
    /// # Postconditions
    ///
    /// - On `Ok(state)`, `state` holds an active reference on the per-CPU SVM state (keeping
    ///   `EFER.SVME`, `VM_HSAVE_PA`, and per-CPU host VMCB pages active on all online CPUs until
    ///   `state` is dropped) and owns allocated 12-KiB IOPM and 8-KiB MSRPM pages.
    pub(in super::super) unsafe fn create() -> Result<Self, Status> {
        // Flush any stale NPT TLB entries if another SVM guest was previously active.
        broadcast_svm_tlb_shootdown();

        // SAFETY: Caller guarantees `LK_INIT_LEVEL_KERNEL` initialization has completed and no CPU
        // is unplugged or hotplug-onlined from entry of `SvmGuestState::create` until
        // `SvmGuestState::drop` returns (including on failure rollback below).
        unsafe { alloc_svm_state() }?;
        let mut free_svm = zr::defer(|| {
            // SAFETY: Caller guarantees `LK_INIT_LEVEL_KERNEL` initialization has completed and no
            // CPU is unplugged or hotplug-onlined across `create`; this matches `alloc_svm_state`
            // above and no VCPUs have been created yet.
            unsafe { free_svm_state() };
        });

        // Allocate the 12 KiB IOPM and 8 KiB MSRPM filled with 0xFF so all I/O port and MSR
        // accesses intercept by default.
        let iopm = ContiguousPages::<3>::alloc(u8::MAX)?;
        let msrpm = ContiguousPages::<2>::alloc(u8::MAX)?;
        free_svm.cancel();

        let msrpm_ptr = msrpm.virtual_address::<[u8; MSRPM_SIZE]>();
        // SAFETY: By `ContiguousPages::alloc` and `ContiguousPages::virtual_address`'s
        // safety-usable invariants, `msrpm_ptr` is a non-null, 4-KiB-aligned pointer to
        // `MSRPM_SIZE` (8 KiB) initialized writable bytes exclusively owned by `msrpm`.
        let msrpm_bytes = unsafe { &mut *msrpm_ptr };
        init_msrpm(msrpm_bytes, x86_feature_test(X86_FEATURE_RDTSCP));

        Ok(Self { iopm, msrpm })
    }

    /// Returns the 4-KiB-aligned physical address of the 12 KiB IOPM.
    #[inline]
    pub(super) fn iopm_address(&self) -> PAddr {
        self.iopm.physical_address()
    }

    /// Returns the 4-KiB-aligned physical address of the 8 KiB MSRPM.
    #[inline]
    pub(super) fn msrpm_address(&self) -> PAddr {
        self.msrpm.physical_address()
    }
}

impl Drop for SvmGuestState {
    fn drop(&mut self) {
        // SAFETY: `SvmGuestState` is only constructed in `SvmGuestState::create` after a matching
        // `alloc_svm_state()` succeeded, and `SvmGuestState::create`'s `# Safety` contract
        // discharges `free_svm_state`'s preconditions (`LK_INIT_LEVEL_KERNEL` complete, dropped at
        // most once per `alloc_svm_state`, every `SvmVcpu` dropped before its `Guest`, and no CPU
        // unplugged or hotplug-onlined across `create` through `drop`).
        unsafe { free_svm_state() };
    }
}

/// Unit tests for AMD SVM per-guest MSRPM and IOPM configuration.
#[cfg(ktest)]
#[unittest::suite(name = "x86_svm_guest")]
mod tests {
    use unittest::{expect_false, expect_true, unwrap_ok};

    use super::{ContiguousPages, MSRPM_SIZE, init_msrpm};
    use crate::arch_rs::x86::registers::{
        X86_MSR_AMD_VM_CR, X86_MSR_AMD_VM_HSAVE_PA, X86_MSR_IA32_APIC_BASE, X86_MSR_IA32_CSTAR,
        X86_MSR_IA32_EFER, X86_MSR_IA32_FMASK, X86_MSR_IA32_FS_BASE, X86_MSR_IA32_GS_BASE,
        X86_MSR_IA32_KERNEL_GS_BASE, X86_MSR_IA32_LSTAR, X86_MSR_IA32_MISC_ENABLE,
        X86_MSR_IA32_PAT, X86_MSR_IA32_STAR, X86_MSR_IA32_SYSENTER_CS, X86_MSR_IA32_SYSENTER_EIP,
        X86_MSR_IA32_SYSENTER_ESP, X86_MSR_IA32_TSC_AUX,
    };

    fn is_msr_intercepted(msrpm: &[u8; MSRPM_SIZE], msr: u32) -> (bool, bool) {
        let (block_base, offset) = match msr {
            0x0000_0000..=0x0000_1fff => (0x0000usize, msr as usize),
            0xc000_0000..=0xc000_1fff => (0x0800usize, (msr - 0xc000_0000) as usize),
            0xc001_0000..=0xc001_1fff => (0x1000usize, (msr - 0xc001_0000) as usize),
            _ => unreachable!(),
        };
        let byte = msrpm[block_base + (offset / 4)];
        let shift = (offset % 4) * 2;
        ((byte & (1u8 << shift)) != 0, (byte & (1u8 << (shift + 1))) != 0)
    }

    /// Verifies MSRPM clears passthrough MSRs while keeping IA32_EFER and private MSRs intercepted.
    #[test]
    fn msrpm_passthrough_and_efer_intercept() {
        let pages = unwrap_ok!(ContiguousPages::<2>::alloc(0));
        // SAFETY: By `ContiguousPages::alloc` and `ContiguousPages::virtual_address`'s
        // safety-usable invariants, `virtual_address` points to `MSRPM_SIZE` (8 KiB) of
        // initialized writable memory exclusively owned by `pages`.
        let msrpm = unsafe { &mut *pages.virtual_address::<[u8; MSRPM_SIZE]>() };

        let always_passthrough = [
            X86_MSR_IA32_SYSENTER_CS,
            X86_MSR_IA32_SYSENTER_ESP,
            X86_MSR_IA32_SYSENTER_EIP,
            X86_MSR_IA32_PAT,
            X86_MSR_IA32_STAR,
            X86_MSR_IA32_LSTAR,
            X86_MSR_IA32_CSTAR,
            X86_MSR_IA32_FMASK,
            X86_MSR_IA32_FS_BASE,
            X86_MSR_IA32_GS_BASE,
            X86_MSR_IA32_KERNEL_GS_BASE,
        ];
        let always_intercepted = [
            X86_MSR_IA32_EFER,
            X86_MSR_IA32_APIC_BASE,
            X86_MSR_IA32_MISC_ENABLE,
            X86_MSR_AMD_VM_CR,
            X86_MSR_AMD_VM_HSAVE_PA,
        ];

        for allow_tsc_aux in [false, true] {
            init_msrpm(msrpm, allow_tsc_aux);
            for msr in always_passthrough {
                let (rd, wr) = is_msr_intercepted(msrpm, msr);
                expect_false!(rd);
                expect_false!(wr);
            }
            for msr in always_intercepted {
                let (rd, wr) = is_msr_intercepted(msrpm, msr);
                expect_true!(rd);
                expect_true!(wr);
            }
            let (tsc_rd, tsc_wr) = is_msr_intercepted(msrpm, X86_MSR_IA32_TSC_AUX);
            if allow_tsc_aux {
                expect_false!(tsc_rd);
                expect_false!(tsc_wr);
            } else {
                expect_true!(tsc_rd);
                expect_true!(tsc_wr);
            }
        }
    }
}
