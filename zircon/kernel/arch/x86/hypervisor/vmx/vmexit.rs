// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Handling of Intel VMX VM exits.

use core::sync::atomic::Ordering;
use debug::{dprintf, ltracef};
use zx_status::Status;
use zx_types::{
    ZX_ERR_INTERNAL_INTR_KILLED, ZX_GUEST_TRAP_BELL, zx_gpaddr_t, zx_port_packet_t, zx_vaddr_t,
};

use super::super::common::cpuid::{CpuidRegs, emulate_cpuid, mask_xsave_cpuid, xsave_cpuid_bounds};
use super::super::common::hypercall::{VmCallInfo, handle_hypercall};
use super::super::common::local_apic::LocalApicState;
use super::super::common::msr::{CommonRdmsr, handle_common_rdmsr, handle_common_wrmsr};
use super::super::common::pv::PvClockState;
use super::super::common::regs::{
    GuestRegDump, cr0_cache_bits_invalid, default_operand_size as common_default_operand_size,
    dump_guest_regs,
};
use super::super::common::trap::{
    IoInfo, MemTrapInfo, dispatch_mem_trap, handle_gpa_page_fault, handle_io_trap,
};
use super::super::common::vcpu_common::VcpuCommon;
use super::super::common::xcr::emulate_xsetbv;
use super::invalidate::{InvVpid, invvpid};
use super::state::GuestState;
use super::vmcs::{
    AutoVmcs, ENTRY_CTLS_64BIT_MODE, GUEST_XX_ACCESS_RIGHTS_D, GUEST_XX_ACCESS_RIGHTS_DPL_USER,
    GUEST_XX_ACCESS_RIGHTS_L, INTERRUPTIBILITY_MOV_SS_BLOCKING, INTERRUPTIBILITY_STI_BLOCKING,
    PROCBASED_CTLS2_INVPCID, VmcsField32, VmcsField64, VmcsFieldXX, X86_MSR_IA32_VMX_ENTRY_CTLS,
    X86_MSR_IA32_VMX_TRUE_ENTRY_CTLS, cr0_is_invalid,
};
use crate::arch_rs::set_blocking_disallowed;
use crate::arch_rs::x86::exceptions::x86_call_external_interrupt_handler;
use crate::arch_rs::x86::feature::{X86_FEATURE_PKU, X86CpuidLeafNum};
use crate::arch_rs::x86::interrupts::X86_INT_PLATFORM_BASE;
use crate::arch_rs::x86::registers::{
    X86_CR0_CD, X86_CR0_ET, X86_CR0_NE, X86_CR0_NW, X86_CR0_PG, X86_EFER_LMA, X86_EFER_LME,
    X86_MSR_IA32_MISC_ENABLE,
};
use crate::arch_rs::x86::x86::read_msr;
use crate::hypervisor::aspace::GuestPhysicalAspace;
use crate::hypervisor::ktrace::{VcpuExit, ktrace_vcpu_exit};
use crate::hypervisor::state_invalidator::Invalidate;
use crate::hypervisor::trap_map::TrapMap;
use crate::kernel::bits::{bit, bit_shift, bits, bits_shift};
use crate::kernel::percpu::PerCpu;

const LOCAL_TRACE: u32 = 0;

/// `ZX_ERR_INTERNAL_INTR_KILLED`, which `Status` has no constant for.
const INTERNAL_INTR_KILLED: Status = Status::err_from_raw(ZX_ERR_INTERNAL_INTR_KILLED);

/// Unvirtualized XCR0-gated feature cleared from `CPUID.(0x7, 0)` EBX: MPX (14).
const VMX_LEAF7_SUBLEAF0_EBX_CLEAR_MASK: u32 = 1 << 14;

/// Unvirtualized XCR0/XSS-gated features cleared from `CPUID.(0x7, 0)` ECX:
/// PKU (3), OSPKE (4), CET_SS (7).
const VMX_LEAF7_SUBLEAF0_ECX_CLEAR_MASK: u32 = (1u32 << X86_FEATURE_PKU.bit) | (1 << 4) | (1 << 7);

/// Unvirtualized XCR0/XSS-gated features cleared from `CPUID.(0x7, 0)` EDX (beyond the AVX-512
/// bits already cleared in [`emulate_cpuid`]): AVX512_VP2INTERSECT (8), CET_IBT (20),
/// AMX_BF16 (22), AVX512_FP16 (23), AMX_TILE (24), AMX_INT8 (25).
const VMX_LEAF7_SUBLEAF0_EDX_CLEAR_MASK: u32 =
    (1 << 8) | (1 << 20) | (1 << 22) | (1 << 23) | (1 << 24) | (1 << 25);

/// Increments the guest statistic `$name` of the current CPU.
macro_rules! guest_stats_inc {
    ($name:ident) => {
        // Relaxed: the statistics are independent counters that do not synchronize any other
        // memory.
        PerCpu::get_current().gstats.arch.$name.fetch_add(1, Ordering::Relaxed)
    };
}

/// VMX exit reasons.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ExitReason(u32);

impl ExitReason {
    const EXCEPTION_OR_NMI: Self = Self(0);
    const EXTERNAL_INTERRUPT: Self = Self(1);
    const TRIPLE_FAULT: Self = Self(2);
    const INIT_SIGNAL: Self = Self(3);
    const STARTUP_IPI: Self = Self(4);
    const IO_SMI: Self = Self(5);
    const OTHER_SMI: Self = Self(6);
    const INTERRUPT_WINDOW: Self = Self(7);
    const NMI_WINDOW: Self = Self(8);
    const TASK_SWITCH: Self = Self(9);
    const CPUID: Self = Self(10);
    const GETSEC: Self = Self(11);
    const HLT: Self = Self(12);
    const INVD: Self = Self(13);
    const INVLPG: Self = Self(14);
    const RDPMC: Self = Self(15);
    const RDTSC: Self = Self(16);
    const RSM: Self = Self(17);
    const VMCALL: Self = Self(18);
    const VMCLEAR: Self = Self(19);
    const VMLAUNCH: Self = Self(20);
    const VMPTRLD: Self = Self(21);
    const VMPTRST: Self = Self(22);
    const VMREAD: Self = Self(23);
    const VMRESUME: Self = Self(24);
    const VMWRITE: Self = Self(25);
    const VMXOFF: Self = Self(26);
    const VMXON: Self = Self(27);
    const CONTROL_REGISTER_ACCESS: Self = Self(28);
    const MOV_DR: Self = Self(29);
    const IO_INSTRUCTION: Self = Self(30);
    const RDMSR: Self = Self(31);
    const WRMSR: Self = Self(32);
    const ENTRY_FAILURE_GUEST_STATE: Self = Self(33);
    const ENTRY_FAILURE_MSR_LOADING: Self = Self(34);
    const MWAIT: Self = Self(36);
    const MONITOR_TRAP_FLAG: Self = Self(37);
    const MONITOR: Self = Self(39);
    const PAUSE: Self = Self(40);
    const ENTRY_FAILURE_MACHINE_CHECK: Self = Self(41);
    const TPR_BELOW_THRESHOLD: Self = Self(43);
    const APIC_ACCESS: Self = Self(44);
    const VIRTUALIZED_EOI: Self = Self(45);
    const ACCESS_GDTR_OR_IDTR: Self = Self(46);
    const ACCESS_LDTR_OR_TR: Self = Self(47);
    const EPT_VIOLATION: Self = Self(48);
    const EPT_MISCONFIGURATION: Self = Self(49);
    const INVEPT: Self = Self(50);
    const RDTSCP: Self = Self(51);
    const VMX_PREEMPT_TIMER_EXPIRED: Self = Self(52);
    const INVVPID: Self = Self(53);
    const WBINVD_OR_WBNOINVD: Self = Self(54);
    const XSETBV: Self = Self(55);
    const APIC_WRITE: Self = Self(56);
    const RDRAND: Self = Self(57);
    const INVPCID: Self = Self(58);
    const VMFUNC: Self = Self(59);
    const ENCLS: Self = Self(60);
    const RDSEED: Self = Self(61);
    const PAGE_MODIFICATION_LOG_FULL: Self = Self(62);
    const XSAVES: Self = Self(63);
    const XRSTORS: Self = Self(64);
    const SPP_EVENT: Self = Self(66);
    const UMWAIT: Self = Self(67);
    const TPAUSE: Self = Self(68);
    const LOADIWKEY: Self = Self(69);
}

