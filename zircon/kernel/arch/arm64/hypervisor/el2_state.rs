// Copyright 2017 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Guest and host EL2 register state structures.
//!
//! Field offsets and bounds are validated at compile time against
//! `<arch/arm64/hypervisor/el2_state.h>`, which `el2.S` and `gic/el2.S` include.

use core::mem::{align_of, offset_of, size_of};
use hypervisor_bindings as bindings;
use pin_init::Zeroable;
use zr::static_assert;

use crate::kernel::bits::bits_shift;

/// Number of 128-bit SIMD&FP `Q` registers in [`FpState`].
const FS_NUM_REGS: usize = 32;
static_assert!(FS_NUM_REGS == bindings::FS_NUM_REGS as usize);

/// Number of general-purpose `X` registers in [`GuestState`].
pub const GS_NUM_REGS: usize = 31;
static_assert!(GS_NUM_REGS == bindings::GS_NUM_REGS as usize);

/// Number of callee-saved host `X` registers (`X18`..`X30`) in [`HostState`].
const HS_NUM_REGS: usize = bindings::HS_NUM_REGS as usize;
/// Maximum active-priority registers per interrupt group in [`IchState`].
const IS_MAX_APRS: usize = bindings::IS_MAX_APRS as usize;
/// Maximum interrupt groups in [`IchState`].
const IS_MAX_APR_GROUPS: usize = bindings::IS_MAX_APR_GROUPS as usize;
/// Maximum GICH list registers in [`IchState`].
pub const IS_MAX_LRS: usize = bindings::IS_MAX_LRS as usize;

/// 8-byte-aligned 32-bit register slot, accessed via 64-bit loads/stores in `el2.S`.
///
/// The upper 4 bytes are trailing struct padding so assembly writes (such as ARMv8.7+
/// `ESR_EL2.ISS2`) need not preserve specific values, and derived `PartialEq`/`Eq`/`Debug`
/// inspect only `.0`.
#[repr(C, align(8))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Zeroable)]
pub struct Algn32(pub u32);

static_assert!(size_of::<Algn32>() == 8);
static_assert!(align_of::<Algn32>() == 8);
static_assert!(offset_of!(Algn32, 0) == 0);

/// Saved floating-point and SIMD register state (`FS_*` offsets in `el2_state.h`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Zeroable)]
pub struct FpState {
    /// 128-bit `Q0`..`Q31` vector registers.
    pub q: [u128; FS_NUM_REGS],
    /// Floating-point Status Register (`FPSR`), 8-byte aligned for `el2.S`.
    pub fpsr: Algn32,
    /// Floating-point Control Register (`FPCR`), 8-byte aligned for `el2.S`.
    pub fpcr: Algn32,
}

static_assert!(size_of::<FpState>() == (bindings::FS_FPCR + 8) as usize);
static_assert!(align_of::<FpState>() == 16);
static_assert!(offset_of!(FpState, q) == bindings::FS_Q0 as usize);
static_assert!(offset_of!(FpState, fpsr) == bindings::FS_FPSR as usize);
static_assert!(offset_of!(FpState, fpcr) == bindings::FS_FPCR as usize);

/// Saved EL0/EL1/EL2 guest system registers (`SS_*` offsets in `el2_state.h`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Zeroable)]
pub struct SystemState {
    /// Stack Pointer (`SP_EL0`).
    pub sp_el0: u64,
    /// EL0 Read/Write Software Thread ID Register (`TPIDR_EL0`).
    pub tpidr_el0: u64,
    /// EL0 Read-Only Software Thread ID Register (`TPIDRRO_EL0`).
    pub tpidrro_el0: u64,

