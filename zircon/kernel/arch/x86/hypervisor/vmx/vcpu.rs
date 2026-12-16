// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Intel VMX virtual CPU implementation (`VmxVcpu`).

use core::cell::{Cell, UnsafeCell};
use core::mem::{MaybeUninit, align_of, size_of};
use core::ptr::NonNull;
use core::sync::atomic::{AtomicBool, Ordering};
use debug::dprintf;
use pin_init::{Init, init};
use zr::static_assert;
use zx_status::Status;
use zx_types::{zx_port_packet_t, zx_status_t, zx_vaddr_t, zx_vcpu_io_t, zx_vcpu_state_t};

use super::super::common::local_apic::LocalApicState;
use super::super::common::pv::pv_clock_update_system_time;
use super::super::common::regs::{
    apply_user_rflags, read_user_rflags, register_copy, write_io_rax,
};
use super::super::common::vcpu_common::{
    VcpuCommon, mitigate_spectre_v2_exit, mitigate_spectre_v2_return_to_host,
};
use super::super::common::xcr::{
    ExtendedRegisterState, init_extended_register_state, load_extended_registers,
    save_extended_registers,
};
use super::super::vcpu::{Vcpu, VcpuCallbackPtr};
use super::cpu_state::{
    VmxInfo, VmxPage, VmxRegion, X86_MSR_IA32_VMX_CR4_FIXED0, X86_MSR_IA32_VMX_CR4_FIXED1,
    cr_is_invalid,
};
use super::guest::VmxGuestState;
use super::invalidate::{InvVpid, ept_pointer_from_pml4, invvpid};
use super::state::VmxState;
use super::vmcs::{
    AutoVmcs, ENTRY_CTLS_64BIT_MODE, ENTRY_CTLS_LOAD_IA32_EFER, ENTRY_CTLS_LOAD_IA32_PAT,
    EXIT_CTLS_64BIT_MODE, EXIT_CTLS_ACK_INT_ON_EXIT, EXIT_CTLS_LOAD_IA32_EFER,
    EXIT_CTLS_LOAD_IA32_PAT, EXIT_CTLS_SAVE_IA32_EFER, EXIT_CTLS_SAVE_IA32_PAT,
    GUEST_TR_ACCESS_RIGHTS_TSS_BUSY, GUEST_XX_ACCESS_RIGHTS_DEFAULT, GUEST_XX_ACCESS_RIGHTS_L,
    GUEST_XX_ACCESS_RIGHTS_P, GUEST_XX_ACCESS_RIGHTS_TYPE_CODE, GUEST_XX_ACCESS_RIGHTS_TYPE_E,
    GUEST_XX_ACCESS_RIGHTS_TYPE_W, INTERRUPTIBILITY_MOV_SS_BLOCKING, INTERRUPTIBILITY_NMI_BLOCKING,
    INTERRUPTIBILITY_STI_BLOCKING, LINK_POINTER_INVALIDATE, PINBASED_CTLS_EXT_INT_EXITING,
    PINBASED_CTLS_NMI_EXITING, PROCBASED_CTLS_CR3_LOAD_EXITING, PROCBASED_CTLS_CR3_STORE_EXITING,
    PROCBASED_CTLS_CR8_LOAD_EXITING, PROCBASED_CTLS_CR8_STORE_EXITING, PROCBASED_CTLS_HLT_EXITING,
    PROCBASED_CTLS_INT_WINDOW_EXITING, PROCBASED_CTLS_IO_EXITING, PROCBASED_CTLS_MSR_BITMAPS,
    PROCBASED_CTLS_PROCBASED_CTLS2, PROCBASED_CTLS_TPR_SHADOW, PROCBASED_CTLS2_EPT,
    PROCBASED_CTLS2_INVPCID, PROCBASED_CTLS2_PAUSE_LOOP_EXITING, PROCBASED_CTLS2_RDTSCP,
    PROCBASED_CTLS2_UNRESTRICTED_GUEST, PROCBASED_CTLS2_VPID, PROCBASED_CTLS2_X2APIC, VmcsField,
    VmcsField16, VmcsField32, VmcsField64, VmcsFieldXX, X86_MSR_IA32_VMX_ENTRY_CTLS,
    X86_MSR_IA32_VMX_EXIT_CTLS, X86_MSR_IA32_VMX_PINBASED_CTLS, X86_MSR_IA32_VMX_PROCBASED_CTLS,
    X86_MSR_IA32_VMX_PROCBASED_CTLS2, X86_MSR_IA32_VMX_TRUE_ENTRY_CTLS,
    X86_MSR_IA32_VMX_TRUE_EXIT_CTLS, X86_MSR_IA32_VMX_TRUE_PINBASED_CTLS,
    X86_MSR_IA32_VMX_TRUE_PROCBASED_CTLS, cr0_is_invalid, vmclear, vmptrld, vmwrite,
};
use super::vmexit::vmexit_handler;
use crate::arch_rs::x86::descriptor::{
    CODE_64_SELECTOR, DATA_SELECTOR, clear_tss_busy, gdt_get, tss_selector,
};
use crate::arch_rs::x86::feature::{
    x86_cpu_should_l1d_flush_on_vmentry, x86_cpu_should_md_clear_on_user_return,
};
use crate::arch_rs::x86::idt::idt_get_readonly;
use crate::arch_rs::x86::interrupts::{X86_INT_NMI, X86_INT_PLATFORM_BASE};
use crate::arch_rs::x86::mp::{
    PERCPU_CPU_NUM_OFFSET, PERCPU_DEFAULT_TSS_OFFSET, PERCPU_DIRECT_OFFSET,
};
use crate::arch_rs::x86::registers::{
    X86_CR0_CD, X86_CR0_ET, X86_CR0_NE, X86_CR0_NW, X86_CR0_PE, X86_CR0_PG, X86_CR0_WP,
    X86_CR4_FSGSBASE, X86_CR4_LA57, X86_CR4_OSFXSR, X86_CR4_OSXSAVE, X86_CR4_PAE, X86_CR4_PGE,
    X86_CR4_VMXE, X86_EFER_LMA, X86_EFER_LME, X86_FLAGS_IF, X86_FLAGS_RESERVED_ONES,
    X86_MSR_IA32_EFER, X86_MSR_IA32_FLUSH_CMD, X86_MSR_IA32_FMASK, X86_MSR_IA32_FS_BASE,
    X86_MSR_IA32_GS_BASE, X86_MSR_IA32_KERNEL_GS_BASE, X86_MSR_IA32_LSTAR, X86_MSR_IA32_PAT,
    X86_MSR_IA32_STAR, X86_MSR_IA32_TSC_AUX, xsave_supported,
};
use crate::arch_rs::x86::x86::{
    mds_buff_overwrite, read_msr, write_msr, x86_get_cr0, x86_get_cr3, x86_get_cr4, x86_ltr,
    x86_read_gs_offset32, x86_read_gs_offset64, x86_thread_fs_base,
};
use crate::arch_rs::{InterruptDisableGuard, curr_cpu_num, ints_disabled};
use crate::hypervisor::ktrace::{VcpuExit, ktrace_vcpu_enter, ktrace_vcpu_exit};
use crate::kconcurrent::{
    ChainLockProof, NO_IRQ_SAVE_OPTION, clt_tag, single_chain_lock_guard_owned,
};
use crate::kernel::deferred_deleter::{DeferredDeleteGuard, DeferredDeleteScope, drain_current};
use crate::kernel::mp::{self, INVALID_CPU, MpIpiTarget, cpu_num_to_mask};
use crate::kernel::percpu::PerCpu;
use crate::kernel::thread::{ContextSwitchFn, MigrateFn, MigrateStage, Thread};
use crate::kernel::types::PAddr;

/// Stores part of the MSR state manually swapped across VMX entry/exit and context switches.
#[derive(Default)]
struct MsrState {
    star: u64,
    lstar: u64,
    fmask: u64,
    tsc_aux: u64,
    kernel_gs_base: u64,
}

/// Increments the guest statistic `$name` of the current CPU.
macro_rules! guest_stats_inc {
    ($name:ident) => {
        // Relaxed, as the statistics are independent counters that do not synchronize any other
        // memory.
        PerCpu::get_current().gstats.$name.fetch_add(1, Ordering::Relaxed)
    };
}

// Implemented in assembly (`vmx/vmx.S`).
unsafe extern "C" {
    /// Low-level functionality to save register and restore register state before/after entering
    /// a guest. Should only be called by `vmx_enter`.
    fn vmx_enter_asm(vmx_state: *mut VmxState) -> zx_status_t;

    /// The location where we jump to when a guest exits. An internal implementation detail of
    /// `vmx_enter_asm`.
    fn vmx_exit_asm();
}

/// Returns the CPU number and the address of the default TSS of the current CPU, from its
/// `x86_percpu`.
///
/// # Safety
///
/// The caller must ensure that `%gs.base` is initialized to the calling CPU's `x86_percpu` and
/// interrupts are disabled on the calling CPU (`ints_disabled()`) so the calling thread cannot
/// migrate between the two `%gs` loads.
unsafe fn percpu_cpu_num_and_default_tss() -> (u32, u64) {
    debug_assert!(ints_disabled());
    // SAFETY: The caller guarantees that `%gs.base` points to the current CPU's `x86_percpu` with
    // interrupts disabled, so both loads read from the same CPU's `x86_percpu`, and
    // `PERCPU_CPU_NUM_OFFSET` and `PERCPU_DIRECT_OFFSET` are the aligned offsets of its `cpu_num`
    // and `direct` fields.
    let (cpu_num, percpu) = unsafe {
        (
            x86_read_gs_offset32::<PERCPU_CPU_NUM_OFFSET>(),
            x86_read_gs_offset64::<PERCPU_DIRECT_OFFSET>(),
        )
    };
    (cpu_num, percpu + PERCPU_DEFAULT_TSS_OFFSET as u64)
}