/// Returns the name of `exit_reason`.
fn exit_reason_name(exit_reason: ExitReason) -> &'static str {
    macro_rules! exit_reason_name {
        ($($name:ident),* $(,)?) => {
            match exit_reason {
                $(ExitReason::$name => stringify!($name),)*
                _ => "UNKNOWN",
            }
        };
    }
    exit_reason_name!(
        EXCEPTION_OR_NMI,
        EXTERNAL_INTERRUPT,
        TRIPLE_FAULT,
        INIT_SIGNAL,
        STARTUP_IPI,
        IO_SMI,
        OTHER_SMI,
        INTERRUPT_WINDOW,
        NMI_WINDOW,
        TASK_SWITCH,
        CPUID,
        GETSEC,
        HLT,
        INVD,
        INVLPG,
        RDPMC,
        RDTSC,
        RSM,
        VMCALL,
        VMCLEAR,
        VMLAUNCH,
        VMPTRLD,
        VMPTRST,
        VMREAD,
        VMRESUME,
        VMWRITE,
        VMXOFF,
        VMXON,
        CONTROL_REGISTER_ACCESS,
        MOV_DR,
        IO_INSTRUCTION,
        RDMSR,
        WRMSR,
        ENTRY_FAILURE_GUEST_STATE,
        ENTRY_FAILURE_MSR_LOADING,
        MWAIT,
        MONITOR_TRAP_FLAG,
        MONITOR,
        PAUSE,
        ENTRY_FAILURE_MACHINE_CHECK,
        TPR_BELOW_THRESHOLD,
        APIC_ACCESS,
        VIRTUALIZED_EOI,
        ACCESS_GDTR_OR_IDTR,
        ACCESS_LDTR_OR_TR,
        EPT_VIOLATION,
        EPT_MISCONFIGURATION,
        INVEPT,
        RDTSCP,
        VMX_PREEMPT_TIMER_EXPIRED,
        INVVPID,
        WBINVD_OR_WBNOINVD,
        XSETBV,
        APIC_WRITE,
        RDRAND,
        INVPCID,
        VMFUNC,
        ENCLS,
        RDSEED,
        PAGE_MODIFICATION_LOG_FULL,
        XSAVES,
        XRSTORS,
        SPP_EVENT,
        UMWAIT,
        TPAUSE,
        LOADIWKEY,
    )
}

/// VM exit interruption type.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct InterruptionType(u8);

impl InterruptionType {
    const EXTERNAL_INTERRUPT: Self = Self(0);
    const NON_MASKABLE_INTERRUPT: Self = Self(2);
    const HARDWARE_EXCEPTION: Self = Self(3);
    const SOFTWARE_EXCEPTION: Self = Self(6);
}

/// The type of a control register access.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CrAccessType(u8);

impl CrAccessType {
    const MOV_TO_CR: Self = Self(0);
    const MOV_FROM_CR: Self = Self(1);
    const CLTS: Self = Self(2);
    const LMSW: Self = Self(3);
}

/// Stores VM exit info from VMCS fields.
struct ExitInfo {
    entry_failure: bool,
    exit_reason: ExitReason,
    exit_instruction_length: u32,
    guest_rip: u64,
}

impl ExitInfo {
    /// Reads the VM exit info of `vmcs`.
    fn new(vmcs: &AutoVmcs) -> Self {
        // From Volume 3, Section 26.7.
        let full_exit_reason = u64::from(vmcs.read(VmcsField32::EXIT_REASON));
        let entry_failure = bit(full_exit_reason, 31) != 0;
        let exit_reason = ExitReason(bits(full_exit_reason, 15, 0) as u32);

        let exit_instruction_length = vmcs.read(VmcsField32::EXIT_INSTRUCTION_LENGTH);
        let guest_rip = vmcs.read(VmcsFieldXX::GUEST_RIP);

        let exit_info = Self { entry_failure, exit_reason, exit_instruction_length, guest_rip };
        if exit_reason == ExitReason::EXTERNAL_INTERRUPT
            || exit_reason == ExitReason::IO_INSTRUCTION
        {
            return exit_info;
        }

        ltracef!("entry failure: {}\n", entry_failure);
        ltracef!("exit reason: {:#x} ({})\n", exit_reason.0, exit_reason_name(exit_reason));
        ltracef!("exit instruction length: {:#x}\n", exit_instruction_length);
        ltracef!("guest activity state: {:#x}\n", vmcs.read(VmcsField32::GUEST_ACTIVITY_STATE));
        ltracef!(
            "guest interruptibility state: {:#x}\n",
            vmcs.read(VmcsField32::GUEST_INTERRUPTIBILITY_STATE)
        );
        ltracef!("guest linear address: {:#x}\n", vmcs.read(VmcsFieldXX::GUEST_LINEAR_ADDRESS));
        ltracef!("guest rip: {:#x}\n", guest_rip);
        exit_info
    }
}

/// Stores VM exit interruption information. See Volume 3, Section 24.9.2.
struct ExitInterruptionInfo {
    vector: u8,
    interruption_type: InterruptionType,
    error_code_valid: bool,
    valid: bool,
}

impl ExitInterruptionInfo {
    /// Reads the VM exit interruption information of `vmcs`.
    fn new(vmcs: &AutoVmcs) -> Self {
        let int_info = u64::from(vmcs.read(VmcsField32::EXIT_INTERRUPTION_INFORMATION));
        Self {
            vector: bits(int_info, 7, 0) as u8,
            interruption_type: InterruptionType(bits_shift(int_info, 10, 8) as u8),
            error_code_valid: bit(int_info, 11) != 0,
            valid: bit(int_info, 31) != 0,
        }
    }
}