    /// Counter-timer Kernel Control Register (`CNTKCTL_EL1`).
    pub cntkctl_el1: u64,
    /// Context ID Register (`CONTEXTIDR_EL1`).
    pub contextidr_el1: u64,
    /// Architectural Feature Access Control Register (`CPACR_EL1`).
    pub cpacr_el1: u64,
    /// Cache Size Selection Register (`CSSELR_EL1`).
    pub csselr_el1: u64,
    /// Exception Link Register (`ELR_EL1`).
    pub elr_el1: u64,
    /// Exception Syndrome Register (`ESR_EL1`).
    pub esr_el1: u64,
    /// Fault Address Register (`FAR_EL1`).
    pub far_el1: u64,
    /// Auxiliary Fault Status Register 0 (`AFSR0_EL1`).
    pub afsr0_el1: u64,
    /// Auxiliary Fault Status Register 1 (`AFSR1_EL1`).
    pub afsr1_el1: u64,
    /// Memory Attribute Indirection Register (`MAIR_EL1`).
    pub mair_el1: u64,
    /// Monitor Debug System Control Register (`MDSCR_EL1`).
    pub mdscr_el1: u64,
    /// Physical Address Register (`PAR_EL1`).
    pub par_el1: u64,
    /// System Control Register (`SCTLR_EL1`).
    pub sctlr_el1: u64,
    /// Stack Pointer (`SP_EL1`).
    pub sp_el1: u64,
    /// Saved Program Status Register (`SPSR_EL1`).
    pub spsr_el1: u64,
    /// Translation Control Register (`TCR_EL1`).
    pub tcr_el1: u64,
    /// EL1 Software Thread ID Register (`TPIDR_EL1`).
    pub tpidr_el1: u64,
    /// Translation Table Base Register 0 (`TTBR0_EL1`).
    pub ttbr0_el1: u64,
    /// Translation Table Base Register 1 (`TTBR1_EL1`).
    pub ttbr1_el1: u64,
    /// Vector Base Address Register (`VBAR_EL1`).
    pub vbar_el1: u64,
    /// Auxiliary Memory Attribute Indirection Register (`AMAIR_EL1`).
    pub amair_el1: u64,

    /// Guest program counter (`ELR_EL2`).
    pub elr_el2: u64,
    /// Guest processor state (`SPSR_EL2`).
    pub spsr_el2: u64,
}

static_assert!(size_of::<SystemState>() == (bindings::SS_SPSR_EL2 + 8) as usize);
static_assert!(align_of::<SystemState>() == 8);
static_assert!(offset_of!(SystemState, sp_el0) == bindings::SS_SP_EL0 as usize);
static_assert!(offset_of!(SystemState, tpidr_el0) == bindings::SS_TPIDR_EL0 as usize);
static_assert!(offset_of!(SystemState, tpidrro_el0) == bindings::SS_TPIDRRO_EL0 as usize);
static_assert!(offset_of!(SystemState, cntkctl_el1) == bindings::SS_CNTKCTL_EL1 as usize);
static_assert!(offset_of!(SystemState, contextidr_el1) == bindings::SS_CONTEXTIDR_EL1 as usize);
static_assert!(offset_of!(SystemState, cpacr_el1) == bindings::SS_CPACR_EL1 as usize);
static_assert!(offset_of!(SystemState, csselr_el1) == bindings::SS_CSSELR_EL1 as usize);
static_assert!(offset_of!(SystemState, elr_el1) == bindings::SS_ELR_EL1 as usize);
static_assert!(offset_of!(SystemState, esr_el1) == bindings::SS_ESR_EL1 as usize);
static_assert!(offset_of!(SystemState, far_el1) == bindings::SS_FAR_EL1 as usize);
static_assert!(offset_of!(SystemState, afsr0_el1) == bindings::SS_AFSR0_EL1 as usize);
static_assert!(offset_of!(SystemState, afsr1_el1) == bindings::SS_AFSR1_EL1 as usize);
static_assert!(offset_of!(SystemState, mair_el1) == bindings::SS_MAIR_EL1 as usize);
static_assert!(offset_of!(SystemState, mdscr_el1) == bindings::SS_MDSCR_EL1 as usize);
static_assert!(offset_of!(SystemState, par_el1) == bindings::SS_PAR_EL1 as usize);
static_assert!(offset_of!(SystemState, sctlr_el1) == bindings::SS_SCTLR_EL1 as usize);
static_assert!(offset_of!(SystemState, sp_el1) == bindings::SS_SP_EL1 as usize);
static_assert!(offset_of!(SystemState, spsr_el1) == bindings::SS_SPSR_EL1 as usize);
static_assert!(offset_of!(SystemState, tcr_el1) == bindings::SS_TCR_EL1 as usize);
static_assert!(offset_of!(SystemState, tpidr_el1) == bindings::SS_TPIDR_EL1 as usize);
static_assert!(offset_of!(SystemState, ttbr0_el1) == bindings::SS_TTBR0_EL1 as usize);
static_assert!(offset_of!(SystemState, ttbr1_el1) == bindings::SS_TTBR1_EL1 as usize);
static_assert!(offset_of!(SystemState, vbar_el1) == bindings::SS_VBAR_EL1 as usize);
static_assert!(offset_of!(SystemState, amair_el1) == bindings::SS_AMAIR_EL1 as usize);
static_assert!(offset_of!(SystemState, elr_el2) == bindings::SS_ELR_EL2 as usize);
static_assert!(offset_of!(SystemState, spsr_el2) == bindings::SS_SPSR_EL2 as usize);

