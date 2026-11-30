// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Intel VMX per-guest state (VMXON lifecycle and MSR bitmaps).

use zx_status::Status;

use super::invalidate::ept_pointer_from_pml4;
use super::vmx_cpu_state::{VmxInfo, VmxPage, alloc_vmx_state, broadcast_invept, free_vmx_state};
use crate::arch_rs::x86::registers::{
    X86_MSR_IA32_EFER, X86_MSR_IA32_FMASK, X86_MSR_IA32_FS_BASE, X86_MSR_IA32_GS_BASE,
    X86_MSR_IA32_KERNEL_GS_BASE, X86_MSR_IA32_LSTAR, X86_MSR_IA32_PAT, X86_MSR_IA32_STAR,
    X86_MSR_IA32_SYSENTER_CS, X86_MSR_IA32_SYSENTER_EIP, X86_MSR_IA32_SYSENTER_ESP,
    X86_MSR_IA32_TSC_AUX,
};
use crate::hypervisor::aspace::GuestPhysicalAspace;
use crate::kernel::types::PAddr;

/// Clears the bits for `msr` in the MSR bitmaps, so that guest reads and writes of `msr` do not
/// cause VM exits.
///
/// # Safety
///
/// `msr_bitmaps` must point to an allocated 4KiB MSR bitmaps page (valid for reads and writes of
/// 4KiB within a single allocation), with exclusive access for the duration of the call.
unsafe fn ignore_msr(mut msr_bitmaps: *mut u8, msr: u32) {
    // From Volume 3, Section 24.6.9.
    if msr >= 0xc0000000 {
        msr_bitmaps = msr_bitmaps.wrapping_add(1 << 10);
    }

    let msr_low = (msr & 0x1fff) as u16;
    let msr_byte = usize::from(msr_low / 8);
    let msr_bit = (msr_low % 8) as u8;

    // Ignore reads to the MSR.
    // SAFETY: The caller guarantees that `msr_bitmaps` is valid for reads and writes of 4KiB with
    // exclusive access. Its read bitmaps are the first 2KiB and write bitmaps the second 2KiB;
    // `msr_low` is at most 0x1fff, so `msr_byte` is less than 1KiB, and the largest offset
    // accessed is 1KiB + 2KiB + 1023 < 4KiB.
    unsafe { *msr_bitmaps.add(msr_byte) &= !(1u8 << msr_bit) };

    // Ignore writes to the MSR.
    msr_bitmaps = msr_bitmaps.wrapping_add(2 << 10);
    // SAFETY: As above.
    unsafe { *msr_bitmaps.add(msr_byte) &= !(1u8 << msr_bit) };
}

/// Intel VMX-specific state owned by a [`Guest`](super::super::guest::Guest).
///
/// Holds one reference on the global per-CPU VMX state (`alloc_vmx_state` / `free_vmx_state`)
/// and the guest's 4 KiB MSR bitmaps page. Dropping `VmxGuestState` calls `free_vmx_state` before
/// freeing `msr_bitmaps_page`.
pub(in super::super) struct VmxGuestState {
    msr_bitmaps_page: VmxPage,
}