/// # Safety
///
/// - `vmcs` must not have been invalidated (so its VMCS is current on this CPU with interrupts and
///   preemption disabled).
/// - CPL must be 0, `%gs.base` must be initialized to the calling CPU's `x86_percpu`, VMXON must
///   be active on this CPU with `VmxInfo::vmx_controls` set (so `IA32_VMX_TRUE_*` capability MSRs
///   exist), and `extended_register_init` must have completed on every online CPU (establishing
///   `CR4.OSXSAVE == 1` on each CPU when `xsave_supported()` is true).
/// - `vmx_state` must be valid for writes with exclusive access and remain pinned at the same
///   address while the VMCS of `vmcs` is in use (as `HOST_RSP` refers to `vmx_state`).
/// - `extended_register_state` must be zeroed on entry so [`init_extended_register_state`]
///   populates a valid XSAVE/FXSAVE image (an all-zeroes buffer faults `#GP(0)` on `xrstors`).
/// - `ept_pml4` and `msr_bitmaps_address` must be the physical addresses of the owning guest's EPT
///   PML4 and MSR bitmaps, which must remain allocated while the VMCS of `vmcs` is in use.
unsafe fn vmcs_init(
    vmcs: &mut AutoVmcs,
    common: &VcpuCommon,
    entry: usize,
    msr_bitmaps_address: PAddr,
    ept_pml4: PAddr,
    vmx_state: *mut VmxState,
    extended_register_state: &mut ExtendedRegisterState,
) -> Result<(), Status> {
    let vpid = common.vcpu_id();
    // SAFETY: Reading the VMX capability MSRs does not access memory. They exist on every CPU that
    // supports VMX, which a guest requires.
    let msr = |msr_id| unsafe { read_msr(msr_id) };

    // Setup secondary processor-based VMCS controls.
    // SAFETY: Enabling EPT confines the guest to the memory mapped by its EPT, and the other
    // controls only affect the guest.
    unsafe {
        vmcs.set_control(
            VmcsField32::PROCBASED_CTLS2,
            msr(X86_MSR_IA32_VMX_PROCBASED_CTLS2),
            0,
            // Enable use of extended page tables.
            PROCBASED_CTLS2_EPT |
            // Enable use of RDTSCP instruction.
            PROCBASED_CTLS2_RDTSCP |
            // Enable X2APIC.
            PROCBASED_CTLS2_X2APIC |
            // Associate cached translations of linear
            // addresses with a virtual processor ID.
            PROCBASED_CTLS2_VPID |
            // Enable unrestricted guest.
            PROCBASED_CTLS2_UNRESTRICTED_GUEST,
            0,
        )
    }?;

    // Enable use of INVPCID instruction if available.
    // SAFETY: Enabling INVPCID only affects the guest's own translations.
    let _ = unsafe {
        vmcs.set_control(
            VmcsField32::PROCBASED_CTLS2,
            msr(X86_MSR_IA32_VMX_PROCBASED_CTLS2),
            u64::from(vmcs.read(VmcsField32::PROCBASED_CTLS2)),
            PROCBASED_CTLS2_INVPCID,
            0,
        )
    };

    // Setup pin-based VMCS controls.
    // SAFETY: These controls only select which guest events cause VM exits.
    unsafe {
        vmcs.set_control(
            VmcsField32::PINBASED_CTLS,
            msr(X86_MSR_IA32_VMX_TRUE_PINBASED_CTLS),
            msr(X86_MSR_IA32_VMX_PINBASED_CTLS),
            // External interrupts cause a VM exit.
            PINBASED_CTLS_EXT_INT_EXITING |
            // Non-maskable interrupts cause a VM exit.
            PINBASED_CTLS_NMI_EXITING,
            0,
        )
    }?;

    // Setup primary processor-based VMCS controls.
    // SAFETY: These controls only select which guest events cause VM exits, using the MSR
    // bitmaps set below.
    unsafe {
        vmcs.set_control(
            VmcsField32::PROCBASED_CTLS,
            msr(X86_MSR_IA32_VMX_TRUE_PROCBASED_CTLS),
            msr(X86_MSR_IA32_VMX_PROCBASED_CTLS),
            // Enable VM exit when interrupts are enabled.
            PROCBASED_CTLS_INT_WINDOW_EXITING |
            // Enable VM exit on HLT instruction.
            PROCBASED_CTLS_HLT_EXITING |
            // Enable TPR virtualization.
            PROCBASED_CTLS_TPR_SHADOW |
            // Enable VM exit on IO instructions.
            PROCBASED_CTLS_IO_EXITING |
            // Enable use of MSR bitmaps.
            PROCBASED_CTLS_MSR_BITMAPS |
            // Enable secondary processor-based controls.
            PROCBASED_CTLS_PROCBASED_CTLS2,
            // Disable VM exit on CR3 load.
            PROCBASED_CTLS_CR3_LOAD_EXITING |
            // Disable VM exit on CR3 store.
            PROCBASED_CTLS_CR3_STORE_EXITING |
            // Disable VM exit on CR8 load.
            PROCBASED_CTLS_CR8_LOAD_EXITING |
            // Disable VM exit on CR8 store.
            PROCBASED_CTLS_CR8_STORE_EXITING,
        )
    }?;

    // We only enable interrupt-window exiting above to ensure that the
    // processor supports it for later use. So disable it for now.
    vmcs.interrupt_window_exiting(false);

    // Setup VM-exit VMCS controls.
    // SAFETY: These controls return to the host in 64-bit mode, and save and load the guest and
    // host PAT and EFER MSRs, as set in the host state below.
    unsafe {
        vmcs.set_control(
            VmcsField32::EXIT_CTLS,
            msr(X86_MSR_IA32_VMX_TRUE_EXIT_CTLS),
            msr(X86_MSR_IA32_VMX_EXIT_CTLS),
            // Logical processor is in 64-bit mode after VM
            // exit. On VM exit CS.L, IA32_EFER.LME, and
            // IA32_EFER.LMA is set to true.
            EXIT_CTLS_64BIT_MODE |
            // Acknowledge external interrupt on exit.
            EXIT_CTLS_ACK_INT_ON_EXIT |
            // Save the guest IA32_PAT MSR on exit.
            EXIT_CTLS_SAVE_IA32_PAT |
            // Load the host IA32_PAT MSR on exit.
            EXIT_CTLS_LOAD_IA32_PAT |
            // Save the guest IA32_EFER MSR on exit.
            EXIT_CTLS_SAVE_IA32_EFER |
            // Load the host IA32_EFER MSR on exit.
            EXIT_CTLS_LOAD_IA32_EFER,
            0,
        )
    }?;

    // Whether we are configuring the base processor. The base processor starts in
    // 64-bit mode with all features enabled. For secondary processors, they must
    // be bootstrapped by the operating system.
    let is_base_processor = common.is_bsp();

    // Setup VM-entry VMCS controls.
    // Load the guest IA32_PAT MSR and IA32_EFER MSR on entry.
    let mut entry_ctls = ENTRY_CTLS_LOAD_IA32_PAT | ENTRY_CTLS_LOAD_IA32_EFER;
    if is_base_processor {
        // On the BSP, go straight to 64-bit mode on entry.
        entry_ctls |= ENTRY_CTLS_64BIT_MODE;
    }
    // SAFETY: These controls load the guest PAT and EFER MSRs, and select the guest's mode, on VM
    // entry, which only affects the guest.
    unsafe {
        vmcs.set_control(
            VmcsField32::ENTRY_CTLS,
            msr(X86_MSR_IA32_VMX_TRUE_ENTRY_CTLS),
            msr(X86_MSR_IA32_VMX_ENTRY_CTLS),
            entry_ctls,
            0,
        )
    }?;

    // Enable use of PAUSE-loop exiting if available.
    // SAFETY: PAUSE-loop exiting only selects when VM exits occur.
    let result = unsafe {
        vmcs.set_control(
            VmcsField32::PROCBASED_CTLS2,
            msr(X86_MSR_IA32_VMX_PROCBASED_CTLS2),
            u64::from(vmcs.read(VmcsField32::PROCBASED_CTLS2)),
            PROCBASED_CTLS2_PAUSE_LOOP_EXITING,
            0,
        )
    };
    if result.is_ok() {
        // From Volume 3, Section 25.1.3: The processor determines the amount of
        // time between this execution of PAUSE and the previous execution of PAUSE
        // at CPL 0. If this amount of time exceeds the value of the VM-execution
        // control field PLE_Gap, the processor considers this execution to be the
        // first execution of PAUSE in a loop. (It also does so for the first
        // execution of PAUSE at CPL 0 after VM entry.)
        //
        // Otherwise, the processor determines the amount of time since the most
        // recent execution of PAUSE that was considered to be the first in a loop.
        // If this amount of time exceeds the value of the VM-execution control
        // field PLE_Window, a VM exit occurs.
        //
        // For purposes of these computations, time is measured based on a counter
        // that runs at the same rate as the timestamp counter (TSC).
        //
        // NOTE: These values are based on KVM, which was based on empirical
        // analysis.
        // SAFETY: The PAUSE-loop exiting gap and window only affect when VM exits occur.
        unsafe {
            vmcs.write(VmcsField32::PLE_GAP, 1 << 7);
            vmcs.write(VmcsField32::PLE_WINDOW, 1 << 12);
        }
    }

    // From Volume 3, Section 24.6.3: The exception bitmap is a 32-bit field
    // that contains one bit for each exception. When an exception occurs,
    // its vector is used to select a bit in this field. If the bit is 1,
    // the exception causes a VM exit. If the bit is 0, the exception is
    // delivered normally through the IDT, using the descriptor
    // corresponding to the exception's vector.
    //
    // From Volume 3, Section 25.2: If software desires VM exits on all page
    // faults, it can set bit 14 in the exception bitmap to 1 and set the
    // page-fault error-code mask and match fields each to 00000000H.
    // SAFETY: The exception bitmap and page-fault error-code fields only affect when VM exits
    // occur.
    unsafe {
        vmcs.write(VmcsField32::EXCEPTION_BITMAP, 0);
        vmcs.write(VmcsField32::PAGEFAULT_ERRORCODE_MASK, 0);
        vmcs.write(VmcsField32::PAGEFAULT_ERRORCODE_MATCH, 0);
    }

    // From Volume 3, Section 28.1: Virtual-processor identifiers (VPIDs)
    // introduce to VMX operation a facility by which a logical processor may
    // cache information for multiple linear-address spaces. When VPIDs are
    // used, VMX transitions may retain cached information and the logical
    // processor switches to a different linear-address space.
    //
    // From Volume 3, Section 26.2.1.1: If the "enable VPID" VM-execution
    // control is 1, the value of the VPID VM-execution control field must not
    // be 0000H.
    //
    // From Volume 3, Section 28.3.3.3: If EPT is in use, the logical processor
    // associates all mappings it creates with the value of bits 51:12 of
    // current EPTP. If a VMM uses different EPTP values for different guests,
    // it may use the same VPID for those guests.
    //
    // From Volume 3, Section 28.3.3.1: Operations that architecturally
    // invalidate entries in the TLBs or paging-structure caches independent of
    // VMX operation (e.g., the INVLPG and INVPCID instructions) invalidate
    // linear mappings and combined mappings. They are required to do so only
    // for the current VPID (but, for combined mappings, all EP4TAs). Linear
    // mappings for the current VPID are invalidated even if EPT is in use.
    // Combined mappings for the current VPID are invalidated even if EPT is
    // not in use.
    // SAFETY: The VPID only tags the guest's cached translations, which are invalidated below.
    unsafe { vmcs.write(VmcsField16::VPID, vpid) };
    invvpid(InvVpid::SingleContext, vpid, 0);

    // From Volume 3, Section 28.2: The extended page-table mechanism (EPT) is a
    // feature that can be used to support the virtualization of physical
    // memory. When EPT is in use, certain addresses that would normally be
    // treated as physical addresses (and used to access memory) are instead
    // treated as guest-physical addresses. Guest-physical addresses are
    // translated by traversing a set of EPT paging structures to produce
    // physical addresses that are used to access memory.
    let eptp = ept_pointer_from_pml4(ept_pml4.0);
    // SAFETY: The caller guarantees that `ept_pml4` is the guest's EPT PML4.
    unsafe { vmcs.write(VmcsField64::EPT_POINTER, eptp) };

    // Setup MSR handling.
    // SAFETY: The caller guarantees that `msr_bitmaps_address` is the guest's MSR bitmaps.
    unsafe { vmcs.write(VmcsField64::MSR_BITMAPS_ADDRESS, msr_bitmaps_address.0 as u64) };

    // Setup VMCS host state.
    //
    // NOTE: We are pinned to a thread when executing this function, therefore
    // it is acceptable to use per-CPU state.
    // SAFETY: The caller guarantees `%gs.base` is initialized and `vmcs` has not been invalidated,
    // so interrupts are disabled on this CPU.
    let (cpu_num, default_tss) = unsafe { percpu_cpu_num_and_default_tss() };
    // SAFETY: Reading the control registers has no side effects at CPL 0.
    let (cr0, cr3, cr4) = unsafe { (x86_get_cr0(), x86_get_cr3(), x86_get_cr4()) };
    // SAFETY: The host state is that of this CPU, which the thread is pinned to, with `vmx_state`
    // as the stack and `vmx_exit_asm` as the entry point on VM exit. The caller guarantees that
    // `vmx_state` remains valid while the VMCS is in use.
    unsafe {
        vmcs.write(VmcsField32::HOST_IA32_SYSENTER_CS, 0);
        vmcs.write(VmcsFieldXX::HOST_IA32_SYSENTER_ESP, 0);
        vmcs.write(VmcsFieldXX::HOST_IA32_SYSENTER_EIP, 0);
        vmcs.write(VmcsField64::HOST_IA32_PAT, msr(X86_MSR_IA32_PAT));
        vmcs.write(VmcsField64::HOST_IA32_EFER, msr(X86_MSR_IA32_EFER));
        vmcs.write(VmcsFieldXX::HOST_CR0, cr0);
        vmcs.write(VmcsFieldXX::HOST_CR3, cr3);
        vmcs.write(VmcsFieldXX::HOST_CR4, cr4);
        vmcs.write(VmcsField16::HOST_ES_SELECTOR, 0);
        vmcs.write(VmcsField16::HOST_CS_SELECTOR, CODE_64_SELECTOR);
        vmcs.write(VmcsField16::HOST_SS_SELECTOR, DATA_SELECTOR);
        vmcs.write(VmcsField16::HOST_DS_SELECTOR, 0);
        vmcs.write(VmcsField16::HOST_FS_SELECTOR, 0);
        vmcs.write(VmcsField16::HOST_GS_SELECTOR, 0);
        vmcs.write(VmcsField16::HOST_TR_SELECTOR, tss_selector(cpu_num));
        vmcs.write(VmcsFieldXX::HOST_FS_BASE, msr(X86_MSR_IA32_FS_BASE));
        vmcs.write(VmcsFieldXX::HOST_GS_BASE, msr(X86_MSR_IA32_GS_BASE));
        vmcs.write(VmcsFieldXX::HOST_TR_BASE, default_tss);
        vmcs.write(VmcsFieldXX::HOST_GDTR_BASE, gdt_get() as u64);
        vmcs.write(VmcsFieldXX::HOST_IDTR_BASE, idt_get_readonly().expose_provenance() as u64);
        vmcs.write(VmcsFieldXX::HOST_RSP, vmx_state.expose_provenance() as u64);
        vmcs.write(VmcsFieldXX::HOST_RIP, vmx_exit_asm as unsafe extern "C" fn() as usize as u64);
    }

    // Setup VMCS guest state.
    let mut cr0 = X86_CR0_ET | // Enable extension type
                  X86_CR0_NE | // Enable internal x87 exception handling
                  X86_CR0_WP; // Enable supervisor write protect
    if is_base_processor {
        // Enable protected mode and paging on the primary VCPU.
        cr0 |= X86_CR0_PE | // Enable protected mode
               X86_CR0_PG; // Enable paging
    }
    if cr0_is_invalid(vmcs, cr0) {
        return Err(Status::BAD_STATE);
    }
    // SAFETY: GUEST_CR0 is guest state.
    unsafe { vmcs.write(VmcsFieldXX::GUEST_CR0, cr0) };

    // From Volume 3, Section 27.5.1: The following bits are not modified: For
    // CR0, ET, CD, NW; [the reserved bits], and any bits that are fixed in VMX
    // operation.
    //
    // Any bit that is not restored must be masked, or the guest will be able to
    // affect the host's cr0. However, we do not need to mask:
    //   * The reserved bits, which will generate GP faults;
    //   * ET, which is fixed to 1 (Volume 3 Section 2.5);
    //   * The bits that are fixed in VMX operation aside from PE and PG for
    //     unrestricted guests, which will generate GP faults (Volume 3 Section
    //     25.3);
    //
    // Additionally, NE is fixed in VMX operation but some guests will attempt to
    // clear it without handling the GP fault. So it should also be masked.
    // SAFETY: The mask covers the bits not restored on VM exit, as described above.
    unsafe {
        vmcs.write(
            VmcsFieldXX::CR0_GUEST_HOST_MASK,
            X86_CR0_ET | X86_CR0_NE | X86_CR0_NW | X86_CR0_CD,
        )
    };

    // From Volume 3, Section 9.1.1: Following power-up, The state of control
    // register CR0 is 60000010H (CD and ET are set.)
    // SAFETY: The CR0 read shadow is only observed by the guest.
    unsafe { vmcs.write(VmcsFieldXX::CR0_READ_SHADOW, X86_CR0_ET) };

    let xsave = xsave_supported();
    // Enable FXSAVE, VMX, FSGSBASE, and (if supported) XSAVE.
    let mut cr4 = X86_CR4_OSFXSR | X86_CR4_VMXE | X86_CR4_FSGSBASE;
    if xsave {
        cr4 |= X86_CR4_OSXSAVE;
    }
    if is_base_processor {
        // Enable PAE and PGE on the BSP.
        cr4 |= X86_CR4_PAE | X86_CR4_PGE;
    }
    // SAFETY: `vmcs` is a loaded VMCS, so the CPU supports VMX, and these are the CR4 fixed MSRs.
    if unsafe { cr_is_invalid(cr4, X86_MSR_IA32_VMX_CR4_FIXED0, X86_MSR_IA32_VMX_CR4_FIXED1) } {
        return Err(Status::BAD_STATE);
    }
    // SAFETY: The guest state, CR0/CR4 guest/host masks and read shadows only affect the guest,
    // with host state restored on VM exit.
    unsafe {
        vmcs.write(VmcsFieldXX::GUEST_CR4, cr4);

        // Mask access to CR4.
        vmcs.write(VmcsFieldXX::CR4_GUEST_HOST_MASK, X86_CR4_LA57 | X86_CR4_VMXE);
        vmcs.write(VmcsFieldXX::CR4_READ_SHADOW, 0);

        vmcs.write(VmcsField64::GUEST_IA32_PAT, msr(X86_MSR_IA32_PAT));

        let mut guest_efer = msr(X86_MSR_IA32_EFER);
        if !is_base_processor {
            // Disable LME and LMA on all but the BSP.
            guest_efer &= !(X86_EFER_LME | X86_EFER_LMA);
        }
        vmcs.write(VmcsField64::GUEST_IA32_EFER, guest_efer);

        let mut cs_access_rights = GUEST_XX_ACCESS_RIGHTS_DEFAULT
            | GUEST_XX_ACCESS_RIGHTS_TYPE_E
            | GUEST_XX_ACCESS_RIGHTS_TYPE_CODE;
        if is_base_processor {
            // Ensure that the BSP starts with a 64-bit code segment.
            cs_access_rights |= GUEST_XX_ACCESS_RIGHTS_L;
        }
        vmcs.write(VmcsField32::GUEST_CS_ACCESS_RIGHTS, cs_access_rights);

        vmcs.write(
            VmcsField32::GUEST_TR_ACCESS_RIGHTS,
            GUEST_TR_ACCESS_RIGHTS_TSS_BUSY | GUEST_XX_ACCESS_RIGHTS_P,
        );

        vmcs.write(VmcsField32::GUEST_SS_ACCESS_RIGHTS, GUEST_XX_ACCESS_RIGHTS_DEFAULT);
        vmcs.write(VmcsField32::GUEST_DS_ACCESS_RIGHTS, GUEST_XX_ACCESS_RIGHTS_DEFAULT);
        vmcs.write(VmcsField32::GUEST_ES_ACCESS_RIGHTS, GUEST_XX_ACCESS_RIGHTS_DEFAULT);
        vmcs.write(VmcsField32::GUEST_FS_ACCESS_RIGHTS, GUEST_XX_ACCESS_RIGHTS_DEFAULT);
        vmcs.write(VmcsField32::GUEST_GS_ACCESS_RIGHTS, GUEST_XX_ACCESS_RIGHTS_DEFAULT);

        vmcs.write(
            VmcsField32::GUEST_LDTR_ACCESS_RIGHTS,
            GUEST_XX_ACCESS_RIGHTS_TYPE_W | GUEST_XX_ACCESS_RIGHTS_P,
        );

        if is_base_processor {
            // Use GUEST_RIP to set the entry point on the BSP.
            vmcs.write(VmcsFieldXX::GUEST_CS_BASE, 0);
            vmcs.write(VmcsField16::GUEST_CS_SELECTOR, 0);
            vmcs.write(VmcsFieldXX::GUEST_RIP, entry as u64);
        } else {
            // Use CS to set the entry point on APs.
            vmcs.write(VmcsFieldXX::GUEST_CS_BASE, entry as u64);
            vmcs.write(VmcsField16::GUEST_CS_SELECTOR, (entry >> 4) as u16);
            vmcs.write(VmcsFieldXX::GUEST_RIP, 0);
        }
        vmcs.write(VmcsField32::GUEST_CS_LIMIT, 0xffff);
        vmcs.write(VmcsFieldXX::GUEST_TR_BASE, 0);
        vmcs.write(VmcsField16::GUEST_TR_SELECTOR, 0);
        vmcs.write(VmcsField32::GUEST_TR_LIMIT, 0xffff);
        vmcs.write(VmcsFieldXX::GUEST_DS_BASE, 0);
        vmcs.write(VmcsField32::GUEST_DS_LIMIT, 0xffff);
        vmcs.write(VmcsFieldXX::GUEST_SS_BASE, 0);
        vmcs.write(VmcsField32::GUEST_SS_LIMIT, 0xffff);
        vmcs.write(VmcsFieldXX::GUEST_ES_BASE, 0);
        vmcs.write(VmcsField32::GUEST_ES_LIMIT, 0xffff);
        vmcs.write(VmcsFieldXX::GUEST_FS_BASE, 0);
        vmcs.write(VmcsField32::GUEST_FS_LIMIT, 0xffff);
        vmcs.write(VmcsFieldXX::GUEST_GS_BASE, 0);
        vmcs.write(VmcsField32::GUEST_GS_LIMIT, 0xffff);
        vmcs.write(VmcsField32::GUEST_LDTR_LIMIT, 0xffff);
        vmcs.write(VmcsFieldXX::GUEST_GDTR_BASE, 0);
        vmcs.write(VmcsField32::GUEST_GDTR_LIMIT, 0xffff);
        vmcs.write(VmcsFieldXX::GUEST_IDTR_BASE, 0);
        vmcs.write(VmcsField32::GUEST_IDTR_LIMIT, 0xffff);

        // Set all reserved RFLAGS bits to their correct values
        vmcs.write(VmcsFieldXX::GUEST_RFLAGS, X86_FLAGS_RESERVED_ONES);

        vmcs.write(VmcsField32::GUEST_ACTIVITY_STATE, 0);
        vmcs.write(VmcsField32::GUEST_INTERRUPTIBILITY_STATE, 0);
        vmcs.write(VmcsFieldXX::GUEST_PENDING_DEBUG_EXCEPTIONS, 0);

        // From Volume 3, Section 26.3.1.1: The IA32_SYSENTER_ESP field and the
        // IA32_SYSENTER_EIP field must each contain a canonical address.
        vmcs.write(VmcsFieldXX::GUEST_IA32_SYSENTER_ESP, 0);
        vmcs.write(VmcsFieldXX::GUEST_IA32_SYSENTER_EIP, 0);
        vmcs.write(VmcsField32::GUEST_IA32_SYSENTER_CS, 0);

        vmcs.write(VmcsFieldXX::GUEST_CR3, 0);
        vmcs.write(VmcsFieldXX::GUEST_RSP, 0);

        // From Volume 3, Section 24.4.2: If the "VMCS shadowing" VM-execution
        // control is 1, the VMREAD and VMWRITE instructions access the VMCS
        // referenced by this pointer (see Section 24.10). Otherwise, software
        // should set this field to FFFFFFFF_FFFFFFFFH to avoid VM-entry
        // failures (see Section 26.3.1.5).
        vmcs.write(VmcsField64::LINK_POINTER, LINK_POINTER_INVALIDATE);
    }

    // SAFETY: Caller guarantees `extended_register_init` has completed on every online CPU
    // (establishing `CR4.OSXSAVE == 1` on each CPU when `xsave_supported()` is true), CPL is 0,
    // `vmx_state` is valid for writes with exclusive access, and `extended_register_state` is
    // zeroed.
    unsafe {
        if let Some((host_xcr0, guest_xcr0)) = init_extended_register_state(extended_register_state)
        {
            (*vmx_state).host_state.xcr0 = host_xcr0;
            (*vmx_state).guest_state.xcr0 = guest_xcr0;
        }
    }

    Ok(())
}