/// Stores EPT violation info from the VMCS exit qualification field.
struct EptViolationInfo {
    read: bool,
    write: bool,
    instruction: bool,
}

impl EptViolationInfo {
    /// Decodes the exit qualification of an EPT violation.
    fn new(qualification: u64) -> Self {
        // From Volume 3C, Table 27-7.
        Self {
            read: bit(qualification, 0) != 0,
            write: bit(qualification, 1) != 0,
            instruction: bit(qualification, 2) != 0,
        }
    }
}

/// Stores control register access info from the VMCS exit qualification field.
struct CrAccessInfo {
    cr_number: u8,
    access_type: CrAccessType,
    reg: u8,
}

impl CrAccessInfo {
    /// Decodes the exit qualification of a control register access.
    fn new(qualification: u64) -> Self {
        // From Volume 3, Table 27-3.
        Self {
            cr_number: bits(qualification, 3, 0) as u8,
            access_type: CrAccessType(bits_shift(qualification, 5, 4) as u8),
            reg: bits_shift(qualification, 11, 8) as u8,
        }
    }
}

/// Decodes the VMX exit qualification of an IO instruction into [`IoInfo`].
fn io_info_from_qualification(qualification: u64) -> IoInfo {
    IoInfo {
        access_size: (bits(qualification, 2, 0) + 1) as u8,
        input: bit_shift(qualification, 3) != 0,
        string: bit_shift(qualification, 4) != 0,
        repeat: bit_shift(qualification, 5) != 0,
        port: bits_shift(qualification, 31, 16) as u16,
    }
}

#[cold]
#[inline(never)]
fn dump_guest_state(guest_state: &GuestState, exit_info: &ExitInfo) {
    dump_guest_regs(&GuestRegDump {
        rax: guest_state.rax,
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
        rip: exit_info.guest_rip,
        cr2: guest_state.cr2,
        xcr0: guest_state.xcr0,
    });

    dprintf!(INFO, "entry failure: {}\n", u8::from(exit_info.entry_failure));
    dprintf!(INFO, "exit instruction length: {}\n", exit_info.exit_instruction_length);
}

#[cold]
#[inline(never)]
fn log_vmexit_error(
    guest_state: &GuestState,
    exit_reason: ExitReason,
    guest_rip: u64,
    exit_instruction_length: u32,
    entry_failure: bool,
    status: Status,
) {
    dprintf!(
        CRITICAL,
        "hypervisor: VM exit handler for {} ({}) returned {}\n",
        exit_reason_name(exit_reason),
        exit_reason.0,
        status.into_raw()
    );
    dump_guest_state(
        guest_state,
        &ExitInfo { entry_failure, exit_reason, exit_instruction_length, guest_rip },
    );
}

fn next_rip(guest_rip: u64, instruction_length: u32, vmcs: &mut AutoVmcs) {
    // SAFETY: The guest RIP is guest state, and does not affect the host.
    unsafe {
        vmcs.write(VmcsFieldXX::GUEST_RIP, guest_rip.wrapping_add(u64::from(instruction_length)))
    };

    // Clear any flags blocking interrupt injection for a single instruction.
    let guest_interruptibility = vmcs.read(VmcsField32::GUEST_INTERRUPTIBILITY_STATE);
    let new_interruptibility = guest_interruptibility
        & !(INTERRUPTIBILITY_STI_BLOCKING | INTERRUPTIBILITY_MOV_SS_BLOCKING);
    if new_interruptibility != guest_interruptibility {
        // SAFETY: The guest interruptibility state is guest state, and does not affect the host.
        unsafe { vmcs.write(VmcsField32::GUEST_INTERRUPTIBILITY_STATE, new_interruptibility) };
    }
}

/// Dispatches an external interrupt that caused a VM exit.
///
/// # Safety
///
/// - `vmcs` must not have been invalidated (so hardware interrupts and preemption remain disabled
///   on the current CPU).
/// - CPL must be 0, `RFLAGS.DF == 0`, `DR7.GD` must be clear, and `%gs.base` must point to the
///   calling CPU's `x86_percpu` with `PerCpu`, `current_thread`, and the local APIC initialized.
/// - `TimerLock`, `IpiTaskLock`, and `INTERRUPT_MANAGER`'s spinlock must not be held.
unsafe fn handle_external_interrupt(vmcs: &mut AutoVmcs) {
    let int_info = ExitInterruptionInfo::new(vmcs);
    debug_assert!(int_info.valid);
    debug_assert!(int_info.interruption_type == InterruptionType::EXTERNAL_INTERRUPT);
    // Soundness requires `vector >= X86_INT_PLATFORM_BASE.0` (in particular, never `X86_INT_NMI`,
    // which assumes `%rsp` is on the NMI IST stack in `exceptions.S`).
    assert!(int_info.vector >= X86_INT_PLATFORM_BASE.0);
    // Clear blocking disallowed before invoking the interrupt handler (which
    // asserts `!blocking_disallowed()`), and dispatch the handler (which
    // issues the Local APIC EOI) before invalidating the VMCS (which re-enables
    // preemption).
    set_blocking_disallowed(false);
    // SAFETY: Discharged by `# Safety`, `set_blocking_disallowed(false)` above, and the assertion
    // that `int_info.vector` (`u8`, so `<= 255`) is `>= X86_INT_PLATFORM_BASE.0` (and therefore
    // not `X86_INT_NMI`).
    unsafe { x86_call_external_interrupt_handler(u64::from(int_info.vector)) };
    vmcs.invalidate();
}

fn handle_interrupt_window(vmcs: &mut AutoVmcs) {
    vmcs.interrupt_window_exiting(false);
}

/// Applies VMX CPUID masking for leaves `0x7` and `0xD` after [`emulate_cpuid`] so advertised
/// extended state components and XCR0/XSS-gated features match [`emulate_xsetbv`].
///
/// `allowed_xcr0` is the mask of `XCR0` bits permitted for the guest (`host_xcr0 &
/// GUEST_XCR0_MASK` when XSAVE is supported, or `0` otherwise); for leaf `0xD` subleaf `0`,
/// `max_xsave_size` supplies the maximum XSAVE area size (`ECX`) for `allowed_xcr0`.
fn mask_vmx_cpuid(
    leaf: u32,
    subleaf: u32,
    allowed_xcr0: u64,
    max_xsave_size: Option<u32>,
    regs: &mut CpuidRegs,
) {
    match leaf {
        leaf if leaf == X86CpuidLeafNum::ExtendedFeatureFlags as u32 => {
            if subleaf == 0 {
                // Clamp max subleaf to 0 so guests do not probe unmasked subleaves > 0 (such as
                // AVX512_BF16 or AMX_FP16), and clear unvirtualized XCR0/XSS-gated features.
                regs.rax = 0;
                regs.rbx &= u64::from(!VMX_LEAF7_SUBLEAF0_EBX_CLEAR_MASK);
                regs.rcx &= u64::from(!VMX_LEAF7_SUBLEAF0_ECX_CLEAR_MASK);
                regs.rdx &= u64::from(!VMX_LEAF7_SUBLEAF0_EDX_CLEAR_MASK);
            } else {
                *regs = CpuidRegs { rax: 0, rbx: 0, rcx: 0, rdx: 0 };
            }
        }
        leaf if leaf == X86CpuidLeafNum::XSave as u32 => {
            mask_xsave_cpuid(subleaf, allowed_xcr0, max_xsave_size, regs);
        }
        _ => {}
    }
}

