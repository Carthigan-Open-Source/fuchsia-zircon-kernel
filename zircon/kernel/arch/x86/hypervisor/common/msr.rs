// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Backend-agnostic guest `RDMSR` and `WRMSR` emulation.

use core::sync::atomic::Ordering;
use debug::dprintf;
use zx_status::Status;
use zx_types::{zx_paddr_t, zx_port_packet_t};

use super::local_apic::{
    ApicWrmsrAction, LOCAL_APIC_PHYS_BASE, LocalApicState, X2APIC_MSR_BASE, X2APIC_MSR_MAX,
    handle_apic_rdmsr, handle_apic_wrmsr, update_timer,
};
use super::pv::{
    PvClockState, pv_clock_reset_clock, pv_clock_stop_clock, pv_clock_update_boot_time,
};
use super::regs::edx_eax;
use crate::arch_rs::x86::lapic::{
    IA32_APIC_BASE_BSP, LVT_TIMER_MODE_MASK, LVT_TIMER_MODE_TSC_DEADLINE,
};
use crate::arch_rs::x86::pv::{
    KVM_BOOT_TIME, KVM_BOOT_TIME_OLD, KVM_SYSTEM_TIME_MSR, KVM_SYSTEM_TIME_MSR_OLD,
};
use crate::arch_rs::x86::registers::{
    X86_MSR_DRAM_ENERGY_STATUS, X86_MSR_DRAM_POWER_LIMIT, X86_MSR_IA32_APIC_BASE,
    X86_MSR_IA32_BIOS_SIGN_ID, X86_MSR_IA32_CSTAR, X86_MSR_IA32_MCG_CAP, X86_MSR_IA32_MCG_STATUS,
    X86_MSR_IA32_MTRR_DEF_TYPE, X86_MSR_IA32_MTRR_FIX4K_C0000, X86_MSR_IA32_MTRR_FIX4K_F8000,
    X86_MSR_IA32_MTRR_FIX16K_80000, X86_MSR_IA32_MTRR_FIX16K_A0000, X86_MSR_IA32_MTRR_FIX64K_00000,
    X86_MSR_IA32_MTRR_PHYSBASE0, X86_MSR_IA32_MTRR_PHYSMASK9, X86_MSR_IA32_MTRRCAP,
    X86_MSR_IA32_PLATFORM_ID, X86_MSR_IA32_PRED_CMD, X86_MSR_IA32_SPEC_CTRL,
    X86_MSR_IA32_TEMPERATURE_TARGET, X86_MSR_IA32_TSC_DEADLINE, X86_MSR_PKG_ENERGY_STATUS,
    X86_MSR_PLATFORM_ENERGY_COUNTER, X86_MSR_PLATFORM_POWER_LIMIT, X86_MSR_PP0_ENERGY_STATUS,
    X86_MSR_PP0_POWER_LIMIT, X86_MSR_PP1_ENERGY_STATUS, X86_MSR_PP1_POWER_LIMIT, X86_MSR_PPERF,
    X86_MSR_RAPL_POWER_UNIT, X86_MSR_SMI_COUNT,
};
use crate::hypervisor::aspace::GuestPhysicalAspace;
use crate::hypervisor::state_invalidator::Invalidate;
use crate::platform_pc::timer::convert_raw_tsc_timestamp_to_clock_monotonic;
use crate::platform_rs::timer::InstantMono;

/// Result of backend-agnostic `RDMSR` emulation.
pub(in super::super) enum CommonRdmsr {
    /// MSR read succeeded; advance RIP and store the 64-bit value into `EDX:EAX`.
    Value(u64),
    /// x2APIC MSR read succeeded; advance RIP and store the value into `RAX` (leaving `RDX`
    /// unchanged).
    ApicValue(u64),
    /// Unhandled or invalid MSR read injected `#GP(0)`; do not advance RIP.
    Faulted,
}

#[cold]
#[inline(never)]
fn log_unhandled_rdmsr(msr: u64) {
    dprintf!(INFO, "hypervisor: Unhandled guest RDMSR {:#x}\n", msr);
}

#[cold]
#[inline(never)]
fn log_unhandled_wrmsr(msr: u64) {
    dprintf!(INFO, "hypervisor: Unhandled guest WRMSR {:#x}\n", msr);
}