#[cold]
#[inline(never)]
fn log_vcpu_enter_failed(error: u32) {
    dprintf!(INFO, "VCPU enter failed: Instruction error {}\n", error);
}

/// Injects an interrupt into the guest, if there is one pending.
fn local_apic_maybe_interrupt(
    vmcs: &mut AutoVmcs,
    local_apic_state: &LocalApicState,
) -> Result<(), Status> {
    const NMI: u32 = X86_INT_NMI.0 as u32;
    const PLATFORM_BASE: u32 = X86_INT_PLATFORM_BASE.0 as u32;

    let Some(vector) = local_apic_state.pop_next_interrupt()? else {
        return Ok(());
    };

    // NMI injection is blocked if an NMI is already being serviced (Volume 3,
    // Section 24.4.2, Table 24-3), and mov ss blocks *all* interrupts (Volume 2
    // Section 4.3 MOV-Move instruction). Note that the IF flag does not affect
    // NMIs (Volume 3, Section 6.8.1).
    let can_inject_nmi = |vmcs: &AutoVmcs| {
        (vmcs.read(VmcsField32::GUEST_INTERRUPTIBILITY_STATE)
            & (INTERRUPTIBILITY_NMI_BLOCKING | INTERRUPTIBILITY_MOV_SS_BLOCKING))
            == 0
    };
    // External interrupts can be blocked due to STI, move SS or the IF flag.
    let can_inject_external_int = |vmcs: &AutoVmcs| {
        (vmcs.read(VmcsFieldXX::GUEST_RFLAGS) & X86_FLAGS_IF) != 0
            && (vmcs.read(VmcsField32::GUEST_INTERRUPTIBILITY_STATE)
                & (INTERRUPTIBILITY_STI_BLOCKING | INTERRUPTIBILITY_MOV_SS_BLOCKING))
                == 0
    };

    if (vector >= PLATFORM_BASE && !can_inject_external_int(vmcs))
        || (vector == NMI && !can_inject_nmi(vmcs))
    {
        let result = local_apic_state.interrupt_tracker.track(vector);
        if result.is_ok() {
            // If interrupts are disabled, we set VM exit on interrupt enable.
            vmcs.interrupt_window_exiting(true);
        } else {
            core::hint::cold_path();
        }
        return result;
    }

    // If the vector is non-maskable or interrupts are enabled, inject interrupt.
    vmcs.issue_interrupt(vector);

    // Volume 3, Section 6.9: Lower priority exceptions are discarded; lower
    // priority interrupts are held pending. Discarded exceptions are re-generated
    // when the interrupt handler returns execution to the point in the program or
    // task where the exceptions and/or interrupts occurred.
    local_apic_state.clear_lower_priority_exceptions();

    Ok(())
}