fn handle_cpuid(
    exit_info: &ExitInfo,
    vmcs: &mut AutoVmcs,
    guest_state: &mut GuestState,
    host_xcr0: u64,
    apic_id: u16,
) -> Result<(), Status> {
    next_rip(exit_info.guest_rip, exit_info.exit_instruction_length, vmcs);
    let leaf = guest_state.rax as u32;
    let subleaf = guest_state.rcx as u32;
    let mut regs = CpuidRegs {
        rax: guest_state.rax,
        rbx: guest_state.rbx,
        rcx: guest_state.rcx,
        rdx: guest_state.rdx,
    };
    let result = emulate_cpuid(&mut regs, apic_id, guest_state.xcr0, || {
        (vmcs.read(VmcsField32::PROCBASED_CTLS2) & PROCBASED_CTLS2_INVPCID) != 0
    });
    if result.is_ok() {
        let (allowed_xcr0, max_xsave_size) = xsave_cpuid_bounds(leaf, subleaf, host_xcr0)?;
        mask_vmx_cpuid(leaf, subleaf, allowed_xcr0, max_xsave_size, &mut regs);
    }
    guest_state.rax = regs.rax;
    guest_state.rbx = regs.rbx;
    guest_state.rcx = regs.rcx;
    guest_state.rdx = regs.rdx;
    result
}

fn handle_hlt(
    exit_info: &ExitInfo,
    vmcs: &mut AutoVmcs,
    local_apic_state: &LocalApicState,
) -> Result<(), Status> {
    next_rip(exit_info.guest_rip, exit_info.exit_instruction_length, vmcs);
    vmcs.invalidate();
    local_apic_state.wait_for_interrupt()
}

fn handle_cr0_write(
    vmcs: &mut AutoVmcs,
    vpid: u16,
    val: u64,
    local_apic_state: &LocalApicState,
) -> Result<(), Status> {
    // X86_CR0_NE is masked so that guests may write to it, but depending on
    // IA32_VMX_CR0_FIXED0 it might be unsupported in VMX operation to set it to
    // zero. Allow the guest to control its value in CR0_READ_SHADOW but not in
    // GUEST_CR0 so that GUEST_CR0 stays valid.
    let mut cr0 = val | X86_CR0_NE;
    if cr0_is_invalid(vmcs, cr0) {
        core::hint::cold_path();
        return Err(Status::INVALID_ARGS);
    }

    // From Volume 3, Table 11-5: CD=0 and NW=1 is an invalid setting and should
    // generate a GP fault.
    if cr0_cache_bits_invalid(val) {
        core::hint::cold_path();
        local_apic_state.inject_gp_fault();
        return Ok(());
    }

    // If CR0.PG is being changed, then invalidate the VPID.
    let cr0_changed = val ^ vmcs.read(VmcsFieldXX::GUEST_CR0);
    if cr0_changed & X86_CR0_PG != 0 {
        invvpid(InvVpid::SingleContext, vpid, 0);
    }

    // From Volume 3, Section 26.3.2.1: CR0 is loaded from the CR0 field with the
    // exception of the following bits, which are never modified on VM entry: ET
    // (bit 4); reserved bits ...; NW (bit 29) and CD (bit 30). The values of
    // these bits in the CR0 field are ignored.
    //
    // Even though these bits will be ignored on VM entry, to ensure that
    // GUEST_CR0 matches the actual value of CR0 while the guest is running set
    // those bits to match the host values. This is done only to make debugging
    // simpler.
    cr0 &= !(X86_CR0_NW | X86_CR0_CD);
    cr0 |= X86_CR0_ET;
    // SAFETY: The guest CR0 is guest state, and does not affect the host.
    unsafe { vmcs.write(VmcsFieldXX::GUEST_CR0, cr0) };

    // From Volume 3, Section 25.3: For each position corresponding to a bit clear
    // in the CR0 guest/host mask, the destination operand is loaded with the
    // value of the corresponding bit in CR0. For each position corresponding to a
    // bit set in the CR0 guest/host mask, the destination operand is loaded with
    // the value of the corresponding bit in the CR0 read shadow.
    //
    // Allow the guest to control the shadow.
    // SAFETY: The CR0 read shadow is only observed by the guest.
    unsafe { vmcs.write(VmcsFieldXX::CR0_READ_SHADOW, val) };

    // From Volume 3, Section 26.3.1.1: If CR0.PG and EFER.LME are set then
    // EFER.LMA and the IA-32e mode guest entry control must also be set.
    let efer = vmcs.read(VmcsField64::GUEST_IA32_EFER);
    if !(efer & X86_EFER_LME != 0 && cr0 & X86_CR0_PG != 0) {
        return Ok(());
    }
    // SAFETY: The guest EFER is guest state, and does not affect the host.
    unsafe { vmcs.write(VmcsField64::GUEST_IA32_EFER, efer | X86_EFER_LMA) };
    // SAFETY: `IA32_VMX_ENTRY_CTLS` exists on every CPU that supports VMX, and
    // `IA32_VMX_TRUE_ENTRY_CTLS` exists when `VmxInfo::vmx_controls` is set, which `vmxon_task`
    // verifies before entering VMX operation.
    let (true_msr, old_msr) = unsafe {
        (read_msr(X86_MSR_IA32_VMX_TRUE_ENTRY_CTLS), read_msr(X86_MSR_IA32_VMX_ENTRY_CTLS))
    };
    // SAFETY: Setting the IA-32e mode guest entry control only affects the mode the guest is
    // entered in, not the host.
    unsafe {
        vmcs.set_control(VmcsField32::ENTRY_CTLS, true_msr, old_msr, ENTRY_CTLS_64BIT_MODE, 0)
    }
}

fn register_value(
    vmcs: &AutoVmcs,
    guest_state: &GuestState,
    register_id: u8,
) -> Result<u64, Status> {
    match register_id {
        // From Intel Volume 3, Table 27-3.
        0 => Ok(guest_state.rax),
        1 => Ok(guest_state.rcx),
        2 => Ok(guest_state.rdx),
        3 => Ok(guest_state.rbx),
        4 => Ok(vmcs.read(VmcsFieldXX::GUEST_RSP)),
        5 => Ok(guest_state.rbp),
        6 => Ok(guest_state.rsi),
        7 => Ok(guest_state.rdi),
        8 => Ok(guest_state.r8),
        9 => Ok(guest_state.r9),
        10 => Ok(guest_state.r10),
        11 => Ok(guest_state.r11),
        12 => Ok(guest_state.r12),
        13 => Ok(guest_state.r13),
        14 => Ok(guest_state.r14),
        15 => Ok(guest_state.r15),
        _ => Err(Status::INVALID_ARGS),
    }
}