/// Emulates backend-agnostic guest `RDMSR` instructions (APIC base, MTRRs, RAPL, x2APIC, etc.).
///
/// Backends should intercept backend-specific MSRs before calling this helper; any unknown MSR is
/// logged and injected with `#GP(0)` returning [`CommonRdmsr::Faulted`]. `apic_id` is 0-based
/// (`0` for the bootstrap processor).
#[inline]
pub(in super::super) fn handle_common_rdmsr(
    rcx: u64,
    apic_id: u16,
    local_apic_state: &LocalApicState,
) -> CommonRdmsr {
    match rcx as u32 {
        X86_MSR_IA32_APIC_BASE => {
            let mut result = LOCAL_APIC_PHYS_BASE;
            if apic_id == 0 {
                result |= IA32_APIC_BASE_BSP;
            }
            CommonRdmsr::Value(result)
        }
        X86_MSR_DRAM_ENERGY_STATUS
        | X86_MSR_DRAM_POWER_LIMIT
        // From Volume 3, Section 28.2.6.2: The MTRRs have no effect on the memory
        // type used for an access to a guest-physical address.
        | X86_MSR_IA32_MTRRCAP
        | X86_MSR_IA32_MTRR_DEF_TYPE
        | X86_MSR_IA32_MTRR_FIX64K_00000
        | X86_MSR_IA32_MTRR_FIX16K_80000..=X86_MSR_IA32_MTRR_FIX16K_A0000
        | X86_MSR_IA32_MTRR_FIX4K_C0000..=X86_MSR_IA32_MTRR_FIX4K_F8000
        | X86_MSR_IA32_MTRR_PHYSBASE0..=X86_MSR_IA32_MTRR_PHYSMASK9
        // From Volume 3, Section 9.11.4: For now, 0.
        | X86_MSR_IA32_PLATFORM_ID
        // From Volume 3, Section 9.11.7: 0 indicates no microcode update is loaded.
        | X86_MSR_IA32_BIOS_SIGN_ID
        // From Volume 3, Section 15.3.1: 0 indicates that our machine has no
        // checking capabilities.
        | X86_MSR_IA32_MCG_CAP
        | X86_MSR_IA32_MCG_STATUS
        | X86_MSR_IA32_TEMPERATURE_TARGET
        | X86_MSR_PKG_ENERGY_STATUS
        | X86_MSR_PLATFORM_ENERGY_COUNTER
        | X86_MSR_PLATFORM_POWER_LIMIT
        | X86_MSR_PP0_ENERGY_STATUS
        | X86_MSR_PP0_POWER_LIMIT
        | X86_MSR_PP1_ENERGY_STATUS
        | X86_MSR_PP1_POWER_LIMIT
        | X86_MSR_RAPL_POWER_UNIT
        // From Volume 3, Section 14.2: We've configured CPUID to report no MPERF/APERF
        // support, but Linux attempts to read stats anyhow. Just ignore it.
        | X86_MSR_PPERF
        // From Volume 4, Table 2-15: Number of SMI interrupts since boot.
        // We report 0 interrupts.
        | X86_MSR_SMI_COUNT => CommonRdmsr::Value(0),
        X2APIC_MSR_BASE..=X2APIC_MSR_MAX => {
            match handle_apic_rdmsr(rcx, apic_id, local_apic_state) {
                Some(val) => CommonRdmsr::ApicValue(val),
                None => CommonRdmsr::Faulted,
            }
        }
        _ => {
            log_unhandled_rdmsr(rcx);
            local_apic_state.inject_gp_fault();
            CommonRdmsr::Faulted
        }
    }
}