/// Launch/resume the guest, and return when the guest next exits.
///
/// If we return ZX_OK, the guest was successfully launched and has now
/// exited again. Otherwise, we failed to launch the guest.
///
/// # Safety
///
/// The caller must ensure that interrupts are disabled and `vmx_state` is valid for reads and
/// writes. If a VMCS is current on this CPU, its host state must have been set up by `vmcs_init`
/// (and updated by `VmxVcpu::migrate` after any CPU migration) for `vmx_state` and this CPU, and
/// its guest state must be the state of a guest of the hypervisor.
unsafe fn vmx_enter(vmx_state: *mut VmxState) -> Result<(), Status> {
    // Perform the low-level vmlaunch or vmresume, entering the guest,
    // and returning when the guest exits.
    // SAFETY: Guaranteed by the caller. `vmx_enter_asm` accesses `*vmx_state` at the offsets in
    // `<arch/x86/hypervisor/vmx_state.h>`, which match the `#[repr(C)]` layout of `VmxState` as
    // asserted in state.rs.
    let status = unsafe { vmx_enter_asm(vmx_state) };

    debug_assert!(ints_disabled());

    // Reload the task segment in order to restore its limit. VMX always
    // restores it with a limit of 0x67, which excludes the IO bitmap.
    let selector = tss_selector(curr_cpu_num());
    // SAFETY: `selector` selects the TSS of this CPU, which VMX marked busy on VM exit, and which
    // only this CPU uses. Interrupts are disabled, so nothing else accesses it meanwhile.
    unsafe {
        clear_tss_busy(selector);
        x86_ltr(selector);
    }

    Status::ok(status)
}

/// Intel VMX-specific per-VCPU state stored inline inside [`Vcpu`].
///
/// Keeping [`VcpuCommon`] and the 64-byte-aligned `ExtendedRegisterState` on `Vcpu` keeps
/// `VmxVcpu` 8-byte aligned (224 bytes) with zero internal padding around it.
#[repr(C)]
pub(in super::super) struct VmxVcpu {
    entered: AtomicBool,
    vmcs_page: VmxPage,
    msr_state: UnsafeCell<MsrState>,
    vmx_state: UnsafeCell<VmxState>,
}

static_assert!(size_of::<VmxVcpu>() == 224);
static_assert!(align_of::<VmxVcpu>() == 8);

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<VmxPage>();
    assert_send_sync::<MsrState>();
    assert_send_sync::<VmxState>();
};

// SAFETY: `VmxVcpu` auto-implements `Send` from its fields (`VmxPage`, `MsrState`, `VmxState`
// asserted `Send + Sync` above, plus `AtomicBool`), and cross-thread destruction via `Vcpu`'s
// `PinnedDrop::drop` is sound because `Vcpu::recycle` calls `Vcpu::teardown_shared` first
// (unregistering migrate and context-switch callbacks), so `clear_vmcs` takes the quiescent
// `last_cpu` from `VcpuCommon::take_last_cpu()`, uses `mp::sync_exec` to `vmclear` the VMCS on
// that CPU, and field drop frees `vmcs_page` back to the thread-safe PMM. For `Sync`, `vmx_state`
// and `msr_state` are only accessed by the thread of the VCPU in a non-reentrant normal thread
// context (enforced by `common.enter_our_thread`), or by its migrate and context switch functions,
// which run on behalf of that thread while it does not access them (see `enter`), and the
// remaining fields (`entered`, `vmcs_page`) are atomic or `Sync`.
unsafe impl Sync for VmxVcpu {}

impl VmxVcpu {
    /// Allocates and stamps a VMCS page with the current CPU's VMCS revision identifier.
    ///
    /// # Safety
    ///
    /// The current CPU must support VMX (`X86_FEATURE_VMX`, e.g. a live `VmxGuestState` exists).
    unsafe fn alloc_vmcs_page() -> Result<VmxPage, Status> {
        // SAFETY: Caller guarantees the CPU supports VMX.
        let vmx_info = unsafe { VmxInfo::new() };

        let mut vmcs_page = VmxPage::default();
        vmcs_page.alloc(&vmx_info, 0)?;

        let region = vmcs_page.virtual_address::<VmxRegion>();
        // SAFETY: `vmcs_page.alloc` succeeded, so `Page::alloc` / `Page::virtual_address`
        // guarantees `region` is `page::SIZE`-aligned (`>= align_of::<VmxRegion>()`) and points
        // to `page::SIZE` (`>= size_of::<VmxRegion>()`) uniquely owned writable bytes that nothing
        // else accesses yet.
        unsafe { (*region).revision_id = vmx_info.revision_id };
        Ok(vmcs_page)
    }

    /// Allocates and stamps a VMCS page and returns an in-place initializer for a `VmxVcpu`.
    ///
    /// # Safety
    ///
    /// The current CPU must support VMX (`X86_FEATURE_VMX`, e.g. a live `VmxGuestState` exists).
    ///
    /// Postconditions:
    ///
    /// - On `Ok(init)`, the initialized `VmxVcpu` owns an allocated `vmcs_page` stamped with the
    ///   current CPU's VMCS revision identifier under `VmxInfo`, with `entered == false`.
    pub(in super::super) unsafe fn init() -> Result<impl Init<Self>, Status> {
        // SAFETY: Caller guarantees the current CPU supports `X86_FEATURE_VMX`.
        let vmcs_page = unsafe { Self::alloc_vmcs_page() }?;
        debug_assert!(vmcs_page.is_allocated());
        Ok(init!(Self {
            entered: AtomicBool::new(false),
            vmcs_page,
            msr_state: UnsafeCell::new(MsrState::default()),
            vmx_state: UnsafeCell::new(VmxState::default()),
        }))
    }