fn handle_control_register_access(
    exit_info: &ExitInfo,
    vmcs: &mut AutoVmcs,
    vpid: u16,
    guest_state: &GuestState,
    local_apic_state: &LocalApicState,
) -> Result<(), Status> {
    let cr_access_info = CrAccessInfo::new(vmcs.read(VmcsFieldXX::EXIT_QUALIFICATION));
    match cr_access_info.access_type {
        CrAccessType::MOV_TO_CR => {
            // Handle CR0 only.
            if cr_access_info.cr_number != 0 {
                return Err(Status::NOT_SUPPORTED);
            }
            let val = register_value(vmcs, guest_state, cr_access_info.reg)?;
            handle_cr0_write(vmcs, vpid, val, local_apic_state)?;
            next_rip(exit_info.guest_rip, exit_info.exit_instruction_length, vmcs);
            Ok(())
        }
        _ => Err(Status::NOT_SUPPORTED),
    }
}

fn handle_io_instruction(
    exit_info: &ExitInfo,
    vmcs: &mut AutoVmcs,
    guest_state: &mut GuestState,
    traps: &TrapMap,
    packet: &mut zx_port_packet_t,
) -> Result<(), Status> {
    let (guest_rip, instruction_length) = (exit_info.guest_rip, exit_info.exit_instruction_length);
    let io_info = io_info_from_qualification(vmcs.read(VmcsFieldXX::EXIT_QUALIFICATION));
    handle_io_trap(&io_info, &mut guest_state.rax, traps, packet, vmcs, move |vmcs| {
        next_rip(guest_rip, instruction_length, vmcs);
    })
}

fn handle_rdmsr(
    exit_info: &ExitInfo,
    vmcs: &mut AutoVmcs,
    guest_state: &mut GuestState,
    apic_id: u16,
    local_apic_state: &LocalApicState,
) {
    // On execution of rdmsr, ecx specifies the MSR and the result is stored in edx:eax.
    if guest_state.ecx() == X86_MSR_IA32_MISC_ENABLE {
        // From Volume 4, Section 2.1, Table 2-2: For now, only enable fast strings.
        const MISC_ENABLE_FAST_STRINGS: u64 = 1 << 0;
        next_rip(exit_info.guest_rip, exit_info.exit_instruction_length, vmcs);
        // SAFETY: IA32_MISC_ENABLE is an architectural Intel MSR.
        let misc_enable = unsafe { read_msr(X86_MSR_IA32_MISC_ENABLE) };
        guest_state.set_edx_eax(misc_enable & MISC_ENABLE_FAST_STRINGS);
        return;
    }

    match handle_common_rdmsr(guest_state.rcx, apic_id, local_apic_state) {
        CommonRdmsr::Value(val) => {
            next_rip(exit_info.guest_rip, exit_info.exit_instruction_length, vmcs);
            guest_state.set_edx_eax(val);
        }
        CommonRdmsr::Faulted => {}
    }
}

/// # Safety
///
/// The caller must uphold the safety preconditions of [`handle_common_wrmsr`] for
/// `local_apic_state`.
unsafe fn handle_wrmsr(
    exit_info: &ExitInfo,
    vmcs: &mut AutoVmcs,
    guest_state: &GuestState,
    common: &VcpuCommon,
    local_apic_state: &LocalApicState,
    pv_clock: &mut PvClockState,
    packet: &mut zx_port_packet_t,
) -> Result<(), Status> {
    let (guest_rip, instruction_length) = (exit_info.guest_rip, exit_info.exit_instruction_length);
    // On execution of wrmsr, rcx specifies the MSR and edx:eax contains the value to be written.
    // SAFETY: Caller upholds the safety preconditions of `handle_common_wrmsr` for
    // `local_apic_state`.
    unsafe {
        handle_common_wrmsr(
            guest_state.rcx,
            guest_state.edx(),
            guest_state.eax(),
            common.apic_id(),
            local_apic_state,
            pv_clock,
            common.guest().physical_aspace(),
            packet,
            vmcs,
            move |vmcs| next_rip(guest_rip, instruction_length, vmcs),
        )
    }
}

fn default_operand_size(efer: u64, cs_access_rights: u32) -> u8 {
    common_default_operand_size(
        efer,
        (cs_access_rights & GUEST_XX_ACCESS_RIGHTS_L) != 0,
        (cs_access_rights & GUEST_XX_ACCESS_RIGHTS_D) != 0,
    )
}

#[cold]
#[inline(never)]
fn log_unhandled_ept_violation(guest_paddr: zx_gpaddr_t) {
    dprintf!(CRITICAL, "hypervisor: Unhandled EPT violation {:#x}\n", guest_paddr);
}

fn handle_ept_violation(
    exit_info: &ExitInfo,
    vmcs: &mut AutoVmcs,
    gpa: &GuestPhysicalAspace,
    traps: &TrapMap,
    packet: &mut zx_port_packet_t,
) -> Result<(), Status> {
    let (guest_rip, instruction_length) = (exit_info.guest_rip, exit_info.exit_instruction_length);
    let ept_violation_info = EptViolationInfo::new(vmcs.read(VmcsFieldXX::EXIT_QUALIFICATION));
    let guest_paddr = vmcs.read(VmcsField64::GUEST_PHYSICAL_ADDRESS) as zx_gpaddr_t;
    match traps.find_trap(ZX_GUEST_TRAP_BELL, guest_paddr) {
        Ok(trap) => {
            next_rip(guest_rip, instruction_length, vmcs);
            dispatch_mem_trap(
                trap,
                guest_paddr,
                ept_violation_info.read,
                packet,
                vmcs,
                move |vmcs| MemTrapInfo {
                    guest_cr3: vmcs.read(VmcsFieldXX::GUEST_CR3) as zx_gpaddr_t,
                    guest_rip: guest_rip as zx_vaddr_t,
                    instruction_size: instruction_length,
                    default_operand_size: default_operand_size(
                        vmcs.read(VmcsField64::GUEST_IA32_EFER),
                        vmcs.read(VmcsField32::GUEST_CS_ACCESS_RIGHTS),
                    ),
                },
            )
        }
        Err(Status::NOT_FOUND) => {
            handle_gpa_page_fault(guest_paddr, gpa, vmcs, log_unhandled_ept_violation)
        }
        Err(status) => {
            core::hint::cold_path();
            Err(status)
        }
    }
}