/// Saved host system registers across guest entry (`HSS_*` offsets in `el2_state.h`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Zeroable)]
pub struct HostSystemState {
    /// Host `TPIDR_EL0`.
    pub tpidr_el0: u64,
    /// Host `TPIDRRO_EL0`.
    pub tpidrro_el0: u64,
    /// Host `CPACR_EL1`.
    pub cpacr_el1: u64,
    /// Host `MDSCR_EL1`.
    pub mdscr_el1: u64,
    /// Host `TPIDR_EL1`.
    pub tpidr_el1: u64,
}

static_assert!(size_of::<HostSystemState>() == (bindings::HSS_TPIDR_EL1 + 8) as usize);
static_assert!(align_of::<HostSystemState>() == 8);
static_assert!(offset_of!(HostSystemState, tpidr_el0) == bindings::HSS_TPIDR_EL0 as usize);
static_assert!(offset_of!(HostSystemState, tpidrro_el0) == bindings::HSS_TPIDRRO_EL0 as usize);
static_assert!(offset_of!(HostSystemState, cpacr_el1) == bindings::HSS_CPACR_EL1 as usize);
static_assert!(offset_of!(HostSystemState, mdscr_el1) == bindings::HSS_MDSCR_EL1 as usize);
static_assert!(offset_of!(HostSystemState, tpidr_el1) == bindings::HSS_TPIDR_EL1 as usize);

/// Saved guest CPU and VM-exit state (`GS_*` offsets in `el2_state.h`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Zeroable)]
pub struct GuestState {
    /// General-purpose registers `X0`..`X30`.
    pub x: [u64; GS_NUM_REGS],
    /// Floating-point and SIMD state.
    pub fp_state: FpState,
    /// System register state.
    pub system_state: SystemState,

    // Exit state.
    /// Counter-timer Virtual Timer Control Register (`CNTV_CTL_EL0`), 8-byte aligned.
    pub cntv_ctl_el0: Algn32,
    /// Counter-timer Virtual Timer CompareValue Register (`CNTV_CVAL_EL0`).
    pub cntv_cval_el0: u64,
    /// Exception Syndrome Register (`ESR_EL2`), 8-byte aligned.
    pub esr_el2: Algn32,
    /// Fault Address Register (`FAR_EL2`).
    pub far_el2: u64,
    /// Hypervisor IPA Fault Address Register (`HPFAR_EL2`).
    pub hpfar_el2: u64,
    /// Virtualization Multiprocessor ID Register (`VMPIDR_EL2`).
    pub vmpidr_el2: u64,
}

static_assert!(size_of::<GuestState>() == (bindings::HS_XREGS as usize - bindings::GS_X0 as usize));
static_assert!(align_of::<GuestState>() == 16);

impl GuestState {
    /// Returns the guest's exception level (`SPSR_EL2.M[3:2]`).
    ///
    /// We only expect guests to be running in EL0 or EL1, though the status bits support up to
    /// EL2.
    #[inline]
    pub(super) fn el(&self) -> u32 {
        bits_shift(self.system_state.spsr_el2, 3, 2) as u32
    }
}

/// Saved host CPU state (`HS_*` offsets in `el2_state.h`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Zeroable)]
pub struct HostState {
    /// We only save `X18`..`X30` from the host, as the host is making an explicit
    /// call into the hypervisor, and therefore is saving the rest of its state.
    pub x: [u64; HS_NUM_REGS],
    /// Host system register state.
    pub system_state: HostSystemState,
}

static_assert!(offset_of!(HostState, x) == 0);
static_assert!(
    offset_of!(HostState, system_state)
        == bindings::HS_SYSTEM_STATE as usize - bindings::HS_XREGS as usize
);
static_assert!(
    size_of::<HostState>()
        == ((bindings::HS_SYSTEM_STATE as usize - bindings::HS_XREGS as usize)
            + size_of::<HostSystemState>())
        .next_multiple_of(align_of::<HostState>())
);
static_assert!(align_of::<HostState>() == 8);