impl VmxGuestState {
    /// Initializes VMX state for a new guest backed by `gpa`.
    ///
    /// # Safety
    ///
    /// - The caller must have verified `x86_feature_test(X86_FEATURE_VMX)`.
    /// - `LK_INIT_LEVEL_KERNEL` initialization must have completed.
    /// - No CPU may be unplugged for the entire span from entry of `VmxGuestState::create`
    ///   (including failure rollback if `msr_bitmaps_page.alloc` fails and drops `state`) until
    ///   `VmxGuestState::drop` returns (see [`alloc_vmx_state`] and [`free_vmx_state`]).
    /// - Every [`VmxVcpu`](super::vcpu::VmxVcpu) created for this guest must be dropped (having
    ///   `VMCLEAR`ed its VMCS) before this `VmxGuestState` is dropped.
    ///
    /// Postconditions:
    ///
    /// - On `Ok(state)`, `state` holds an active reference on the per-CPU VMX state (keeping VMXON
    ///   active on all online CPUs with `X86_FEATURE_VMX` and `VmxInfo::vmx_controls` verified
    ///   until `state` is dropped) and owns an allocated 4-KiB MSR bitmaps page.
    pub(in super::super) unsafe fn create(gpa: &GuestPhysicalAspace) -> Result<Self, Status> {
        // Invalidate the EPT across all CPUs.
        let eptp = ept_pointer_from_pml4(gpa.arch_aspace().arch_table_phys().0);
        broadcast_invept(eptp);

        // SAFETY: Caller guarantees `LK_INIT_LEVEL_KERNEL` initialization has completed and no CPU
        // is unplugged from entry of `VmxGuestState::create` until `VmxGuestState::drop` returns
        // (including on failure rollback below).
        unsafe { alloc_vmx_state() }?;

        // Construct `state` immediately so `Drop` calls `free_vmx_state` if allocating the MSR
        // bitmaps page fails below.
        let mut state = Self { msr_bitmaps_page: VmxPage::default() };

        // Set up common MSR bitmaps.
        // SAFETY: The caller verified `X86_FEATURE_VMX` and `alloc_vmx_state` succeeded.
        let vmx_info = unsafe { VmxInfo::new() };
        state.msr_bitmaps_page.alloc(&vmx_info, u8::MAX)?;
        let msr_bitmaps = state.msr_bitmaps_page.virtual_address::<u8>();

        // SAFETY: `msr_bitmaps` points to the 4KiB MSR bitmaps page allocated and initialized
        // above, which `state` exclusively owns.
        unsafe {
            // These are saved/restored by VMCS controls.
            ignore_msr(msr_bitmaps, X86_MSR_IA32_SYSENTER_CS);
            ignore_msr(msr_bitmaps, X86_MSR_IA32_SYSENTER_ESP);
            ignore_msr(msr_bitmaps, X86_MSR_IA32_SYSENTER_EIP);
            ignore_msr(msr_bitmaps, X86_MSR_IA32_PAT);
            ignore_msr(msr_bitmaps, X86_MSR_IA32_EFER);
            ignore_msr(msr_bitmaps, X86_MSR_IA32_FS_BASE);
            ignore_msr(msr_bitmaps, X86_MSR_IA32_GS_BASE);

            // These are saved/restored manually.
            ignore_msr(msr_bitmaps, X86_MSR_IA32_STAR);
            ignore_msr(msr_bitmaps, X86_MSR_IA32_LSTAR);
            ignore_msr(msr_bitmaps, X86_MSR_IA32_FMASK);
            ignore_msr(msr_bitmaps, X86_MSR_IA32_KERNEL_GS_BASE);
            ignore_msr(msr_bitmaps, X86_MSR_IA32_TSC_AUX);
        }

        Ok(state)
    }

    /// Returns the physical address of the MSR bitmaps page.
    #[inline]
    pub(super) fn msr_bitmaps_address(&self) -> PAddr {
        self.msr_bitmaps_page.physical_address()
    }
}

impl Drop for VmxGuestState {
    fn drop(&mut self) {
        // SAFETY: `VmxGuestState` is only constructed in `VmxGuestState::create` immediately after
        // a matching `alloc_vmx_state()` succeeded, and `VmxGuestState::create`'s `# Safety`
        // contract discharges all four `free_vmx_state` preconditions: `LK_INIT_LEVEL_KERNEL`
        // initialization has completed, this drop runs at most once per successful
        // `alloc_vmx_state`, every VMCS created under this guest has been `VMCLEAR`ed (and none
        // exist on failure-path drops inside `create`), and no CPU has been unplugged since entry
        // of `create` or is unplugged until `drop` returns.
        unsafe { free_vmx_state() };
    }
}