/// Emulates a guest `XSETBV` instruction by updating `guest_state.xcr0`.
///
/// Injects `#GP(0)` without advancing RIP if `CPL != 0` or if `xsave_supported()` is true and the
/// guest requests any `XCR0` bit outside `host_xcr0 & GUEST_XCR0_MASK` (matching the bits
/// advertised in `CPUID.(0xD, 0)`). Hardware `XCR0` has already been restored to `host_xcr0`
/// before `vmexit_handler` runs; the next `VmxVcpu::load_extended_registers` call loads
/// `guest_state.xcr0` into hardware right before `vmx_enter`.
fn handle_xsetbv(
    exit_info: &ExitInfo,
    vmcs: &mut AutoVmcs,
    guest_state: &mut GuestState,
    host_xcr0: u64,
    local_apic_state: &LocalApicState,
) -> Result<(), Status> {
    let ecx = guest_state.ecx();
    let val = guest_state.edx_eax();
    if emulate_xsetbv(
        is_cpl0(vmcs),
        vmcs.read(VmcsFieldXX::GUEST_CR4),
        ecx,
        val,
        &mut guest_state.xcr0,
        host_xcr0,
        local_apic_state,
    )? {
        next_rip(exit_info.guest_rip, exit_info.exit_instruction_length, vmcs);
    }
    Ok(())
}

fn handle_pause(exit_info: &ExitInfo, vmcs: &mut AutoVmcs) {
    next_rip(exit_info.guest_rip, exit_info.exit_instruction_length, vmcs);
}

/// Returns whether the guest's current privilege level (CPL) is 0, per `GUEST_SS_ACCESS_RIGHTS`
/// DPL.
fn is_cpl0(vmcs: &AutoVmcs) -> bool {
    let access_rights = vmcs.read(VmcsField32::GUEST_SS_ACCESS_RIGHTS);
    (access_rights & GUEST_XX_ACCESS_RIGHTS_DPL_USER) == 0
}

/// Reads the KVM hypercall type and arguments from `guest_state`.
fn vmcall_info_from_guest_state(guest_state: &GuestState) -> VmCallInfo {
    VmCallInfo::new(
        guest_state.rax,
        guest_state.rbx,
        guest_state.rcx,
        guest_state.rdx,
        guest_state.rsi,
    )
}

fn handle_vmcall(
    exit_info: &ExitInfo,
    vmcs: &mut AutoVmcs,
    guest_state: &mut GuestState,
    gpa: &GuestPhysicalAspace,
) {
    next_rip(exit_info.guest_rip, exit_info.exit_instruction_length, vmcs);
    let info = vmcall_info_from_guest_state(guest_state);
    guest_state.rax = handle_hypercall(is_cpl0(vmcs), &info, gpa, vmcs).0 as u64;
}

/// Handles a VM exit of the guest of `vmcs`.
///
/// When `xsave_supported()` is true, `host_xcr0` should be the host `XCR0` value captured by
/// `load_extended_registers` (used for safe bitmasking in `handle_cpuid` and `handle_xsetbv`).
///
/// # Safety
///
/// - `vmcs` must not have been invalidated (so the VMCS is active and hardware interrupts and
///   preemption are disabled on the current CPU).
/// - CPL must be 0, `RFLAGS.DF == 0`, `DR7.GD` must be clear, and `%gs.base` must point to the
///   calling CPU's `x86_percpu` with `PerCpu`, `current_thread` (in `THREAD_RUNNING` state with
///   rescheduling permitted once the VMCS is invalidated), and the local APIC initialized.
/// - `TimerLock`, `IpiTaskLock`, and `INTERRUPT_MANAGER`'s spinlock must not be held, and no
///   spinlocks, thread lock, or active `ChainLockTransaction` may be held (matching
///   `VcpuCommon::enter_our_thread()`).
/// - Must not be called from `LocalApicState`'s timer callback. `local_apic_state` must be
///   initialized, remain pinned in memory until it is dropped (with `timer.cancel()` called before
///   drop), never be accessed via `&mut` or non-atomic writes while its `timer` is armed or firing,
///   and not have `update_timer`, `set_oneshot`, `set_deadline`, or `cancel` called on `timer`
///   concurrently outside the timer callback (nor `set_oneshot` or `set_deadline` while armed or
///   firing without first calling `cancel()`).
#[inline(never)]
pub(super) unsafe fn vmexit_handler(
    vmcs: &mut AutoVmcs,
    guest_state: &mut GuestState,
    host_xcr0: u64,
    common: &VcpuCommon,
    local_apic_state: &LocalApicState,
    pv_clock: &mut PvClockState,
    packet: &mut zx_port_packet_t,
) -> Result<(), Status> {
    let mut result = Ok(());
    let exit_info = ExitInfo::new(vmcs);
    match exit_info.exit_reason {
        ExitReason::EXTERNAL_INTERRUPT => {
            ktrace_vcpu_exit(VcpuExit::ExternalInterrupt, exit_info.guest_rip);
            guest_stats_inc!(interrupts);
            // SAFETY: `vmcs` has not yet been invalidated (hardware interrupts and preemption
            // remain disabled); caller guarantees CPL 0, `RFLAGS.DF == 0`, `DR7.GD` clear,
            // `%gs.base` pointing to this CPU's initialized `x86_percpu` (`PerCpu`,
            // `current_thread`, and local APIC initialized), and `TimerLock`, `IpiTaskLock`, and
            // `INTERRUPT_MANAGER`'s spinlock not held.
            unsafe { handle_external_interrupt(vmcs) };
        }
        ExitReason::INTERRUPT_WINDOW => {
            ktrace_vcpu_exit(VcpuExit::InterruptWindow, exit_info.guest_rip);
            guest_stats_inc!(interrupt_windows);
            handle_interrupt_window(vmcs);
        }
        ExitReason::CPUID => {
            ktrace_vcpu_exit(VcpuExit::Cpuid, exit_info.guest_rip);
            guest_stats_inc!(cpuid_instructions);
            result = handle_cpuid(&exit_info, vmcs, guest_state, host_xcr0, common.apic_id());
        }
        ExitReason::HLT => {
            ktrace_vcpu_exit(VcpuExit::Hlt, exit_info.guest_rip);
            guest_stats_inc!(hlt_instructions);
            result = handle_hlt(&exit_info, vmcs, local_apic_state);
        }
        ExitReason::CONTROL_REGISTER_ACCESS => {
            ktrace_vcpu_exit(VcpuExit::ControlRegisterAccess, exit_info.guest_rip);
            guest_stats_inc!(control_register_accesses);
            result = handle_control_register_access(
                &exit_info,
                vmcs,
                common.vcpu_id(),
                guest_state,
                local_apic_state,
            );
        }
        ExitReason::IO_INSTRUCTION => {
            ktrace_vcpu_exit(VcpuExit::IoInstruction, exit_info.guest_rip);
            guest_stats_inc!(io_instructions);
            result = handle_io_instruction(
                &exit_info,
                vmcs,
                guest_state,
                common.guest().traps(),
                packet,
            );
        }
        ExitReason::RDMSR => {
            ktrace_vcpu_exit(VcpuExit::Rdmsr, exit_info.guest_rip);
            guest_stats_inc!(rdmsr_instructions);
            handle_rdmsr(&exit_info, vmcs, guest_state, common.apic_id(), local_apic_state);
        }
        ExitReason::WRMSR => {
            ktrace_vcpu_exit(VcpuExit::Wrmsr, exit_info.guest_rip);
            guest_stats_inc!(wrmsr_instructions);
            // SAFETY: Caller upholds `handle_common_wrmsr`'s (`update_timer`'s) `# Safety`
            // contract for `local_apic_state` (initialized and pinned until drop after
            // `timer.cancel()`, no `&mut` or non-atomic writes while armed or firing, not called
            // from `deadline_callback`, and no concurrent timer mutations outside
            // `deadline_callback`).
            result = unsafe {
                handle_wrmsr(
                    &exit_info,
                    vmcs,
                    guest_state,
                    common,
                    local_apic_state,
                    pv_clock,
                    packet,
                )
            };
        }
        ExitReason::ENTRY_FAILURE_GUEST_STATE
        | ExitReason::ENTRY_FAILURE_MSR_LOADING
        | ExitReason::ENTRY_FAILURE_MACHINE_CHECK => {
            core::hint::cold_path();
            ktrace_vcpu_exit(VcpuExit::VmEntryFailure, exit_info.guest_rip);
            result = Err(Status::BAD_STATE);
        }
        ExitReason::EPT_VIOLATION => {
            ktrace_vcpu_exit(VcpuExit::EptViolation, exit_info.guest_rip);
            guest_stats_inc!(ept_violations);
            let guest = common.guest();
            result = handle_ept_violation(
                &exit_info,
                vmcs,
                guest.physical_aspace(),
                guest.traps(),
                packet,
            );
        }
        ExitReason::XSETBV => {
            ktrace_vcpu_exit(VcpuExit::Xsetbv, exit_info.guest_rip);
            guest_stats_inc!(xsetbv_instructions);
            result = handle_xsetbv(&exit_info, vmcs, guest_state, host_xcr0, local_apic_state);
        }
        ExitReason::PAUSE => {
            ktrace_vcpu_exit(VcpuExit::Pause, exit_info.guest_rip);
            guest_stats_inc!(pause_instructions);
            handle_pause(&exit_info, vmcs);
        }
        ExitReason::VMCALL => {
            ktrace_vcpu_exit(VcpuExit::Vmcall, exit_info.guest_rip);
            guest_stats_inc!(vmcall_instructions);
            handle_vmcall(&exit_info, vmcs, guest_state, common.guest().physical_aspace());
        }
        // Currently all exceptions, except NMIs, are delivered directly to guests.
        // NMIs cause VM exits and are handled by the host via the IDT as any other
        // interrupt/exception.
        _ => {
            core::hint::cold_path();
            ktrace_vcpu_exit(VcpuExit::NotSupported, exit_info.guest_rip);
            result = Err(Status::NOT_SUPPORTED);
        }
    }
    match result {
        Ok(()) => {}
        Err(status)
            if status == Status::NEXT
                // `ZX_ERR_INTERNAL_INTR_RETRY` is an alias of `ZX_ERR_INTERRUPTED_RETRY`.
                || status == Status::INTERRUPTED_RETRY
                || status == INTERNAL_INTR_KILLED => {}
        Err(status) => {
            core::hint::cold_path();
            log_vmexit_error(
                guest_state,
                exit_info.exit_reason,
                exit_info.guest_rip,
                exit_info.exit_instruction_length,
                exit_info.entry_failure,
                status,
            );
        }
    }
    result
}