/// Saved virtual interrupt controller register state (`IS_*` offsets in `el2_state.h`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Zeroable)]
pub struct IchState {
    /// Number of active priority registers per group.
    pub num_aprs: u8,
    /// Number of implemented list registers.
    pub num_lrs: u8,
    _pad0: [u8; 6],
    /// Virtual Machine Control Register (`GICH_VMCR` / `ICH_VMCR_EL2`), 8-byte aligned.
    pub vmcr: Algn32,
    /// Maintenance Interrupt Status Register (`GICH_MISR` / `ICH_MISR_EL2`), 8-byte aligned.
    pub misr: Algn32,
    /// Empty List Register Status Register (`GICH_ELRSR` / `ICH_ELRSR_EL2`).
    pub elrsr: u64,
    /// Active Priority Registers (`GICH_APR` / `ICH_AP{0,1}R<n>_EL2`).
    pub apr: [[u64; IS_MAX_APRS]; IS_MAX_APR_GROUPS],
    /// List Registers (`GICH_LR<n>` / `ICH_LR<n>_EL2`).
    pub lr: [u64; IS_MAX_LRS],
}

static_assert!(size_of::<IchState>() == bindings::IS_SIZE as usize);
static_assert!(align_of::<IchState>() == 8);
static_assert!(offset_of!(IchState, num_aprs) == bindings::IS_NUM_APRS as usize);
static_assert!(offset_of!(IchState, num_lrs) == bindings::IS_NUM_LRS as usize);
static_assert!(offset_of!(IchState, vmcr) == bindings::IS_VMCR as usize);
static_assert!(offset_of!(IchState, misr) == bindings::IS_MISR as usize);
static_assert!(offset_of!(IchState, elrsr) == bindings::IS_ELRSR as usize);
static_assert!(offset_of!(IchState, apr) == bindings::IS_AP0R0 as usize);
static_assert!(offset_of!(IchState, lr) == bindings::IS_LR0 as usize);

/// Complete EL2 guest/host/GICH context (`ES_*`/`GS_*`/`HS_*` offsets in `el2_state.h`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Zeroable)]
pub struct El2State {
    /// Whether `el2.S` is resuming an active guest entry sequence.
    pub resume: bool,
    /// Saved guest register state.
    pub guest_state: GuestState,
    /// Saved host register state.
    pub host_state: HostState,
    /// Saved virtual GIC interface state.
    pub ich_state: IchState,
}

// `el2.S` passes these offsets directly as 12-bit unsigned immediates to `add`/`sub` (`0..4096`).
static_assert!((bindings::GS_FP_STATE as usize) < 4096);
static_assert!((bindings::GS_SYSTEM_STATE as usize) < 4096);
static_assert!((bindings::HS_XREGS as usize) < 4096);
static_assert!((bindings::HS_SYSTEM_STATE as usize) < 4096);

static_assert!(size_of::<El2State>() == 1808);
static_assert!(align_of::<El2State>() == 16);
static_assert!(offset_of!(El2State, resume) == bindings::ES_RESUME as usize);
static_assert!(offset_of!(El2State, guest_state.x) == bindings::GS_X0 as usize);
static_assert!(offset_of!(El2State, guest_state.fp_state) == bindings::GS_FP_STATE as usize);
static_assert!(
    offset_of!(El2State, guest_state.fp_state.q)
        == bindings::GS_FP_STATE as usize + bindings::FS_Q0 as usize
);
static_assert!(
    offset_of!(El2State, guest_state.system_state) == bindings::GS_SYSTEM_STATE as usize
);
static_assert!(
    offset_of!(El2State, guest_state.cntv_ctl_el0) == bindings::GS_CNTV_CTL_EL0 as usize
);
static_assert!(
    offset_of!(El2State, guest_state.cntv_cval_el0) == bindings::GS_CNTV_CVAL_EL0 as usize
);
static_assert!(offset_of!(El2State, guest_state.esr_el2) == bindings::GS_ESR_EL2 as usize);
static_assert!(offset_of!(El2State, guest_state.far_el2) == bindings::GS_FAR_EL2 as usize);
static_assert!(offset_of!(El2State, guest_state.hpfar_el2) == bindings::GS_HPFAR_EL2 as usize);
static_assert!(offset_of!(El2State, guest_state.vmpidr_el2) == bindings::GS_VMPIDR_EL2 as usize);
static_assert!(offset_of!(El2State, host_state.x) == bindings::HS_XREGS as usize);
static_assert!(offset_of!(El2State, host_state.system_state) == bindings::HS_SYSTEM_STATE as usize);