/// Emulates backend-agnostic guest `WRMSR` instructions (APIC base, MTRRs, RAPL, TSC deadline,
/// x2APIC, and KVM PV clock).
///
/// Backends should intercept backend-specific MSRs before calling this helper; any unknown MSR is
/// logged and injected with `#GP(0)` without advancing RIP.
///
/// # Safety
///
/// The caller must uphold the safety preconditions of [`update_timer`] for `local_apic_state`.
#[inline]
#[expect(
    clippy::too_many_arguments,
    reason = "dispatches WRMSR emulation across guest, APIC, PV clock, and backend state"
)]
pub(in super::super) unsafe fn handle_common_wrmsr<S: Invalidate>(
    rcx: u64,
    edx: u32,
    eax: u32,
    apic_id: u16,
    local_apic_state: &LocalApicState,
    pv_clock: &mut PvClockState,
    gpa: &GuestPhysicalAspace,
    packet: &mut zx_port_packet_t,
    state: &mut S,
    advance_rip: impl FnOnce(&mut S),
) -> Result<(), Status> {
    let ecx = rcx as u32;
    let val = edx_eax(edx, eax);
    match ecx {
        X86_MSR_IA32_APIC_BASE => {
            if (val & !IA32_APIC_BASE_BSP) != LOCAL_APIC_PHYS_BASE {
                core::hint::cold_path();
                return Err(Status::INVALID_ARGS);
            }
            advance_rip(state);
            Ok(())
        }
        // See note in handle_common_rdmsr.
        X86_MSR_IA32_MTRRCAP
        | X86_MSR_IA32_MTRR_DEF_TYPE
        | X86_MSR_IA32_MTRR_FIX64K_00000
        | X86_MSR_IA32_MTRR_FIX16K_80000..=X86_MSR_IA32_MTRR_FIX16K_A0000
        | X86_MSR_IA32_MTRR_FIX4K_C0000..=X86_MSR_IA32_MTRR_FIX4K_F8000
        | X86_MSR_IA32_MTRR_PHYSBASE0..=X86_MSR_IA32_MTRR_PHYSMASK9
        | X86_MSR_IA32_BIOS_SIGN_ID
        | X86_MSR_DRAM_POWER_LIMIT
        | X86_MSR_PP0_POWER_LIMIT
        | X86_MSR_PP1_POWER_LIMIT
        | X86_MSR_PLATFORM_POWER_LIMIT
        // We disable the associated CPUID bits, but Linux still writes to these
        // MSRs. Just ignore it.
        | X86_MSR_IA32_SPEC_CTRL
        | X86_MSR_IA32_PRED_CMD
        // From AMD64 Volume 2, Section 6.1.1: CSTAR is unused, but Linux likes to
        // set a null handler, even when not in compatibility mode. Just ignore it.
        | X86_MSR_IA32_CSTAR => {
            advance_rip(state);
            Ok(())
        }
        X86_MSR_IA32_TSC_DEADLINE => {
            if (local_apic_state.lvt_timer.load(Ordering::Relaxed) & LVT_TIMER_MODE_MASK)
                != LVT_TIMER_MODE_TSC_DEADLINE
            {
                core::hint::cold_path();
                return Err(Status::INVALID_ARGS);
            }
            advance_rip(state);
            let tsc_deadline = val as i64;
            let mono_deadline =
                InstantMono(convert_raw_tsc_timestamp_to_clock_monotonic(tsc_deadline));
            // SAFETY: Caller upholds `update_timer`'s `# Safety` contract for `local_apic_state`
            // (initialized and pinned until drop after `timer.cancel()`, no `&mut` or non-atomic
            // writes while armed or firing, not called from `deadline_callback`, and no concurrent
            // timer mutations outside `deadline_callback`).
            unsafe { update_timer(local_apic_state, mono_deadline) };
            Ok(())
        }
        X2APIC_MSR_BASE..=X2APIC_MSR_MAX => {
            // SAFETY: Caller upholds `update_timer`'s `# Safety` contract for `local_apic_state`
            // (initialized and pinned until drop after `timer.cancel()`, no `&mut` or non-atomic
            // writes while armed or firing, not called from `deadline_callback`, and no concurrent
            // timer mutations outside `deadline_callback`).
            let result = unsafe {
                handle_apic_wrmsr(ecx, edx, eax, apic_id, local_apic_state, packet)
            };
            match result {
                Ok(ApicWrmsrAction::AdvanceRip) => {
                    advance_rip(state);
                    Ok(())
                }
                Ok(ApicWrmsrAction::AdvanceRipAndExit) => {
                    advance_rip(state);
                    Err(Status::NEXT)
                }
                Ok(ApicWrmsrAction::Faulted) => Ok(()),
                Err(status) => Err(status),
            }
        }
        KVM_SYSTEM_TIME_MSR_OLD | KVM_SYSTEM_TIME_MSR => {
            let guest_paddr = val as zx_paddr_t;
            advance_rip(state);
            state.invalidate();
            if (guest_paddr & 1) != 0 {
                pv_clock_reset_clock(pv_clock, gpa, guest_paddr & !1)
            } else {
                pv_clock_stop_clock(pv_clock);
                Ok(())
            }
        }
        KVM_BOOT_TIME_OLD | KVM_BOOT_TIME => {
            let guest_paddr = val as zx_paddr_t;
            advance_rip(state);
            state.invalidate();
            pv_clock_update_boot_time(gpa, guest_paddr)
        }
        _ => {
            log_unhandled_wrmsr(rcx);
            local_apic_state.inject_gp_fault();
            Ok(())
        }
    }
}