/// Unit tests for the VMX VM exit decoders.
#[cfg(ktest)]
#[unittest::suite(name = "x86_hypervisor_vmexit")]
mod tests {
    use super::{
        CrAccessInfo, CrAccessType, EptViolationInfo, ExitReason,
        VMX_LEAF7_SUBLEAF0_EBX_CLEAR_MASK, VMX_LEAF7_SUBLEAF0_ECX_CLEAR_MASK,
        VMX_LEAF7_SUBLEAF0_EDX_CLEAR_MASK, default_operand_size, exit_reason_name,
        io_info_from_qualification, mask_vmx_cpuid, vmcall_info_from_guest_state,
    };
    use crate::arch_rs::x86::feature::{X86_FEATURE_PKU, X86CpuidLeafNum};
    use crate::arch_rs::x86::hypervisor::common::cpuid::CpuidRegs;
    use crate::arch_rs::x86::hypervisor::common::hypercall::VmCallType;
    use crate::arch_rs::x86::hypervisor::common::xcr::GUEST_XCR0_MASK;
    use crate::arch_rs::x86::hypervisor::vmx::state::GuestState;
    use crate::arch_rs::x86::hypervisor::vmx::vmcs::{
        GUEST_XX_ACCESS_RIGHTS_D, GUEST_XX_ACCESS_RIGHTS_L,
    };
    use crate::arch_rs::x86::registers::{
        X86_EFER_LMA, X86_XSAVE_STATE_BIT_SSE, X86_XSAVE_STATE_BIT_X87,
    };
    use unittest::{expect_eq, expect_false, expect_true};

    /// Verifies decoding EPT violation exit qualifications.
    #[test]
    fn ept_violation_info() {
        let info = EptViolationInfo::new(0b101);
        expect_true!(info.read);
        expect_false!(info.write);
        expect_true!(info.instruction);
        let info = EptViolationInfo::new(0b010);
        expect_false!(info.read);
        expect_true!(info.write);
        expect_false!(info.instruction);
    }

    /// Verifies decoding control register access exit qualifications.
    #[test]
    fn cr_access_info() {
        // MOV to CR4 from RSI (6).
        let info = CrAccessInfo::new(0x604);
        expect_eq!(4, info.cr_number);
        expect_true!(info.access_type == CrAccessType::MOV_TO_CR);
        expect_eq!(6, info.reg);
        let info = CrAccessInfo::new(0x30);
        expect_true!(info.access_type == CrAccessType::LMSW);
    }

    /// Verifies decoding IO instruction exit qualifications.
    #[test]
    fn io_info() {
        // 4-byte IN from port 0x3f8.
        let info = io_info_from_qualification((0x3f8 << 16) | (1 << 3) | 3);
        expect_eq!(4, info.access_size);
        expect_true!(info.input);
        expect_false!(info.string);
        expect_false!(info.repeat);
        expect_eq!(0x3f8, info.port);
        // REP OUTSB to port 0x80.
        let info = io_info_from_qualification((0x80 << 16) | (1 << 5) | (1 << 4));
        expect_eq!(1, info.access_size);
        expect_false!(info.input);
        expect_true!(info.string);
        expect_true!(info.repeat);
        expect_eq!(0x80, info.port);
    }