    /// Initializes the VMCS on the current CPU and registers `thread`'s migrate and context-switch
    /// callbacks.
    ///
    /// # Safety
    ///
    /// - `vcpu` must be pinned at its final address for the lifetime of the owning `Vcpu`, with no
    ///   `&mut` references created to the `Vcpu` or its `Guest` until `Vcpu::recycle` ->
    ///   `teardown_shared` completes; before dropping `vcpu`, the owning `Vcpu` must run
    ///   `Vcpu::teardown_shared` and [`Self::clear_vmcs`] while `vmx_guest` remains alive.
    /// - `vcpu_ptr` must be the root `UniquePtr` pointer for `vcpu` (non-null, properly aligned
    ///   for `Vcpu`, pointing to the start of `*vcpu` with provenance over the entire `Vcpu`).
    /// - `vcpu.vmx()` must have been initialized by [`Self::init`] (so `vmcs_page` is allocated
    ///   and stamped under `VmxInfo`), and `vcpu.extended_register_state()` must be zeroed with
    ///   exclusive write access during creation.
    /// - `vmx_guest` must belong to `vcpu.common().guest()`, whose `VmxGuestState` keeps VMXON
    ///   active on all CPUs with `VmxInfo::vmx_controls` verified.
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
        vmx_guest: &VmxGuestState,
        entry: zx_vaddr_t,
        thread: NonNull<Thread>,
    ) -> Result<(), Status> {
        let common = vcpu.common();
        let vmx = vcpu.vmx();
        debug_assert_eq!(vcpu_ptr.addr(), core::ptr::from_ref(vcpu).addr());
        let ept_pml4 = common.guest().physical_aspace().arch_aspace().arch_table_phys();
        let vmcs_address = vmx.vmcs_page.physical_address();
        // We create the `AutoVmcs` object here, so that we ensure that interrupts are
        // disabled from `vmcs_init` until `set_migrate_fn_locked`. This is important to ensure
        // that we do not migrate CPUs while setting up the VCPU.
        // SAFETY: `vmcs_address` is the allocated, stamped VMCS page of the VCPU, which is only
        // accessed through VMX instructions and remains allocated until the VCPU is dropped (which
        // clears it). The calling thread is in normal thread context and does not block, nor make
        // another VMCS current, until `vmcs` is invalidated or dropped.
        let mut vmcs = unsafe {
            AutoVmcs::new(vmcs_address, /*clear=*/ true)
        };
        common.last_cpu().store(curr_cpu_num(), Ordering::Relaxed);
        // Project `vmx_state` from the root `vcpu_ptr` rather than temporary `&Vcpu` / `&VmxVcpu`
        // (`UniquePtr::deref`), giving `HOST_RSP` ancestor provenance under Tree Borrows so
        // sibling `enter` / `write_state` borrows cannot disable it.
        // SAFETY: `vcpu_ptr` is non-null, properly aligned for `Vcpu`, and points to the start of
        // the live allocated VMX `Vcpu` (`kind == VcpuKind::Vmx`, with provenance over the entire
        // `Vcpu`), so projecting to `vmx.vmx_state` stays in bounds without dereferencing `*vcpu`.
        let vmx_state =
            unsafe { UnsafeCell::raw_get(&raw const (*Vcpu::vmx_ptr(vcpu_ptr)).vmx_state) };
        // SAFETY: `vmcs` has not been invalidated (so interrupts and preemption are disabled and
        // its VMCS is current on this CPU); caller guarantees CPL 0, `%gs.base` initialized,
        // VMXON active with `VmxInfo::vmx_controls`, `extended_register_init` completed on every
        // online CPU, `vmx_guest` belongs to `common.guest()`, and `vmx_state` and zeroed
        // `extended_register_state` belong to the pinned VCPU with exclusive access during
        // creation.
        unsafe {
            vmcs_init(
                &mut vmcs,
                common,
                entry,
                vmx_guest.msr_bitmaps_address(),
                ept_pml4,
                vmx_state,
                &mut *vcpu.extended_register_state().get(),
            )
        }?;

        let vcpu_cb_ptr = VcpuCallbackPtr(vcpu_ptr);
        let migrate_fn = MigrateFn::new(move |thread: &Thread, stage: MigrateStage| {
            let vcpu_ptr = vcpu_cb_ptr.as_ptr();
            // SAFETY: `vcpu_ptr` is non-null, properly aligned for `Vcpu`, and points to the start
            // of the live pinned VMX `Vcpu`'s root allocation (`kind == VcpuKind::Vmx`), and
            // `Vcpu::recycle` (`teardown_shared`) clears `thread`'s migrate function before `Vcpu`
            // is dropped (unless `thread` has already exited). No `&mut` aliases exist on
            // `common`, `vmx.vmcs_page`, or `vmx.vmx_state.resume` while this callback runs (any
            // `&mut GuestState` / `&mut PvClockState` held by the VCPU thread is disjoint and
            // untouched because `Self::migrate` projects only those subfields without forming
            // `&Vcpu`, `&VmxVcpu`, or `&mut VmxState`). `Thread` invokes its migrate callback with
            // `thread`'s lock held, `%gs.base` initialized, interrupts disabled (for `Save` and
            // `Restore`), and `Thread::get_list_lock()` held (for `Exiting`).
            unsafe { Self::migrate(vcpu_ptr, thread, stage) };
        });
        let context_switch_fn = ContextSwitchFn::new(move || {
            let vcpu_ptr = vcpu_cb_ptr.as_ptr();
            // SAFETY: `vcpu_ptr` is non-null, properly aligned for `Vcpu`, and points to the start
            // of the live pinned VMX `Vcpu`'s root allocation (`kind == VcpuKind::Vmx`), and
            // `Vcpu::recycle` (`teardown_shared`) clears `thread`'s context-switch function before
            // `Vcpu` is dropped (and `MigrateStage::Exiting` clears it when `thread` exits).
            // Projecting only `vmx.entered` and `vmx.msr_state` without forming `&Vcpu` or
            // `&VmxVcpu` stays disjoint from any `&mut GuestState` / `&mut PvClockState` held by
            // the VCPU thread across blocking/preemptible paths (sound under both Stacked Borrows
            // and Tree Borrows). `entered` is never `&mut`-aliased while callbacks are registered,
            // and `msr_state` is exclusively accessed by the VCPU thread with interrupts disabled
            // or by this context-switch callback.
            unsafe {
                let vmx_ptr = Vcpu::vmx_ptr(vcpu_ptr);
                if (*vmx_ptr).entered.load(Ordering::SeqCst) {
                    // `arch_context_switch()` saves and restores GS, so we can skip it.
                    let msr_state = UnsafeCell::raw_get(&raw const (*vmx_ptr).msr_state);
                    Self::context_switch(msr_state, /*include_gs=*/ false);
                }
            }
        });
        let (old_migrate, old_context_switch) = {
            ksync::lock!(let mut list_guard = Thread::get_list_lock().lock());
            // SAFETY: `thread` is the live current thread, and `vmcs` keeps interrupts and
            // preemption disabled so no context switch or migration can form `&mut` borrows on
            // `Thread` subfields while `thread_ref` is live.
            let thread_ref = unsafe { thread.as_ref() };
            single_chain_lock_guard_owned!(
                thread_guard,
                thread_ref,
                NO_IRQ_SAVE_OPTION,
                clt_tag!("Vcpu::Create")
            );

            // Only set the thread migrate function after we have initialized the VMCS.
            // Otherwise, the migrate function may interact with an uninitialized VMCS.
            // SAFETY: Caller guarantees `thread_lists_init` has completed, `thread_ref` is the
            // live current thread (not erased from thread lists), and no scheduler `queue_lock_`
            // is held.
            let old_migrate = unsafe {
                thread_guard
                    .proof()
                    .set_migrate_fn_locked(Some(migrate_fn), list_guard.as_mut().token_mut())
            };
            let old_context_switch =
                thread_guard.proof().set_context_switch_fn_locked(Some(context_switch_fn));
            (old_migrate, old_context_switch)
        };

        drop(vmcs);
        drop((old_migrate, old_context_switch));
        Ok(())
    }

    /// # Safety
    ///
    /// - `vcpu_ptr` must be non-null, properly aligned for `Vcpu`, and point to the start of a
    ///   live initialized, pinned VMX [`Vcpu`] (`kind == VcpuKind::Vmx`) that remains live for
    ///   this call with no `&mut` aliases covering `common`, `vmx.vmcs_page`, or
    ///   `vmx.vmx_state.resume`. (Disjoint `&mut` borrows of `vmx.vmx_state.guest_state` or
    ///   `pv_clock_state` on the VCPU thread are permitted because this function projects only to
    ///   `common`, `vmx.vmcs_page`, and `vmx.vmx_state.resume` without forming `&Vcpu`,
    ///   `&VmxVcpu`, or `&mut VmxState`, making it sound under both Stacked Borrows and Tree
    ///   Borrows.)
    /// - `thread` must be the thread of the VCPU, and the caller must be its migrate function
    ///   invoked with `thread`'s lock held, `%gs.base` initialized to the calling CPU's
    ///   `x86_percpu`, interrupts disabled (for `Save` and `Restore`), and
    ///   `Thread::get_list_lock()` held (for `Exiting`).
    unsafe fn migrate(vcpu_ptr: *const Vcpu, thread: &Thread, stage: MigrateStage) {
        // SAFETY: Caller guarantees `vcpu_ptr` is non-null, properly aligned for `Vcpu`, and
        // points to the start of a live initialized VMX `Vcpu` (`kind == VcpuKind::Vmx`) with no
        // `&mut` aliases on `common`; projecting `common` and raw `vmx_ptr` avoids forming `&Vcpu`
        // or `&VmxVcpu`.
        let (common, vmx_ptr) = unsafe { (&*Vcpu::common_ptr(vcpu_ptr), Vcpu::vmx_ptr(vcpu_ptr)) };
        // The thread being passed to us must be _our_ thread, and its lock must
        // currently be held (a requirement for calling a Migration function).  Assert
        // this to make the lock analysis happy.
        debug_assert!(common.thread_is_our_thread(thread));
        // SAFETY: The caller guarantees that `thread` is our live thread, whose lock it holds for
        // the duration of this call.
        let thread_proof = unsafe { ChainLockProof::assume_held_unchecked(thread) };

        // Volume 3, Section 31.8.2: An MP-aware VMM is free to assign any logical
        // processor to a VM. But for performance considerations, moving a guest VMCS
        // to another logical processor is slower than resuming that guest VMCS on the
        // same logical processor. Certain VMX performance features (such as caching
        // of portions of the VMCS in the processor) are optimized for a guest VMCS
        // that runs on the same logical processor.
        //
        // If the VMCS regions are identical (same revision ID) the following sequence
        // can be used to move or copy the VMCS from one logical processor to another:
        match stage {
            // * Perform a VMCLEAR operation on the source logical processor. This
            //   ensures that all VMCS data that may be cached by the processor are
            //   flushed to memory.
            MigrateStage::Save => {
                // SAFETY: By `# Safety`, `vmx_ptr` points to a live `VmxVcpu` whose `vmcs_page`
                // has no `&mut` aliases. Place projection `(*vmx_ptr).vmcs_page` borrows only
                // `vmcs_page` without forming `&VmxVcpu`. The VMCS page remains allocated until
                // `Vcpu` is dropped (which first clears the migrate function) and is only accessed
                // through VMX instructions.
                let vmcs_paddr = unsafe { (*vmx_ptr).vmcs_page.physical_address() };
                // SAFETY: As above.
                unsafe { vmclear(vmcs_paddr.0) };
                // After VMCLEAR, `last_cpu` can be cleared to indicate this VCPU is both
                // not presently running, and its state is not loaded anywhere.
                common.last_cpu().store(INVALID_CPU, Ordering::Relaxed);
            }
            // * Copy the VMCS region from one memory location to another location. This
            //   is an optional step assuming the VMM wishes to relocate the VMCS or
            //   move the VMCS to another system.
            // * Perform a VMPTRLD of the physical address of VMCS region on the
            //   destination processor to establish its current VMCS pointer.
            MigrateStage::Restore => {
                // Volume 3, Section 31.8.2: To migrate a VMCS to another logical
                // processor, a VMM must use the sequence of VMCLEAR, VMPTRLD and
                // VMLAUNCH.
                //
                // We set `resume` to false so that `vmx_enter` will call VMLAUNCH when
                // entering the guest, instead of VMRESUME.
                // SAFETY: Only our thread (which is being migrated and only writes `resume` with
                // interrupts disabled) and its migrate function access `vmx_state.resume`. Writing
                // directly through a raw pointer avoids forming `&mut VmxState`, staying disjoint
                // from any `&mut GuestState` held by the VCPU thread across blocking/preemptible
                // paths.
                unsafe {
                    let vmx_state = UnsafeCell::raw_get(&raw const (*vmx_ptr).vmx_state);
                    (*vmx_state).resume = false;
                }

                // Before performing the VMPTRLD, update the `last_cpu` for
                // `Vcpu::interrupt()` and `vmcs_page` state tracking. It is assumed that
                // the `MigrateStage::Save` stage already happened and that a
                // VMCLEAR has been performed on `last_cpu`, hence the previous value of
                // `last_cpu` must be `INVALID_CPU`.
                let last_cpu = common.last_cpu();
                debug_assert!(last_cpu.load(Ordering::Relaxed) == INVALID_CPU);
                last_cpu.store(thread_proof.scheduler_state().last_cpu(), Ordering::Relaxed);

                // Load the VMCS on the destination processor.
                // SAFETY: By `# Safety`, `vmx_ptr` points to a live `VmxVcpu` whose `vmcs_page`
                // has no `&mut` aliases; place projection `(*vmx_ptr).vmcs_page` borrows only
                // `vmcs_page` without forming `&VmxVcpu`.
                let vmcs_paddr = unsafe { (*vmx_ptr).vmcs_page.physical_address() };
                // SAFETY: As for `vmclear` above. The VMCS was cleared by `MigrateStage::Save`, and
                // no `AutoVmcs` that has not been invalidated is live on this CPU, as the migrate
                // function runs while rescheduling, which a live `AutoVmcs` forbids.
                unsafe { vmptrld(vmcs_paddr.0) };

                // Update the VMCS with the per-CPU variables of the destination
                // processor.
                // SAFETY: The caller guarantees `%gs.base` is initialized and interrupts are
                // disabled during `MigrateStage::Restore`.
                let (cpu_num, default_tss) = unsafe { percpu_cpu_num_and_default_tss() };
                // SAFETY: The VMCS of the VCPU was made current on this CPU above, and the migrate
                // function is called with interrupts disabled, so it remains current. `thread` is
                // our initialized `Thread` whose lock is held during `MigrateStage::Restore` while
                // `thread` is being migrated (and not running elsewhere), so `thread`'s
                // `arch.fs_base` is initialized and not concurrently mutated or `&mut`-borrowed.
                // These are the host state of this CPU, which the next VM exit restores.
                unsafe {
                    vmwrite(
                        VmcsField16::HOST_TR_SELECTOR.encoding(),
                        u64::from(tss_selector(cpu_num)),
                    );
                    vmwrite(
                        VmcsFieldXX::HOST_FS_BASE.encoding(),
                        x86_thread_fs_base(thread) as u64,
                    );
                    vmwrite(VmcsFieldXX::HOST_GS_BASE.encoding(), read_msr(X86_MSR_IA32_GS_BASE));
                    vmwrite(VmcsFieldXX::HOST_TR_BASE.encoding(), default_tss);
                }

                // Invalidate TLB mappings for the VPID.
                invvpid(InvVpid::SingleContext, common.vcpu_id(), 0);
            }
            MigrateStage::Exiting => {
                // SAFETY: Caller guarantees `MigrateStage::Exiting` runs with both
                // `Thread::get_list_lock()` and `thread`'s lock held, and `thread` is
                // `common.thread` so `thread_proof` is for `common.thread`.
                unsafe { common.clear_thread_on_exit(thread_proof) };
            }
        }
    }

    /// Swaps `STAR`, `LSTAR`, `FMASK`, `TSC_AUX` (and `KERNEL_GS_BASE` when `include_gs` is true)
    /// between hardware MSRs and `*msr_state`.
    ///
    /// # Safety
    ///
    /// - Must be called by the thread of the VCPU with interrupts disabled, or by its context
    ///   switch function.
    /// - `msr_state` must be valid for reads and writes with exclusive access for the duration of
    ///   the call.
    unsafe fn context_switch(msr_state: *mut MsrState, include_gs: bool) {
        // SAFETY: Guaranteed by the caller, so nothing else accesses `*msr_state` meanwhile.
        let msr_state = unsafe { &mut *msr_state };
        // SAFETY: These MSRs hold the system call and TSC_AUX state of the thread running on this
        // CPU, which the guest state of the VCPU replaces while the VCPU is entered, and which is
        // swapped back before any other code depends on it.
        unsafe {
            let star = read_msr(X86_MSR_IA32_STAR);
            let lstar = read_msr(X86_MSR_IA32_LSTAR);
            let fmask = read_msr(X86_MSR_IA32_FMASK);
            let tsc_aux = read_msr(X86_MSR_IA32_TSC_AUX);

            write_msr(X86_MSR_IA32_STAR, msr_state.star);
            write_msr(X86_MSR_IA32_LSTAR, msr_state.lstar);
            write_msr(X86_MSR_IA32_FMASK, msr_state.fmask);
            write_msr(X86_MSR_IA32_TSC_AUX, msr_state.tsc_aux);

            msr_state.star = star;
            msr_state.lstar = lstar;
            msr_state.fmask = fmask;
            msr_state.tsc_aux = tsc_aux;

            if include_gs {
                let kernel_gs_base = read_msr(X86_MSR_IA32_KERNEL_GS_BASE);
                write_msr(X86_MSR_IA32_KERNEL_GS_BASE, msr_state.kernel_gs_base);
                msr_state.kernel_gs_base = kernel_gs_base;
            }
        }
    }

    /// # Safety
    ///
    /// - Must be called by the thread of the VCPU (holding `VcpuInUseGuard`, so `current_get()` is
    ///   a live, non-aliasing `Thread`) with interrupts and preemption disabled while `vmcs` is
    ///   current. The caller must keep interrupts and preemption continuously disabled until a
    ///   matching [`Self::save_extended_registers`] call restores host `XCR0` and host extended
    ///   register state before re-enabling interrupts or preemption or context-switching.
    /// - CPL must be 0, `CR0.EM == 0`, `CR0.TS == 0`, and `extended_register_init` must have
    ///   completed on every online CPU (establishing `CR4.OSXSAVE == 1` on each CPU when
    ///   `xsave_supported()` is true).
    /// - `vcpu.extended_register_state()` must contain a valid XSAVE/FXSAVE image previously
    ///   populated by `init_extended_register_state` (in `vmcs_init`) or
    ///   `save_extended_registers` (an all-zeroes buffer faults `#GP(0)` on `xrstors`), and
    ///   hardware `XCR0` must currently match host `XCR0` (a superset of `xcomp_bv`).
    unsafe fn load_extended_registers(vcpu: &Vcpu, vmcs: &AutoVmcs) {
        let vmx_state = vcpu.vmx().vmx_state.get();
        // SAFETY: Only the current thread accesses `vmx_state` and `extended_register_state`
        // while interrupts and preemption are disabled, `extended_register_state` holds a valid
        // XSAVE/FXSAVE image, `|| vmcs.read(VmcsFieldXX::GUEST_CR4)` only executes `vmread` on the
        // current VMCS (without altering interrupts, control/extended registers, or either XSAVE
        // buffer), and caller upholds all `common::xcr::load_extended_registers` preconditions,
        // including keeping interrupts and preemption disabled until a matching
        // `save_extended_registers`.
        unsafe {
            let guest_xcr0 = (*vmx_state).guest_state.xcr0;
            if let Some(host_xcr0) = load_extended_registers(
                &*vcpu.extended_register_state().get(),
                || vmcs.read(VmcsFieldXX::GUEST_CR4),
                guest_xcr0,
            ) {
                (*vmx_state).host_state.xcr0 = host_xcr0;
            }
        }
    }

    /// # Safety
    ///
    /// - Must be called by the thread of the VCPU (holding `VcpuInUseGuard`, so `current_get()` is
    ///   a live, non-aliasing `Thread`) with interrupts and preemption continuously disabled since
    ///   the matching `load_extended_registers` call while `vmcs` remains current (so
    ///   `vmx_state.host_state.xcr0` holds the saved host `XCR0`, a superset of the host thread
    ///   buffer's `xcomp_bv`, and the current thread's extended register buffer still holds the
    ///   saved host XSAVE/FXSAVE image).
    /// - CPL must be 0, `CR0.EM == 0`, `CR0.TS == 0`, and `extended_register_init` must have
    ///   completed on every online CPU (establishing `CR4.OSXSAVE == 1` on each CPU when
    ///   `xsave_supported()` is true).
    unsafe fn save_extended_registers(vcpu: &Vcpu, vmcs: &AutoVmcs) {
        let vmx_state = vcpu.vmx().vmx_state.get();
        // SAFETY: Only the current thread accesses `vmx_state` and `extended_register_state`
        // while interrupts and preemption are continuously disabled since
        // `load_extended_registers`, `|| vmcs.read(VmcsFieldXX::GUEST_CR4)` only executes `vmread`
        // on the current VMCS (without altering interrupts, control/extended registers, or either
        // XSAVE buffer), and caller guarantees a matching `load_extended_registers` saved
        // `host_state.xcr0` and upholds `common::xcr::save_extended_registers` preconditions.
        unsafe {
            let host_xcr0 = (*vmx_state).host_state.xcr0;
            if let Some(guest_xcr0) = save_extended_registers(
                &mut *vcpu.extended_register_state().get(),
                || vmcs.read(VmcsFieldXX::GUEST_CR4),
                host_xcr0,
            ) {
                (*vmx_state).guest_state.xcr0 = guest_xcr0;
            }
        }
    }

    /// Enters the guest, returning once the guest traps, faults, or is kicked.
    ///
    /// While the thread of the VCPU runs this, `vmx_state`, `msr_state`, `pv_clock_state` and
    /// `extended_register_state` are only accessed with interrupts disabled (while an `AutoVmcs`
    /// is valid, or under an `InterruptDisableGuard` in the exit cleanup guard for `msr_state`),
    /// except for `vmx_state.guest_state` and `pv_clock_state` while handling a VM exit, which the
    /// migrate and context switch functions do not access.
    ///
    /// # Safety
    ///
    /// - [`Self::finish_create`] must have completed on `vcpu` (so `vmcs_page` is initialized and
    ///   tracked on `last_cpu`, `extended_register_state` holds a valid XSAVE/FXSAVE image, and
    ///   migrate/context-switch callbacks are registered on `common.thread`).
    /// - Must be called in kernel execution at CPL 0 with `CR0.EM == 0`, `CR0.TS == 0`, hardware
    ///   `XCR0` matching host `XCR0`, `extended_register_init` completed on every online CPU, and
    ///   `%gs.base` and the local APIC initialized.
    pub(in super::super) unsafe fn enter(
        vcpu: &Vcpu,
        packet: &mut zx_port_packet_t,
    ) -> Result<(), Status> {
        let common = vcpu.common();
        let vmx = vcpu.vmx();
        let local_apic_state = vcpu.local_apic_state();
        let pv_clock_state = vcpu.pv_clock_state();
        let (_in_use, current_thread) = common.enter_our_thread()?;
        lockdep::assert_no_locks_held();
        // Ensure a `DeferredDeleteScope` is active across the loop (a no-op when nested inside the
        // `zx_vcpu_enter` syscall root scope) so any `RefPtr` dropped inside `vmexit_handler` while
        // `AutoVmcs` keeps `ints_disabled()` (for example `pv_clock_*` or `PageRequest::wait`)
        // appends to the scope instead of hitting `enqueue_without_scope` with interrupts disabled.
        // Declared before `_defer` and outside the loop so `AutoVmcs` drops (re-enabling
        // interrupts) and `_defer` restores host MSRs before `_deferred_delete` drains if
        // outermost.
        let mut delete_scope = MaybeUninit::<DeferredDeleteScope>::uninit();
        // SAFETY: `delete_scope` is fresh stack storage that is not active on any thread, and
        // `_deferred_delete` drops normally at function exit on the same thread after any inner
        // `AutoVmcs` has dropped (restoring interrupts) and `_defer` has restored host MSRs.
        // `enter_our_thread` verified an initialized `Thread` in blockable thread context
        // (`!blocking_disallowed()`) with interrupts enabled and no spinlocks or
        // `ChainLockTransaction` held, `lockdep::assert_no_locks_held()` checks no lockdep-tracked
        // locks are held, and `VmxVcpu::enter` is a top-level guest-entry loop called without
        // locks conflicting with queued destructors.
        let _deferred_delete = unsafe { DeferredDeleteGuard::enter(&mut delete_scope) };

        let msrs_loaded = Cell::new(false);
        let _defer = zr::defer(|| {
            if msrs_loaded.get() {
                let _irq_guard = InterruptDisableGuard::new();
                // SAFETY: `_in_use` guarantees this is the VCPU's thread, `_irq_guard` disables
                // interrupts, and `vmx.msr_state` is exclusively accessed by this thread while
                // interrupts are disabled (its context-switch callback cannot run concurrently).
                unsafe {
                    Self::context_switch(vmx.msr_state.get(), /*include_gs=*/ true);
                }
                vmx.entered.store(false, Ordering::SeqCst);
            }
            mitigate_spectre_v2_return_to_host();
        });

        let mut result;
        loop {
            // If the thread was killed or suspended, then we should exit with an error.
            // SAFETY: `current_thread` is the live current thread, and this temporary `&Thread` is
            // dropped before `vmexit_handler` can block, reschedule, or migrate `current_thread`.
            if let Err(err) = unsafe { current_thread.as_ref() }.check_kill_or_suspend_signal() {
                core::hint::cold_path();
                return Err(err);
            }
            // Drain any deferred deletions (such as `VmObject`s dropped by `pv_clock_*` or
            // `PageRequest::wait` during a prior VM exit) outside `AutoVmcs` with interrupts
            // enabled before entering the guest indefinitely or running the next VM exit (where
            // `AutoVmcs::invalidate` leaves interrupts disabled until `AutoVmcs` drops).
            lockdep::assert_no_locks_held();
            // SAFETY: `_in_use` (`enter_our_thread()`'s runtime `assert!`) verified an initialized
            // `Thread` in blockable thread context (`!blocking_disallowed()`) with interrupts
            // enabled and no spinlocks or `ChainLockTransaction` held (and any prior iteration's
            // `AutoVmcs` has dropped); `lockdep::assert_no_locks_held()` above checks no
            // lockdep-tracked locks are held (when lockdep is enabled), and `VmxVcpu::enter` is a
            // top-level guest-entry loop called without locks conflicting with queued destructors;
            // any active `DeferredDeleteScope` has no aliasing Rust references (the temporary
            // `&Thread` above has already ended).
            unsafe { drain_current() };
            // SAFETY: `finish_create` initialized `vmcs_page` (tracked on `last_cpu` and kept
            // allocated until drop), `_in_use` (`enter_our_thread()`'s runtime `assert!`) verified
            // `!ints_disabled()`, `!blocking_disallowed()`, and `num_spinlocks_held() == 0` (which
            // also implies no active `ChainLockTransaction` by `KernelTransactionHooks`), and no
            // other `AutoVmcs` is live on this thread.
            let mut vmcs = unsafe { AutoVmcs::new(vmx.vmcs_page.physical_address(), false) };

            // We check whether a kick was requested before entering the guest so that:
            // 1. When we enter the syscall, we can return immediately without entering
            //    the guest.
            // 2. If we have already exited the guest to handle a packet, it allows us
            //    to return and gives user-space a chance to handle that packet, without
            //    the request to kick interfering with the packet in-flight.
            //
            // We also do this after we have disabled interrupts, so if an interrupt was
            // fired before we disabled interrupts, we have the opportunity to check
            // whether a kick was requested, but the interrupt was lost. If an interrupt
            // is fired after we have disabled interrupts, when we enter the guest we
            // will exit due to the interrupt, and run this check again.
            if common.check_and_clear_kicked() {
                core::hint::cold_path();
                return Err(Status::CANCELED);
            }

            if let Err(err) = local_apic_maybe_interrupt(&mut vmcs, local_apic_state) {
                core::hint::cold_path();
                return Err(err);
            }

            // Updates guest system time if the guest subscribed to updates.
            // SAFETY: Only this thread accesses `pv_clock_state`.
            pv_clock_update_system_time(unsafe { &mut *pv_clock_state });

            if !msrs_loaded.get() {
                vmx.entered.store(true, Ordering::SeqCst);
                // SAFETY: `_in_use` guarantees this is the VCPU's thread, `vmcs` disables
                // interrupts, and `vmx.msr_state` is exclusively accessed by this thread while
                // interrupts are disabled (its context-switch callback cannot run concurrently).
                unsafe {
                    Self::context_switch(vmx.msr_state.get(), /*include_gs=*/ true);
                }
                msrs_loaded.set(true);
            }

            // Load guest extended registers and guest `XCR0` tightly around `vmx_enter` with
            // interrupts and preemption disabled (and before flushing L1D$ / microarchitectural
            // buffers) so host context switches never run `xsaves`/`xrstors` with guest FPU state
            // or a guest-narrowed hardware `XCR0`.
            // SAFETY: `_in_use` guarantees this is the VCPU's thread (`current_get()` is live and
            // non-aliasing), `vmcs` is current with interrupts and preemption disabled, hardware
            // `XCR0` matches host `XCR0` (restored immediately after every `vmx_enter` before
            // `vmexit_handler` or `vmcs` drops), `extended_register_state` holds a valid
            // XSAVE/FXSAVE image (populated in `vmcs_init` and updated only by
            // `save_extended_registers`), and caller guarantees CPL 0, `CR0.EM == 0`,
            // `CR0.TS == 0`, and `extended_register_init` completed on every online CPU
            // (establishing `CR4.OSXSAVE == 1` on each CPU when `xsave_supported()`).
            unsafe { Self::load_extended_registers(vcpu, &vmcs) };

            if x86_cpu_should_l1d_flush_on_vmentry() {
                // L1TF: Flush L1D$ before entering vCPU. If the CPU is affected by MDS,
                // also flush microarchitectural buffers.
                // SAFETY: The CPU supports IA32_FLUSH_CMD, and flushing the L1D$ has no other
                // side effects.
                unsafe { write_msr(X86_MSR_IA32_FLUSH_CMD, 1) };
            } else if x86_cpu_should_md_clear_on_user_return() {
                // MDS: If the processor is not affected by L1TF but is affected by MDS or
                // TAA, flush microarchitectural buffers.
                mds_buff_overwrite();
            }

            ktrace_vcpu_enter();

            guest_stats_inc!(vm_entries);
            // SAFETY: `vmcs` disables interrupts, and the VMCS of the VCPU, which `vmcs_init` and
            // `migrate` set up for `vmx_state` and this CPU, is current.
            result = unsafe { vmx_enter(vmx.vmx_state.get()) };
            guest_stats_inc!(vm_exits);

            mitigate_spectre_v2_exit();

            // Save guest extended registers and restore host `XCR0` and host extended registers
            // unconditionally (for both `result.is_ok()` and `result.is_err()`) before
            // `vmexit_handler` (which may invalidate `AutoVmcs`, re-enable interrupts, block, or
            // reschedule) and before `vmcs` drops.
            // SAFETY: Matches `Self::load_extended_registers` directly above with interrupts and
            // preemption continuously disabled while `vmcs` remains current (no
            // `vmcs.invalidate()` or context switch intervened), so the current thread's extended
            // register buffer still holds the saved host image and `vmx_state.host_state.xcr0`
            // holds the saved host `XCR0`. Caller guarantees CPL 0, `CR0.EM == 0`, `CR0.TS == 0`,
            // and `extended_register_init` completed on every online CPU.
            unsafe { Self::save_extended_registers(vcpu, &vmcs) };

            if result.is_ok() {
                let vmx_state = vmx.vmx_state.get();
                // Hoist `host_xcr0` (captured by `load_extended_registers` when `xsave_supported()`
                // is true) before forming `&mut (*vmx_state).guest_state` so no whole-`Vcpu` or
                // `vmx_state.host_state` access overlaps the `&mut` references passed to
                // `vmexit_handler` (sound under both Stacked Borrows and Tree Borrows).
                // SAFETY: `_in_use` guarantees exclusive access to `vmx_state.host_state` on this
                // thread (the migrate function only accesses `resume`).
                let host_xcr0 = unsafe { (*vmx_state).host_state.xcr0 };
                // SAFETY: Only this thread and its migrate function access `vmx_state`, and the
                // migrate function only accesses `resume` (disjoint from `guest_state`), which
                // this thread writes while interrupts are disabled. `common`, `local_apic_state`,
                // and `pv_clock_state` were projected before forming
                // `&mut (*vmx_state).guest_state` and `&mut *pv_clock_state`, avoiding any
                // whole-`&Vcpu` reborrow while those `&mut` references are live (sound under both
                // Stacked Borrows and Tree Borrows). `_in_use` grants exclusive non-reentrant
                // access to `pv_clock_state` (byte-disjoint from `vmx_state.guest_state`,
                // `common`, and `local_apic_state`) and `local_apic_state.timer` (outside
                // `deadline_callback`), and `local_apic_state` is an initialized pinned field of
                // `vcpu` whose `timer` is canceled in `Vcpu::recycle` before any `&mut` covers
                // `Vcpu` or `local_apic_state`. `vmcs` was created in this iteration and has not
                // been invalidated, `_in_use` (`enter_our_thread()`'s runtime `assert!`) verified
                // `!ints_disabled()`, `!blocking_disallowed()`, and `num_spinlocks_held() == 0`
                // (so no spinlocks, thread lock, or active `ChainLockTransaction` are held),
                // `vmx_exit_asm` ran `popf` (restoring the host's pre-entry `RFLAGS`, where
                // `DF == 0` holds by the x86-64 SysV ABI), and the VM exit entered CPL 0 with
                // `DR7.GD` clear and `%gs.base` restored from `HOST_GS_BASE` (which `vmcs_init` and
                // `migrate` set to this CPU's initialized `x86_percpu`) on this running VCPU thread
                // with the local APIC initialized.
                unsafe {
                    (*vmx_state).resume = true;
                    result = vmexit_handler(
                        &mut vmcs,
                        &mut (*vmx_state).guest_state,
                        host_xcr0,
                        common,
                        local_apic_state,
                        &mut *pv_clock_state,
                        packet,
                    );
                }
            } else {
                core::hint::cold_path();
                ktrace_vcpu_exit(VcpuExit::Failure, vmcs.read(VmcsFieldXX::GUEST_RIP));
                let error = vmcs.read(VmcsField32::INSTRUCTION_ERROR);
                log_vcpu_enter_failed(error);
            }
            if result.is_err() {
                core::hint::cold_path();
                break;
            }
        }
        if result == Err(Status::NEXT) { Ok(()) } else { result }
    }

    /// Reads the VCPU's register state.
    ///
    /// # Safety
    ///
    /// [`Self::finish_create`] must have completed on `vcpu`.
    pub(in super::super) unsafe fn read_state(vcpu: &Vcpu) -> Result<zx_vcpu_state_t, Status> {
        let vmx = vcpu.vmx();
        let (_in_use, _) = vcpu.common().enter_our_thread()?;
        let mut vcpu_state = zx_vcpu_state_t::default();
        // SAFETY: `_in_use` guarantees this is the VCPU's thread in a non-reentrant context, so
        // nothing else accesses `vmx_state.guest_state`.
        register_copy!(&mut vcpu_state, unsafe { &(*vmx.vmx_state.get()).guest_state });
        // SAFETY: `finish_create` initialized `vmcs_page`, and `_in_use` (`enter_our_thread()`'s
        // runtime `assert!`) verified `!ints_disabled()`, `!blocking_disallowed()`, and
        // `num_spinlocks_held() == 0` (which also implies no active `ChainLockTransaction` by
        // `KernelTransactionHooks`).
        let vmcs = unsafe { AutoVmcs::new(vmx.vmcs_page.physical_address(), false) };
        vcpu_state.rsp = vmcs.read(VmcsFieldXX::GUEST_RSP);
        vcpu_state.rflags = read_user_rflags(vmcs.read(VmcsFieldXX::GUEST_RFLAGS));
        Ok(vcpu_state)
    }

    /// Writes the VCPU's register state.
    ///
    /// # Safety
    ///
    /// [`Self::finish_create`] must have completed on `vcpu`.
    pub(in super::super) unsafe fn write_state(
        vcpu: &Vcpu,
        vcpu_state: &zx_vcpu_state_t,
    ) -> Result<(), Status> {
        let vmx = vcpu.vmx();
        let (_in_use, _) = vcpu.common().enter_our_thread()?;
        // SAFETY: `_in_use` guarantees this is the VCPU's thread in a non-reentrant context, so
        // nothing else accesses `vmx_state.guest_state`.
        register_copy!(unsafe { &mut (*vmx.vmx_state.get()).guest_state }, vcpu_state);
        // SAFETY: `finish_create` initialized `vmcs_page`, and `_in_use` (`enter_our_thread()`'s
        // runtime `assert!`) verified `!ints_disabled()`, `!blocking_disallowed()`, and
        // `num_spinlocks_held() == 0` (which also implies no active `ChainLockTransaction` by
        // `KernelTransactionHooks`).
        let mut vmcs = unsafe { AutoVmcs::new(vmx.vmcs_page.physical_address(), false) };
        // SAFETY: The guest RSP is guest state, and does not affect the host.
        unsafe { vmcs.write(VmcsFieldXX::GUEST_RSP, vcpu_state.rsp) };
        if let Some(user_flags) =
            apply_user_rflags(|| vmcs.read(VmcsFieldXX::GUEST_RFLAGS), vcpu_state.rflags)
        {
            // SAFETY: Only the user flags of the guest RFLAGS, which is guest state, are changed.
            unsafe { vmcs.write(VmcsFieldXX::GUEST_RFLAGS, user_flags) };
        }
        Ok(())
    }

    /// Writes the VCPU's pending I/O state.
    pub(in super::super) fn write_io_state(
        vcpu: &Vcpu,
        io_state: &zx_vcpu_io_t,
    ) -> Result<(), Status> {
        let vmx = vcpu.vmx();
        let (_in_use, _) = vcpu.common().enter_our_thread()?;
        // SAFETY: `_in_use` guarantees this is the VCPU's thread in a non-reentrant context, so
        // nothing else accesses `vmx_state.guest_state`.
        let rax = unsafe { &mut (*vmx.vmx_state.get()).guest_state.rax };
        write_io_rax(rax, io_state)
    }

    /// Clears the VMCS from `last_cpu` (taken from `VcpuCommon::take_last_cpu()`), if still
    /// loaded.
    ///
    /// Called from `Vcpu`'s `PinnedDrop::drop` before `free_vpid` so another VCPU cannot reuse the
    /// VPID while this VMCS is still loaded on its last CPU.
    ///
    /// # Safety
    ///
    /// - `Vcpu::teardown_shared` must have completed so `thread`'s migrate and context-switch
    ///   callbacks are unregistered, `last_cpu` is the quiescent final CPU taken from
    ///   `VcpuCommon::take_last_cpu()`, and no live `AutoVmcs` holds `self.vmcs_page`.
    /// - If `last_cpu != INVALID_CPU`, VMXON (`VmxGuestState`) must still be active on `last_cpu`
    ///   (the owning `Guest` is still alive and no CPU has been unplugged), and `self.vmcs_page`
    ///   must be allocated and stamped under `VmxInfo` (as guaranteed by [`Self::init`]).
    pub(in super::super) unsafe fn clear_vmcs(&mut self, last_cpu: u32) {
        debug_assert!(self.vmcs_page.is_allocated());
        if last_cpu != INVALID_CPU {
            // Clear VMCS state from the CPU.
            //
            // The destructor may be called from a different thread, therefore we must
            // IPI the CPU that last ran the thread.
            let paddr = self.vmcs_page.physical_address();
            // SAFETY: `MpIpiTarget::Mask` does not require interrupts to be disabled. By
            // `# Safety`, `vmcs_page` is allocated and stamped (`Self::init`), VMXON
            // (`VmxGuestState`) is still active on `last_cpu`, `teardown_shared` already
            // unregistered callbacks so `last_cpu` is the only CPU where this VMCS may be loaded
            // and no live `AutoVmcs` holds it, and `vmcs_page` is only accessed through VMX
            // instructions.
            unsafe {
                mp::sync_exec(MpIpiTarget::Mask, cpu_num_to_mask(last_cpu), || {
                    vmclear(paddr.0);
                });
            }
        }
    }
}