    /// Verifies reading the VMCALL type and arguments.
    #[test]
    fn vmcall_info() {
        let guest_state =
            GuestState { rax: 9, rcx: 2, rdx: 3, rbx: 1, rsi: 4, ..Default::default() };
        let info = vmcall_info_from_guest_state(&guest_state);
        expect_true!(info.r#type == VmCallType::CLOCK_PAIRING);
        expect_true!(info.arg == [1, 2, 3, 4]);
    }

    /// Verifies the default operand size of the guest.
    #[test]
    fn default_operand_size_values() {
        expect_eq!(4, default_operand_size(X86_EFER_LMA, GUEST_XX_ACCESS_RIGHTS_L));
        expect_eq!(4, default_operand_size(0, GUEST_XX_ACCESS_RIGHTS_D));
        expect_eq!(2, default_operand_size(0, GUEST_XX_ACCESS_RIGHTS_L));
        expect_eq!(2, default_operand_size(X86_EFER_LMA, 0));
    }

    /// Verifies the names of exit reasons.
    #[test]
    fn exit_reason_names() {
        expect_true!(exit_reason_name(ExitReason::CPUID) == "CPUID");
        expect_true!(exit_reason_name(ExitReason::LOADIWKEY) == "LOADIWKEY");
        expect_true!(exit_reason_name(ExitReason(35)) == "UNKNOWN");
    }

    /// Verifies VMX CPUID masking for leaves `0x7` and `0xD`.
    #[test]
    fn vmx_cpuid_masking() {
        // Leaf 0x7 subleaf 0: clamps EAX to 0, clears upper 32 bits, and clears MPX,
        // PKU/OSPKE/CET_SS, AVX512_VP2INTERSECT/AVX512_FP16, CET_IBT, and AMX bits.
        let mut regs =
            CpuidRegs { rax: 0x1_0000_0002, rbx: u64::MAX, rcx: u64::MAX, rdx: u64::MAX };
        mask_vmx_cpuid(
            X86CpuidLeafNum::ExtendedFeatureFlags as u32,
            0,
            GUEST_XCR0_MASK,
            None,
            &mut regs,
        );
        expect_eq!(regs.rax, 0u64);
        expect_eq!(regs.rbx, u64::from(!VMX_LEAF7_SUBLEAF0_EBX_CLEAR_MASK));
        expect_eq!(regs.rbx & (1u64 << 14), 0u64);
        expect_eq!(regs.rcx, u64::from(!VMX_LEAF7_SUBLEAF0_ECX_CLEAR_MASK));
        expect_eq!(regs.rcx & ((1u64 << X86_FEATURE_PKU.bit) | (1u64 << 4) | (1u64 << 7)), 0u64);
        expect_eq!(regs.rdx, u64::from(!VMX_LEAF7_SUBLEAF0_EDX_CLEAR_MASK));
        expect_eq!(
            regs.rdx
                & ((1u64 << 8)
                    | (1u64 << 20)
                    | (1u64 << 22)
                    | (1u64 << 23)
                    | (1u64 << 24)
                    | (1u64 << 25)),
            0u64
        );

        // Leaf 0x7 subleaves > 0: zero all registers.
        for subleaf in [1u32, 2u32] {
            let mut regs_sub = CpuidRegs { rax: 1, rbx: 2, rcx: u64::from(u32::MAX), rdx: 4 };
            mask_vmx_cpuid(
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

        // Leaf 0xD subleaf 0: masks EAX/EDX to `allowed_xcr0 & GUEST_XCR0_MASK` (dropping
        // AVX-512/PKRU/AMX bits > 0x7) and clamps ECX/EBX to `max_xsave_size`, ignoring upper
        // 32 bits.
        let mut regs_xsave0 =
            CpuidRegs { rax: 0x1_0006_02e7, rbx: 0x1_0000_0240, rcx: 11008, rdx: 0x1234 };
        mask_vmx_cpuid(X86CpuidLeafNum::XSave as u32, 0, 0x6_02e7, Some(832), &mut regs_xsave0);
        expect_eq!(regs_xsave0.rax, GUEST_XCR0_MASK);
        expect_eq!(regs_xsave0.rbx, 576u64);
        expect_eq!(regs_xsave0.rcx, 832u64);
        expect_eq!(regs_xsave0.rdx, 0u64);

        let x87_sse = X86_XSAVE_STATE_BIT_X87 | X86_XSAVE_STATE_BIT_SSE;
        let mut regs_xsave0_no_avx = CpuidRegs { rax: 0x2e7, rbx: 832, rcx: 2696, rdx: 0xffff };
        mask_vmx_cpuid(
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

        // Leaf 0xD subleaf 1 is preserved when `allowed != 0`; all subleaves are zeroed when
        // `allowed == 0` (including when only bits outside `GUEST_XCR0_MASK` are set).
        let mut regs_xsave1 = CpuidRegs { rax: 0x5, rbx: 0, rcx: 0, rdx: 0 };
        mask_vmx_cpuid(X86CpuidLeafNum::XSave as u32, 1, x87_sse, None, &mut regs_xsave1);
        expect_eq!(regs_xsave1.rax, 0x5u64);
        for allowed in [0u64, 0x2e0u64] {
            for subleaf in [0u32, 1, 2, 5] {
                let mut regs_zero = CpuidRegs { rax: 0x7, rbx: 576, rcx: 832, rdx: 1 };
                mask_vmx_cpuid(
                    X86CpuidLeafNum::XSave as u32,
                    subleaf,
                    allowed,
                    None,
                    &mut regs_zero,
                );
                expect_eq!(regs_zero.rax, 0u64);
                expect_eq!(regs_zero.rbx, 0u64);
                expect_eq!(regs_zero.rcx, 0u64);
                expect_eq!(regs_zero.rdx, 0u64);
            }
        }

        // Leaf 0xD subleaf 2 (AVX): preserved when enabled, zeroed when absent.
        let mut regs_avx = CpuidRegs { rax: 256, rbx: 576, rcx: 0, rdx: 0 };
        mask_vmx_cpuid(X86CpuidLeafNum::XSave as u32, 2, GUEST_XCR0_MASK, None, &mut regs_avx);
        expect_eq!(regs_avx.rax, 256u64);
        expect_eq!(regs_avx.rbx, 576u64);

        mask_vmx_cpuid(X86CpuidLeafNum::XSave as u32, 2, x87_sse, None, &mut regs_avx);
        expect_eq!(regs_avx.rax, 0u64);
        expect_eq!(regs_avx.rbx, 0u64);

        // Leaf 0xD subleaves >= 3 (MPX, AVX-512, PKRU, AMX, and >= 64): always zeroed.
        for subleaf in [3u32, 4, 5, 6, 7, 9, 17, 18, 64] {
            let mut regs_ext = CpuidRegs { rax: 64, rbx: 1088, rcx: 1, rdx: 2 };
            mask_vmx_cpuid(X86CpuidLeafNum::XSave as u32, subleaf, 0x6_02ff, None, &mut regs_ext);
            expect_eq!(regs_ext.rax, 0u64);
            expect_eq!(regs_ext.rbx, 0u64);
            expect_eq!(regs_ext.rcx, 0u64);
            expect_eq!(regs_ext.rdx, 0u64);
        }

        // Unrelated leaves remain untouched.
        let mut regs_other = CpuidRegs { rax: 0x11, rbx: 0x22, rcx: 0x33, rdx: 0x44 };
        mask_vmx_cpuid(
            X86CpuidLeafNum::ModelFeatures as u32,
            0,
            GUEST_XCR0_MASK,
            None,
            &mut regs_other,
        );
        expect_eq!(regs_other.rax, 0x11u64);
        expect_eq!(regs_other.rbx, 0x22u64);
        expect_eq!(regs_other.rcx, 0x33u64);
        expect_eq!(regs_other.rdx, 0x44u64);
    }
}