/// x86-specific VMX unit tests.
#[cfg(ktest)]
#[unittest::suite(name = "x86_vmx")]
mod tests {
    use super::{VmxState, vmx_enter};
    use crate::arch_rs::x86::feature::{X86_FEATURE_VMX, x86_feature_test};
    use crate::arch_rs::x86::hypervisor::vmx::cpu_state::{alloc_vmx_state, free_vmx_state};
    use crate::arch_rs::{arch_interrupt_restore, arch_interrupt_save};
    use kprint::kprintln;
    use unittest::{assert_ok, expect_err};
    use zx_status::Status;

    /// Exercise the error path when a vmlaunch fails.
    #[test]
    fn vmlaunch_fail() {
        // Allocate the VMX state, as creating a guest does, which will both determine
        // if VMX is supported, and set up the CPU state correctly if so.
        let mut result = Err(Status::NOT_SUPPORTED);
        if x86_feature_test(X86_FEATURE_VMX) {
            // SAFETY: Kernel unit tests run after `LK_INIT_LEVEL_KERNEL` initialization has
            // completed, CPU hotplug does not run during this unit test, and `_free_vmx` below
            // calls `free_vmx_state` if this succeeds.
            result = unsafe { alloc_vmx_state() };
        }
        if result == Err(Status::NOT_SUPPORTED) {
            kprintln!("VMX not supported. Skipping test.");
            return true;
        }
        assert_ok!(result);
        // SAFETY: Kernel unit tests run after `LK_INIT_LEVEL_KERNEL` initialization has completed,
        // this matches the successful `alloc_vmx_state` call above, no VMCS was loaded, and CPU
        // hotplug does not run during this unit test.
        let _free_vmx = zr::defer(|| unsafe { free_vmx_state() });

        // Attempt to launch an empty VMCS state.
        //
        // The state is invalid and we haven't performed a "vmptrld" on it, so
        // the vmlaunch will fail. However, the pointers are all valid, so we
        // shouldn't fault, but gracefully return ZX_ERR_INTERNAL.
        let mut state = VmxState::default();
        let interrupt_state = arch_interrupt_save();
        // SAFETY: Interrupts are disabled, `state` is valid, and no VMCS is current on this CPU.
        let result = unsafe { vmx_enter(&mut state) };
        arch_interrupt_restore(interrupt_state);
        expect_err!(result, Status::INTERNAL);
    }
}
