// Copyright 2017 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! ARM64 hypervisor VM exit syndrome decoding and exit handling.

use core::marker::PhantomData;
use core::mem::{MaybeUninit, align_of, offset_of, size_of};

use affine::Round;
use debug::{dprintf, ltracef};
use hypervisor_bindings as bindings;
use libarch::arm64::{
    ExceptionClass, ExceptionSyndromeRegister, HypervisorConfigurationRegister, ID_AA64DFR0_EL1,
    ID_AA64ISAR0_EL1, ID_AA64ISAR1_EL1, ID_AA64ISAR2_EL1, ID_AA64MMFR0_EL1, ID_AA64MMFR1_EL1,
    ID_AA64MMFR2_EL1, ID_AA64PFR0_EL1, ID_AA64PFR1_EL1, IdAa64IsaR1Gpa, IdAa64IsaR1Gpi,
    IdAa64IsaR1Pauth, IdAa64IsaR2Apa3, IdAa64IsaR2Gpa3, IdAa64IsaR2PacFrac, IdAa64Pfr0Amu,
    IdAa64Pfr0Csv2, IdAa64Pfr0Mpam, IdAa64Pfr0Sve, IdAa64Pfr1El1Csv2Frac, IdAa64Pfr1El1Gcs,
    IdAa64Pfr1El1Mte, IdAa64Pfr1El1MteFrac, IdAa64Pfr1El1Mtex, IdAa64Pfr1El1Sme, IdAa64Pfr1El1The,
    SystemControlRegisterEl1,
};
use zerocopy::{Immutable, IntoBytes};
use zr::static_assert;
use zx_status::Status;
use zx_types::{
    ZX_GUEST_TRAP_BELL, ZX_GUEST_TRAP_MEM, zx_gpaddr_t, zx_packet_guest_bell_t,
    zx_packet_guest_mem_t, zx_packet_guest_vcpu_interrupt_t, zx_packet_guest_vcpu_startup_t,
    zx_packet_guest_vcpu_t, zx_packet_guest_vcpu_type_t, zx_packet_type_t, zx_port_packet_t,
};

use crate::arch_rs::arm64::cache::invalidate_global_instruction_cache;
use crate::arch_rs::arm64::mp::arch_curr_cpu_num;
use crate::hypervisor::aspace::GuestPhysicalAspace;
use crate::hypervisor::interrupt_tracker::InterruptTracker;
use crate::hypervisor::ktrace::{VcpuExit, ktrace_vcpu_exit};
use crate::hypervisor::trap_map::TrapMap;
use crate::kernel::bits::{bit_set, bit_shift, bits, bits_shift};
use crate::kernel::thread::{ZX_ERR_INTERNAL_INTR_KILLED, ZX_ERR_INTERNAL_INTR_RETRY};
use crate::platform_rs::timer::{
    InstantMono, InstantMonoTicks, timer_current_mono_ticks, timer_get_mono_ticks_offset,
    timer_get_ticks_to_time_ratio,
};
use crate::psci::{
    PSCI_NOT_SUPPORTED, PSCI_SUCCESS, PSCI64_CPU_OFF, PSCI64_CPU_ON, PSCI64_PSCI_VERSION,
    PSCI64_SYSTEM_OFF, PSCI64_SYSTEM_RESET,
};

const LOCAL_TRACE: u32 = 0;

/// Number of 128-bit SIMD&FP registers in [`FpState`] (`FS_NUM_REGS` in `el2_state.h`).
const FS_NUM_REGS: usize = 32;
static_assert!(FS_NUM_REGS == bindings::FS_NUM_REGS as usize);

/// Number of saved general-purpose registers `x0..x30` in [`GuestState`] (`GS_NUM_REGS`).
const GS_NUM_REGS: usize = 31;
static_assert!(GS_NUM_REGS == bindings::GS_NUM_REGS as usize);

/// Number of GICH interrupt vectors tracked (`kNumInterrupts` in `<arch/hypervisor.h>`).
const NUM_INTERRUPTS: usize = bindings::kNumInterrupts as usize;
const TIMER_VECTOR: u32 = bindings::kTimerVector;
static_assert!((TIMER_VECTOR as usize) < NUM_INTERRUPTS);

/// 128-bit SIMD&FP register (`__uint128_t` in `FpState`), represented as an aligned `[u64; 2]`
/// pair so [`GuestState`] is FFI-safe in `extern "C"` signatures.
#[repr(C, align(16))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FpReg(pub [u64; 2]);

static_assert!(size_of::<FpReg>() == 16);
static_assert!(align_of::<FpReg>() == 16);

/// 8-byte-aligned 32-bit register slot (`algn32_t` in `el2_state.h`), accessed via 64-bit
/// loads/stores in `el2.S`.
///
/// `_pad` is `MaybeUninit<u32>` so C++ callers (whose `algn32_t` has 4 bytes of implicit padding)
/// need not initialize the upper 32 bits, and `PartialEq`/`Eq`/`Debug` ignore upper bits (such as
/// ARMv8.7+ `ESR_EL2.ISS2` written by `el2.S`'s 64-bit `str`). Rust constructors zero `_pad` so
/// writes do not leave uninitialized data in hardware RES0 bits `[63:32]`.
#[repr(C, align(8))]
#[derive(Clone, Copy)]
pub struct Algn32 {
    pub value: u32,
    _pad: MaybeUninit<u32>,
}

impl Algn32 {
    /// Creates an 8-byte-aligned 32-bit register slot with explicit zeroed upper padding.
    #[cfg(ktest)]
    #[inline]
    const fn new(value: u32) -> Self {
        Self { value, _pad: MaybeUninit::new(0) }
    }
}

impl Default for Algn32 {
    #[inline]
    fn default() -> Self {
        Self { value: 0, _pad: MaybeUninit::new(0) }
    }
}

impl PartialEq for Algn32 {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.value == other.value
    }
}

impl Eq for Algn32 {}

impl core::fmt::Debug for Algn32 {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Algn32").field("value", &self.value).finish()
    }
}

static_assert!(size_of::<Algn32>() == 8);
static_assert!(align_of::<Algn32>() == 8);
static_assert!(offset_of!(Algn32, value) == 0);

/// Saved SIMD&FP register state (`struct FpState` in `el2_state.h`).
#[repr(C)]
#[derive(Debug)]
pub struct FpState {
    pub q: [FpReg; FS_NUM_REGS],
    pub fpsr: Algn32,
    pub fpcr: Algn32,
}

static_assert!(size_of::<FpState>() == size_of::<bindings::FpState>());
static_assert!(align_of::<FpState>() == align_of::<bindings::FpState>());
static_assert!(offset_of!(FpState, q) == offset_of!(bindings::FpState, q));
static_assert!(offset_of!(FpState, fpsr) == offset_of!(bindings::FpState, fpsr));
// Note: `bindgen` lowers `typedef uint32_t __ALIGNED(8) algn32_t` to `type algn32_t = u32`,
// omitting the 4-byte alignment padding between `fpsr` and `fpcr` in `bindings::FpState`;
// `el2_state.h` statically asserts `offsetof(FpState, fpcr) == FS_FPCR` (`520`).
static_assert!(offset_of!(FpState, q) == bindings::FS_Q0 as usize);
static_assert!(offset_of!(FpState, fpsr) == bindings::FS_FPSR as usize);
static_assert!(offset_of!(FpState, fpcr) == bindings::FS_FPCR as usize);

/// Saved guest EL0/EL1/EL2 system registers (`struct SystemState` in `el2_state.h`).
#[repr(C)]
#[derive(Debug)]
pub struct SystemState {
    pub sp_el0: u64,
    pub tpidr_el0: u64,
    pub tpidrro_el0: u64,

    pub cntkctl_el1: u64,
    pub contextidr_el1: u64,
    pub cpacr_el1: u64,
    pub csselr_el1: u64,
    pub elr_el1: u64,
    pub esr_el1: u64,
    pub far_el1: u64,
    pub afsr0_el1: u64,
    pub afsr1_el1: u64,
    pub mair_el1: u64,
    pub mdscr_el1: u64,
    pub par_el1: u64,
    pub sctlr_el1: u64,
    pub sp_el1: u64,
    pub spsr_el1: u64,
    pub tcr_el1: u64,
    pub tpidr_el1: u64,
    pub ttbr0_el1: u64,
    pub ttbr1_el1: u64,
    pub vbar_el1: u64,
    pub amair_el1: u64,

    pub elr_el2: u64,
    pub spsr_el2: u64,
}

static_assert!(size_of::<SystemState>() == size_of::<bindings::SystemState>());
static_assert!(align_of::<SystemState>() == align_of::<bindings::SystemState>());
static_assert!(offset_of!(SystemState, sp_el0) == offset_of!(bindings::SystemState, sp_el0));
static_assert!(offset_of!(SystemState, tpidr_el0) == offset_of!(bindings::SystemState, tpidr_el0));
static_assert!(
    offset_of!(SystemState, tpidrro_el0) == offset_of!(bindings::SystemState, tpidrro_el0)
);
static_assert!(
    offset_of!(SystemState, cntkctl_el1) == offset_of!(bindings::SystemState, cntkctl_el1)
);
static_assert!(
    offset_of!(SystemState, contextidr_el1) == offset_of!(bindings::SystemState, contextidr_el1)
);
static_assert!(offset_of!(SystemState, cpacr_el1) == offset_of!(bindings::SystemState, cpacr_el1));
static_assert!(
    offset_of!(SystemState, csselr_el1) == offset_of!(bindings::SystemState, csselr_el1)
);
static_assert!(offset_of!(SystemState, elr_el1) == offset_of!(bindings::SystemState, elr_el1));
static_assert!(offset_of!(SystemState, esr_el1) == offset_of!(bindings::SystemState, esr_el1));
static_assert!(offset_of!(SystemState, far_el1) == offset_of!(bindings::SystemState, far_el1));
static_assert!(offset_of!(SystemState, afsr0_el1) == offset_of!(bindings::SystemState, afsr0_el1));
static_assert!(offset_of!(SystemState, afsr1_el1) == offset_of!(bindings::SystemState, afsr1_el1));
static_assert!(offset_of!(SystemState, mair_el1) == offset_of!(bindings::SystemState, mair_el1));
static_assert!(offset_of!(SystemState, mdscr_el1) == offset_of!(bindings::SystemState, mdscr_el1));
static_assert!(offset_of!(SystemState, par_el1) == offset_of!(bindings::SystemState, par_el1));
static_assert!(offset_of!(SystemState, sctlr_el1) == offset_of!(bindings::SystemState, sctlr_el1));
static_assert!(offset_of!(SystemState, sp_el1) == offset_of!(bindings::SystemState, sp_el1));
static_assert!(offset_of!(SystemState, spsr_el1) == offset_of!(bindings::SystemState, spsr_el1));
static_assert!(offset_of!(SystemState, tcr_el1) == offset_of!(bindings::SystemState, tcr_el1));
static_assert!(offset_of!(SystemState, tpidr_el1) == offset_of!(bindings::SystemState, tpidr_el1));
static_assert!(offset_of!(SystemState, ttbr0_el1) == offset_of!(bindings::SystemState, ttbr0_el1));
static_assert!(offset_of!(SystemState, ttbr1_el1) == offset_of!(bindings::SystemState, ttbr1_el1));
static_assert!(offset_of!(SystemState, vbar_el1) == offset_of!(bindings::SystemState, vbar_el1));
static_assert!(offset_of!(SystemState, amair_el1) == offset_of!(bindings::SystemState, amair_el1));
static_assert!(offset_of!(SystemState, elr_el2) == offset_of!(bindings::SystemState, elr_el2));
static_assert!(offset_of!(SystemState, spsr_el2) == offset_of!(bindings::SystemState, spsr_el2));

/// Saved guest execution and VM-exit state (`struct GuestState` in `el2_state.h`).
#[repr(C)]
#[derive(Debug)]
pub struct GuestState {
    pub x: [u64; GS_NUM_REGS],
    pub fp_state: FpState,
    pub system_state: SystemState,

    // Exit state.
    pub cntv_ctl_el0: Algn32,
    pub cntv_cval_el0: u64,
    pub esr_el2: Algn32,
    pub far_el2: u64,
    pub hpfar_el2: u64,
    pub vmpidr_el2: u64,
}

static_assert!(size_of::<GuestState>() == size_of::<bindings::GuestState>());
static_assert!(align_of::<GuestState>() == align_of::<bindings::GuestState>());
static_assert!(offset_of!(GuestState, x) == offset_of!(bindings::GuestState, x));
static_assert!(offset_of!(GuestState, fp_state) == offset_of!(bindings::GuestState, fp_state));
static_assert!(
    offset_of!(GuestState, system_state) == offset_of!(bindings::GuestState, system_state)
);
static_assert!(
    offset_of!(GuestState, cntv_ctl_el0) == offset_of!(bindings::GuestState, cntv_ctl_el0)
);
static_assert!(
    offset_of!(GuestState, cntv_cval_el0) == offset_of!(bindings::GuestState, cntv_cval_el0)
);
static_assert!(offset_of!(GuestState, esr_el2) == offset_of!(bindings::GuestState, esr_el2));
static_assert!(offset_of!(GuestState, far_el2) == offset_of!(bindings::GuestState, far_el2));
static_assert!(offset_of!(GuestState, hpfar_el2) == offset_of!(bindings::GuestState, hpfar_el2));
static_assert!(offset_of!(GuestState, vmpidr_el2) == offset_of!(bindings::GuestState, vmpidr_el2));

impl GuestState {
    /// Returns the guest's exception level (`SPSR_EL2.M[3:2]`).
    ///
    /// We only expect guests to be running in EL0 or EL1, though the status bits support up to
    /// EL2.
    #[inline]
    fn el(&self) -> u32 {
        bits_shift(self.system_state.spsr_el2, 3, 2) as u32
    }
}

// TODO(https://fxbug.dev/572853263): Remove this FFI declaration and shim once `GichState` and
// `vcpu.cc` are ported to Rust.
unsafe extern "C" {
    /// Returns whether any GICH list register bit is set in `gich_state->lr_tracker_`.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `gich_state` is non-null, 8-byte aligned, and points to a live,
    /// initialized, pinned C++ `GichState` whose `lr_tracker_` bitmap is not concurrently mutated
    /// for the duration of this call.
    fn cpp_gich_state_is_using_list_register(gich_state: *const bindings::GichState) -> bool;
}

const LR_TRACKER_SIZE: usize =
    size_of::<bindings::GichState>() - offset_of!(bindings::GichState, lr_tracker_);

#[repr(C, align(8))]
struct LrTrackerStorage([u8; LR_TRACKER_SIZE]);

/// Stores the state of the GICH across VM exits (`class GichState` in `<arch/hypervisor.h>`).
///
/// Exposes `interrupt_tracker` directly as [`InterruptTracker`] (`!Unpin`) while keeping
/// `lr_tracker` opaque (`zr::Opaque`, `!Sync + !Freeze`) and marking `GichState` `!Send` via
/// `_not_send: PhantomData<*mut ()>` while `vcpu.cc` remains in C++; `Vcpu::Kick` and
/// `Vcpu::Interrupt` may concurrently mutate `GichState::interrupt_tracker_` across threads while
/// `Vcpu::Enter` blocks in [`Self::wait`].
///
/// # Invariants
///
/// Every `&GichState` must point to a non-null, live, initialized, 8-byte-aligned, pinned C++
/// `GichState` instance covering `size_of::<GichState>()` bytes, with no concurrent
/// `&mut GichState`, move, or destruction for the duration of the borrow.
// TODO(https://fxbug.dev/572853263): Remove the opaque `lr_tracker` field and C++ FFI shim once
// `GichState` and `vcpu.cc` are ported to Rust.
#[repr(C)]
pub struct GichState {
    /// Tracks pending interrupts.
    interrupt_tracker: InterruptTracker<NUM_INTERRUPTS>,
    /// Tracks interrupts in list registers.
    // Safety invariant: `lr_tracker` is owned and mutated only by C++ `GichState` methods in
    // `<arch/hypervisor.h>` / `vcpu.cc` while `vcpu.cc` remains in C++.
    lr_tracker: zr::Opaque<LrTrackerStorage>,
    _not_send: PhantomData<*mut ()>,
}

static_assert!(size_of::<GichState>() == size_of::<bindings::GichState>());
static_assert!(align_of::<GichState>() == align_of::<bindings::GichState>());
static_assert!(align_of::<GichState>() >= 8);
static_assert!(
    offset_of!(GichState, interrupt_tracker) == offset_of!(bindings::GichState, interrupt_tracker_)
);
static_assert!(
    offset_of!(bindings::GichState, lr_tracker_) == size_of::<InterruptTracker<NUM_INTERRUPTS>>()
);
static_assert!(offset_of!(GichState, lr_tracker) == offset_of!(bindings::GichState, lr_tracker_));

impl GichState {
    /// Returns `true` if any interrupt is currently tracked as active/pending in a GICH list
    /// register.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `self`'s `lr_tracker_` bitmap is not concurrently mutated for
    /// the duration of this call.
    #[inline]
    unsafe fn is_using_list_register(&self) -> bool {
        // SAFETY: By `GichState`'s type invariant, `core::ptr::from_ref(self).cast()` points to a
        // non-null, live, initialized, 8-byte-aligned, pinned C++ `GichState` covering the full
        // C++ object, and the caller guarantees `lr_tracker_` is not concurrently mutated for the
        // duration of this call.
        unsafe { cpp_gich_state_is_using_list_register(core::ptr::from_ref(self).cast()) }
    }

    /// Blocks until an interrupt is signaled on this VCPU or `deadline` expires.
    #[inline]
    fn wait(&self, deadline: InstantMono) -> Result<(), Status> {
        self.interrupt_tracker.wait(deadline, None)
    }

    /// Marks compile-time validated interrupt `VECTOR` as pending in the VCPU's interrupt tracker.
    #[inline]
    fn track_const<const VECTOR: u32>(&self) {
        self.interrupt_tracker.track_const::<VECTOR>();
    }
}

const PSCI_MAJOR_VERSION: u32 = 0;
const PSCI_MINOR_VERSION: u32 = 2;
const SMC_PSCI: u16 = 0;

const HCR_EL2_TVM: u64 = HypervisorConfigurationRegister::TVM_MASK;
const HCR_EL2_DC: u64 = HypervisorConfigurationRegister::DC_MASK;

fn exception_class_name(exception_class: Option<ExceptionClass>) -> &'static str {
    match exception_class {
        Some(ExceptionClass::Wf) => "WFI_WFE_INSTRUCTION",
        Some(ExceptionClass::Smc64) => "SMC_INSTRUCTION",
        Some(ExceptionClass::Msr) => "SYSTEM_INSTRUCTION",
        Some(ExceptionClass::InstructionAbortLowerEl) => "INSTRUCTION_ABORT",
        Some(ExceptionClass::DataAbortLowerEl) => "DATA_ABORT",
        Some(ExceptionClass::Serror) => "SERROR_INTERRUPT",
        _ => "UNKNOWN",
    }
}

/// Wait instruction that caused a VM exit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WaitInstruction {
    is_wfe: bool,
}

impl WaitInstruction {
    #[inline]
    fn new(iss: u32) -> Self {
        Self { is_wfe: bit_set(u64::from(iss), 0) }
    }
}

/// SMC instruction that caused a VM exit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SmcInstruction {
    imm: u16,
}

impl SmcInstruction {
    #[inline]
    fn new(iss: u32) -> Self {
        Self { imm: bits(u64::from(iss), 15, 0) as u16 }
    }
}

/// System register associated with a system instruction (`Op0/Op2/Op1/CRn/CRm`).
///
/// Represented as a `#[repr(transparent)]` `u16` wrapper because trapped `MSR`/`MRS`/`SYS`
/// instructions may encode arbitrary 16-bit register identifiers.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SystemRegister(u16);

impl SystemRegister {
    const AFSR0_EL1: Self = Self((0b11000000 << 8) | 0b01010001);
    const AFSR1_EL1: Self = Self((0b11001000 << 8) | 0b01010001);
    const ESR_EL1: Self = Self((0b11000000 << 8) | 0b01010010);
    const FAR_EL1: Self = Self((0b11000000 << 8) | 0b01100000);
    const MAIR_EL1: Self = Self((0b11000000 << 8) | 0b10100010);
    const AMAIR_EL1: Self = Self((0b11000000 << 8) | 0b10100011);
    const SCTLR_EL1: Self = Self((0b11000000 << 8) | 0b00010000);
    const TCR_EL1: Self = Self((0b11010000 << 8) | 0b00100000);
    const TTBR0_EL1: Self = Self((0b11000000 << 8) | 0b00100000);
    const TTBR1_EL1: Self = Self((0b11001000 << 8) | 0b00100000);
    const CONTEXTIDR_EL1: Self = Self((0b11001000 << 8) | 0b11010000);

    // Debug Registers, trapped by MDCR_EL2.TDOSA = 1
    const OSLAR_EL1: Self = Self((0b10100000 << 8) | 0b00010000);
    const OSLSR_EL1: Self = Self((0b10100000 << 8) | 0b00010001);
    const OSDLR_EL1: Self = Self((0b10100000 << 8) | 0b00010011);
    const DBGPRCR_EL1: Self = Self((0b10100000 << 8) | 0b00010100);

    // Interrupt Controller System Registers. See GIC v3/v4 Architecture Spec Section 8.2.
    const ICC_SGI1R_EL1: Self = Self((0b11101000 << 8) | 0b11001011);

    // Data cache operations by set/way.
    const DC_ISW: Self = Self((0b01010000 << 8) | 0b01110110);
    const DC_CISW: Self = Self((0b01010000 << 8) | 0b01111110);
    const DC_CSW: Self = Self((0b01010000 << 8) | 0b01111010);

    // Feature ID Registers, trapped by HCR_EL2.TID3 = 1
    const ID_AA64PFR0_EL1: Self = Self((0b11000000 << 8) | 0b00000100);
    const ID_AA64PFR1_EL1: Self = Self((0b11001000 << 8) | 0b00000100);
    const ID_AA64DFR0_EL1: Self = Self((0b11000000 << 8) | 0b00000101);
    const ID_AA64ISAR0_EL1: Self = Self((0b11000000 << 8) | 0b00000110);
    const ID_AA64ISAR1_EL1: Self = Self((0b11001000 << 8) | 0b00000110);
    const ID_AA64ISAR2_EL1: Self = Self((0b11010000 << 8) | 0b00000110);
    const ID_AA64MMFR0_EL1: Self = Self((0b11000000 << 8) | 0b00000111);
    const ID_AA64MMFR1_EL1: Self = Self((0b11001000 << 8) | 0b00000111);
    const ID_AA64MMFR2_EL1: Self = Self((0b11010000 << 8) | 0b00000111);
}

/// System instruction that caused a VM exit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SystemInstruction {
    sysreg: SystemRegister,
    xt: u8,
    read: bool,
}

impl SystemInstruction {
    #[inline]
    fn new(iss: u32) -> Self {
        let iss = u64::from(iss);
        Self {
            sysreg: SystemRegister(((bits(iss, 21, 10) >> 6) | bits_shift(iss, 4, 1)) as u16),
            xt: bits_shift(iss, 9, 5) as u8,
            read: bit_set(iss, 0),
        }
    }
}

/// Decoded `ICC_SGI1R_EL1` software-generated interrupt value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SgiRegister {
    target_list: u16,
    int_id: u8,
    all_but_local: bool,
}

impl SgiRegister {
    /// Mask of `Aff3` (`[55:48]`), `RS` (`[47:44]`), `Aff2` (`[39:32]`), and `Aff1` (`[23:16]`),
    /// which must all be zero.
    const UNSUPPORTED_MASK: u64 = (0xff << 48) | (0xf << 44) | (0xff << 32) | (0xff << 16);

    #[inline]
    fn new(sgir: u64) -> Self {
        Self {
            // TODO(https://fxbug.dev/572853263): Evaluate preserving all 16 bits of `TargetList`
            // once `kMaxGuestVcpus` exceeds 8; masking to 8 bits matches the 8-VCPU limit.
            target_list: u16::from(bits_shift(sgir, 15, 0) as u8),
            int_id: bits_shift(sgir, 27, 24) as u8,
            all_but_local: bit_set(sgir, 40),
        }
    }
}

/// Data abort that caused a VM exit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DataAbort {
    valid: bool,
    access_size: u8,
    sign_extend: bool,
    xt: u8,
    read: bool,
}

impl DataAbort {
    #[inline]
    fn new(iss: u32) -> Self {
        let iss = u64::from(iss);
        Self {
            valid: bit_set(iss, 24),
            access_size: 1u8 << bits_shift(iss, 23, 22),
            sign_extend: bit_set(iss, 21),
            xt: bits_shift(iss, 20, 16) as u8,
            read: !bit_set(iss, 6),
        }
    }
}

/// Asynchronous error type in an `SError` syndrome (`ISS.AET`, bits [12:10]).
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SErrorErrorType(u8);

impl SErrorErrorType {
    const UNCONTAINABLE: Self = Self(0b000);
    const UNRECOVERABLE_STATE: Self = Self(0b001);
    const RESTARTABLE_STATE: Self = Self(0b010);
    const RECOVERABLE_STATE: Self = Self(0b011);
    const CORRECTED: Self = Self(0b110);
}

/// Data fault status code in an `SError` syndrome (`ISS.DFSC`, bits [5:0]).
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SErrorDataFaultStatusCode(u8);

impl SErrorDataFaultStatusCode {
    const UNCATEGORIZED: Self = Self(0b000000);
    const ASYNC_SERROR: Self = Self(0b010001);
}

/// `SError` interrupt that caused a VM exit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SError {
    iss: u32,
}

impl SError {
    #[inline]
    fn new(iss: u32) -> Self {
        Self { iss }
    }

    /// Implementation defined syndrome (`ISS[24]`).
    #[inline]
    fn ids(self) -> u32 {
        bit_shift(u64::from(self.iss), 24) as u32
    }

    // Bits [23:14] reserved.

    /// Implicit error synchronization event (`ISS[13]`).
    #[inline]
    fn iesb(self) -> u32 {
        bit_shift(u64::from(self.iss), 13) as u32
    }

    /// Asynchronous error type (`ISS[12:10]`).
    #[inline]
    fn aet(self) -> SErrorErrorType {
        SErrorErrorType(bits_shift(u64::from(self.iss), 12, 10) as u8)
    }

    /// External abort type (`ISS[9]`).
    #[inline]
    fn ea(self) -> u32 {
        bit_shift(u64::from(self.iss), 9) as u32
    }

    // Bits [8:6] reserved.

    /// Data fault status code (`ISS[5:0]`).
    #[inline]
    fn dfsc(self) -> SErrorDataFaultStatusCode {
        SErrorDataFaultStatusCode(bits_shift(u64::from(self.iss), 5, 0) as u8)
    }
}

struct TimerControl;

impl TimerControl {
    const ENABLE: u32 = 1 << 0;
    const IMASK: u32 = 1 << 1;
    #[expect(dead_code, reason = "architectural CNTV_CTL_EL0.ISTATUS register bit definition")]
    const ISTATUS: u32 = 1 << 2;
}

/// Increments the named per-CPU `gstats.arch` counter.
///
/// `Ordering::Relaxed` is sufficient for independent per-CPU telemetry counters that do not
/// synchronize access to any other memory; preemption need not be disabled (a rare migration only
/// credits the new CPU's counter without losing increments).
macro_rules! guest_stats_inc {
    ($field:ident) => {
        $crate::kernel::percpu::PerCpu::get_current()
            .gstats
            .arch
            .$field
            .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    };
}

// Prove `zx_port_packet_t` has no implicit padding bytes so `MaybeUninit::write` initializes all
// 48 bytes without leaking uninitialized stack or prior-packet bytes.
static_assert!(size_of::<zx_port_packet_t>() == 48);
static_assert!(
    size_of::<zx_port_packet_t>()
        == size_of::<u64>()
            + size_of::<zx_packet_type_t>()
            + size_of::<i32>()
            + size_of::<[u8; 32]>()
);

/// Zero-padded overlay for `zx_packet_guest_vcpu_t` (`ZX_PKT_GUEST_VCPU_STARTUP`) in
/// `zx_port_packet_t::union`.
#[repr(C)]
#[derive(IntoBytes, Immutable)]
struct PacketGuestVcpuStartup {
    r#type: u32,
    _pad0: u32,
    target: u64,
    entry: zx_gpaddr_t,
    context: u64,
}
static_assert!(size_of::<PacketGuestVcpuStartup>() == 32);
static_assert!(
    offset_of!(PacketGuestVcpuStartup, r#type) == offset_of!(zx_packet_guest_vcpu_t, r#type)
);
static_assert!(
    offset_of!(PacketGuestVcpuStartup, target)
        == offset_of!(zx_packet_guest_vcpu_t, union)
            + offset_of!(zx_packet_guest_vcpu_startup_t, target)
);
static_assert!(
    offset_of!(PacketGuestVcpuStartup, entry)
        == offset_of!(zx_packet_guest_vcpu_t, union)
            + offset_of!(zx_packet_guest_vcpu_startup_t, entry)
);
static_assert!(
    offset_of!(PacketGuestVcpuStartup, context)
        == offset_of!(zx_packet_guest_vcpu_t, union)
            + offset_of!(zx_packet_guest_vcpu_startup_t, context)
);

/// Zero-padded overlay for `zx_packet_guest_vcpu_t` (`ZX_PKT_GUEST_VCPU_INTERRUPT`) in
/// `zx_port_packet_t::union`.
#[repr(C)]
#[derive(IntoBytes, Immutable)]
struct PacketGuestVcpuInterrupt {
    r#type: u32,
    _pad0: u32,
    mask: u64,
    vector: u8,
    _pad1: [u8; 15],
}
static_assert!(size_of::<PacketGuestVcpuInterrupt>() == 32);
static_assert!(
    offset_of!(PacketGuestVcpuInterrupt, r#type) == offset_of!(zx_packet_guest_vcpu_t, r#type)
);
static_assert!(
    offset_of!(PacketGuestVcpuInterrupt, mask)
        == offset_of!(zx_packet_guest_vcpu_t, union)
            + offset_of!(zx_packet_guest_vcpu_interrupt_t, mask)
);
static_assert!(
    offset_of!(PacketGuestVcpuInterrupt, vector)
        == offset_of!(zx_packet_guest_vcpu_t, union)
            + offset_of!(zx_packet_guest_vcpu_interrupt_t, vector)
);

/// Zero-padded overlay for `zx_packet_guest_bell_t` in `zx_port_packet_t::union`.
#[repr(C)]
#[derive(IntoBytes, Immutable)]
struct PacketGuestBell {
    addr: zx_gpaddr_t,
    _pad0: [u64; 3],
}
static_assert!(size_of::<PacketGuestBell>() == 32);
static_assert!(offset_of!(PacketGuestBell, addr) == offset_of!(zx_packet_guest_bell_t, addr));

/// Zero-padded overlay for `zx_packet_guest_mem_t` in `zx_port_packet_t::union`.
#[repr(C)]
#[derive(IntoBytes, Immutable)]
struct PacketGuestMem {
    addr: zx_gpaddr_t,
    access_size: u8,
    sign_extend: u8,
    xt: u8,
    read: u8,
    _pad0: u32,
    data: u64,
    _pad1: u64,
}
static_assert!(size_of::<PacketGuestMem>() == 32);
static_assert!(offset_of!(PacketGuestMem, addr) == offset_of!(zx_packet_guest_mem_t, addr));
static_assert!(
    offset_of!(PacketGuestMem, access_size) == offset_of!(zx_packet_guest_mem_t, access_size)
);
static_assert!(
    offset_of!(PacketGuestMem, sign_extend) == offset_of!(zx_packet_guest_mem_t, sign_extend)
);
static_assert!(offset_of!(PacketGuestMem, xt) == offset_of!(zx_packet_guest_mem_t, xt));
static_assert!(offset_of!(PacketGuestMem, read) == offset_of!(zx_packet_guest_mem_t, read));
static_assert!(offset_of!(PacketGuestMem, data) == offset_of!(zx_packet_guest_mem_t, data));

/// Populates `packet` as a zero-padded `ZX_PKT_GUEST_VCPU_STARTUP` packet.
#[inline]
fn write_guest_vcpu_startup_packet(
    packet: &mut MaybeUninit<zx_port_packet_t>,
    target: u64,
    entry: zx_gpaddr_t,
    context: u64,
) {
    packet.write(zx_port_packet_t {
        key: 0,
        packet_type: zx_packet_type_t::ZX_PKT_TYPE_GUEST_VCPU,
        status: 0,
        union: zerocopy::transmute!(PacketGuestVcpuStartup {
            r#type: zx_packet_guest_vcpu_type_t::ZX_PKT_GUEST_VCPU_STARTUP as u32,
            _pad0: 0,
            target,
            entry,
            context,
        }),
    });
}

/// Populates `packet` as a zero-padded `ZX_PKT_GUEST_VCPU_INTERRUPT` packet.
#[inline]
fn write_guest_vcpu_interrupt_packet(
    packet: &mut MaybeUninit<zx_port_packet_t>,
    mask: u64,
    vector: u8,
) {
    packet.write(zx_port_packet_t {
        key: 0,
        packet_type: zx_packet_type_t::ZX_PKT_TYPE_GUEST_VCPU,
        status: 0,
        union: zerocopy::transmute!(PacketGuestVcpuInterrupt {
            r#type: zx_packet_guest_vcpu_type_t::ZX_PKT_GUEST_VCPU_INTERRUPT as u32,
            _pad0: 0,
            mask,
            vector,
            _pad1: [0; 15],
        }),
    });
}

/// Populates `packet` as a zero-padded `ZX_PKT_TYPE_GUEST_BELL` packet so repeated exits within a
/// single `Vcpu::Enter` loop never leak stale bytes from a previous packet into userspace.
#[inline]
fn write_guest_bell_packet(
    packet: &mut MaybeUninit<zx_port_packet_t>,
    key: u64,
    addr: zx_gpaddr_t,
) -> &mut zx_port_packet_t {
    packet.write(zx_port_packet_t {
        key,
        packet_type: zx_packet_type_t::ZX_PKT_TYPE_GUEST_BELL,
        status: 0,
        union: zerocopy::transmute!(PacketGuestBell { addr, _pad0: [0; 3] }),
    })
}

/// Populates `packet` as a zero-padded `ZX_PKT_TYPE_GUEST_MEM` packet.
#[inline]
fn write_guest_mem_packet(
    packet: &mut MaybeUninit<zx_port_packet_t>,
    key: u64,
    addr: zx_gpaddr_t,
    data_abort: DataAbort,
    data: u64,
) {
    packet.write(zx_port_packet_t {
        key,
        packet_type: zx_packet_type_t::ZX_PKT_TYPE_GUEST_MEM,
        status: 0,
        union: zerocopy::transmute!(PacketGuestMem {
            addr,
            access_size: data_abort.access_size,
            sign_extend: u8::from(data_abort.sign_extend),
            xt: data_abort.xt,
            read: u8::from(data_abort.read),
            _pad0: 0,
            data,
            _pad1: 0,
        }),
    });
}

/// Note: This function assumes that the timer being used by the host is the
/// virtual view of the ARM system timer, or equivalent (eg. the physical timer
/// with CNTVOFF_EL2 set to zero).  This is _currently_ true, as the Fuchsia EL2
/// code seems to always set CNTVOFF_EL2 offset to zero, and then just leave it
/// there for all time.  If this ever changes, this code will need to be updated
/// to account for the difference between the physical and virtual views of the
/// system timer.
#[inline]
fn convert_raw_ticks_to_mono_ticks(raw_ticks: i64) -> InstantMonoTicks {
    InstantMonoTicks(raw_ticks.wrapping_add(timer_get_mono_ticks_offset()))
}

#[inline]
fn next_pc(guest_state: &mut GuestState) {
    guest_state.system_state.elr_el2 = guest_state.system_state.elr_el2.wrapping_add(4);
}

#[inline]
fn timer_enabled(guest_state: &GuestState) -> bool {
    let enabled = (guest_state.cntv_ctl_el0.value & TimerControl::ENABLE) != 0;
    let masked = (guest_state.cntv_ctl_el0.value & TimerControl::IMASK) != 0;
    enabled && !masked
}

/// # Safety
///
/// The caller must ensure that:
/// - `gich_state` remains live and pinned with no concurrent `&mut GichState`, move, or destruction
///   for the entire duration of this call (including while blocked), and its list-register bitmap
///   (`lr_tracker_`) is not concurrently mutated.
/// - The calling thread is a running thread where blocking is permitted (`!arch_ints_disabled()`,
///   `!arch_blocking_disallowed()`, preemption enabled), with no spinlocks held and no active
///   `ChainLockTransaction`.
unsafe fn handle_wfi_wfe_instruction(
    iss: u32,
    guest_state: &mut GuestState,
    gich_state: &GichState,
) -> Result<(), Status> {
    next_pc(guest_state);
    let wait_instruction = WaitInstruction::new(iss);
    if wait_instruction.is_wfe {
        ktrace_vcpu_exit(VcpuExit::WfeInstruction, guest_state.system_state.elr_el2);
        return Ok(());
    }
    ktrace_vcpu_exit(VcpuExit::WfiInstruction, guest_state.system_state.elr_el2);

    // If a list register is in use, then we have an active interrupt.
    // SAFETY: The caller guarantees `gich_state.lr_tracker_` is not concurrently mutated, and no
    // intervening operation between function entry and this call mutates `lr_tracker_`.
    if unsafe { gich_state.is_using_list_register() } {
        return Ok(());
    }

    let mut deadline = InstantMono::INFINITE;
    if timer_enabled(guest_state) {
        let guest_ticks_deadline =
            convert_raw_ticks_to_mono_ticks(guest_state.cntv_cval_el0 as i64);
        if timer_current_mono_ticks() >= guest_ticks_deadline {
            return Ok(());
        }
        deadline = InstantMono(
            timer_get_ticks_to_time_ratio().scale::<{ Round::DOWN }>(guest_ticks_deadline.0),
        );
    }
    gich_state.wait(deadline)
}

#[cold]
#[inline(never)]
fn log_unhandled_smc(x0: u64) {
    dprintf!(CRITICAL, "hypervisor: Unhandled guest SMC instruction {:#x}\n", x0);
}

#[cold]
#[inline(never)]
fn log_unhandled_psci(x0: u64) {
    dprintf!(CRITICAL, "hypervisor: Unhandled guest SMC PSCI instruction {:#x}\n", x0);
}

#[cold]
#[inline(never)]
fn log_unhandled_sysreg(raw: u32) {
    dprintf!(CRITICAL, "hypervisor: Unhandled guest system register {:#x} access\n", raw);
}

#[cold]
#[inline(never)]
fn log_unhandled_instruction_abort(guest_paddr: zx_gpaddr_t) {
    dprintf!(CRITICAL, "hypervisor: Unhandled guest instruction abort {:#x}\n", guest_paddr);
}

#[cold]
#[inline(never)]
fn log_unhandled_data_abort(guest_paddr: zx_gpaddr_t) {
    dprintf!(CRITICAL, "hypervisor: Unhandled guest data abort {:#x}\n", guest_paddr);
}

/// # Safety-usable invariant
///
/// When this returns `Err(Status::NEXT)`, `packet` has been fully initialized (with all struct
/// and union padding bytes zeroed) via `MaybeUninit::write`.
fn handle_smc_instruction(
    iss: u32,
    guest_state: &mut GuestState,
    packet: &mut MaybeUninit<zx_port_packet_t>,
) -> Result<(), Status> {
    let smc_instruction = SmcInstruction::new(iss);
    if smc_instruction.imm != SMC_PSCI {
        log_unhandled_smc(guest_state.x[0]);
        // From ARM DEN 0028B, Section 5.2: The Unknown SMC Function Identifier is a sign-extended
        // value of (-1) that is returned in R0, W0 or X0 register.
        guest_state.x[0] = !0u64;
        next_pc(guest_state);
        return Ok(());
    }

    next_pc(guest_state);
    match u32::try_from(guest_state.x[0]) {
        Ok(PSCI64_PSCI_VERSION) => {
            // See ARM PSCI Platform Design Document, Section 5.1.1.
            guest_state.x[0] = u64::from((PSCI_MAJOR_VERSION << 16) | PSCI_MINOR_VERSION);
            Ok(())
        }
        Ok(PSCI64_CPU_ON) => {
            write_guest_vcpu_startup_packet(
                packet,
                guest_state.x[1],
                guest_state.x[2] as zx_gpaddr_t,
                guest_state.x[3],
            );
            guest_state.x[0] = PSCI_SUCCESS as u64;
            Err(Status::NEXT)
        }
        Ok(PSCI64_CPU_OFF) => Err(Status::STOP),
        Ok(PSCI64_SYSTEM_OFF) => Err(Status::UNAVAILABLE),
        Ok(PSCI64_SYSTEM_RESET) => {
            // See ARM PSCI Platform Design Document, Section 5.11.
            Err(Status::CANCELED)
        }
        _ => {
            log_unhandled_psci(guest_state.x[0]);
            guest_state.x[0] = PSCI_NOT_SUPPORTED as u64;
            Ok(())
        }
    }
}

/// # Safety-usable invariant
///
/// When this returns `Err(Status::NEXT)`, `packet` has been fully initialized (with all struct
/// and union padding bytes zeroed) via `MaybeUninit::write`.
#[inline]
fn handle_system_instruction(
    iss: u32,
    hcr: &mut u64,
    guest_state: &mut GuestState,
    gpa: &GuestPhysicalAspace,
    packet: &mut MaybeUninit<zx_port_packet_t>,
) -> Result<(), Status> {
    let system_instruction = SystemInstruction::new(iss);
    let reg = guest_state.x.get(usize::from(system_instruction.xt)).copied().unwrap_or(0);

    macro_rules! set_sysreg {
        ($field:ident) => {{
            guest_state.system_state.$field = reg;
            ltracef!(concat!("guest ", stringify!($field), ": {:#x}\n"), reg);
            next_pc(guest_state);
            return Ok(());
        }};
    }

    macro_rules! read_sysreg {
        ($val:expr) => {{
            if !system_instruction.read {
                core::hint::cold_path();
                return Err(Status::INVALID_ARGS);
            }
            if let Some(dst) = guest_state.x.get_mut(usize::from(system_instruction.xt)) {
                *dst = $val;
            }
            next_pc(guest_state);
            return Ok(());
        }};
    }

    match system_instruction.sysreg {
        SystemRegister::AFSR0_EL1 => set_sysreg!(afsr0_el1),
        SystemRegister::AFSR1_EL1 => set_sysreg!(afsr1_el1),
        SystemRegister::ESR_EL1 => set_sysreg!(esr_el1),
        SystemRegister::FAR_EL1 => set_sysreg!(far_el1),
        SystemRegister::MAIR_EL1 => set_sysreg!(mair_el1),
        SystemRegister::SCTLR_EL1 => {
            if system_instruction.read {
                core::hint::cold_path();
                return Err(Status::NOT_SUPPORTED);
            }

            let sctlr_el1 = reg;

            // When the MMU and caches are off the HCR_EL2.DC control is used to force caching on.
            // This ensures that there are not conflicts due to the guest performing uncached
            // accesses to memory that has other cached mappings. The DC bit also has the effect of
            // forcing execution to act as if SCTLR.M=0, hence once the guest is wanting to use the
            // MMU we must disable the DC bit. As enabling the MMU and caches are typically done at
            // the same time this is fine since the guest will seamlessly transition to its caching
            // setup.
            let sctlr = SystemControlRegisterEl1::from(sctlr_el1);
            if sctlr.m() && sctlr.c() {
                // Also stop trapping MMU register accesses to improve performance.
                //
                // We'll start monitoring again if the guest does a set/way cache
                // operation.
                *hcr &= !(HCR_EL2_TVM | HCR_EL2_DC);
            }

            ltracef!("guest sctlr_el1: {:#x}\n", sctlr_el1);
            ltracef!("guest hcr_el2: {:#x}\n", *hcr);

            guest_state.system_state.sctlr_el1 = sctlr_el1;
            next_pc(guest_state);
            Ok(())
        }
        SystemRegister::TCR_EL1 => set_sysreg!(tcr_el1),
        SystemRegister::TTBR0_EL1 => set_sysreg!(ttbr0_el1),
        SystemRegister::TTBR1_EL1 => set_sysreg!(ttbr1_el1),
        SystemRegister::CONTEXTIDR_EL1 => set_sysreg!(contextidr_el1),
        SystemRegister::AMAIR_EL1 => set_sysreg!(amair_el1),
        SystemRegister::OSLAR_EL1
        | SystemRegister::OSLSR_EL1
        | SystemRegister::OSDLR_EL1
        | SystemRegister::DBGPRCR_EL1 => {
            next_pc(guest_state);
            // These registers are RAZ/WI. Their state is dictated by the host.
            if system_instruction.read
                && let Some(dst) = guest_state.x.get_mut(usize::from(system_instruction.xt))
            {
                *dst = 0;
            }
            Ok(())
        }
        SystemRegister::ICC_SGI1R_EL1 => {
            if system_instruction.read {
                // ICC_SGI1R_EL1 is write-only.
                core::hint::cold_path();
                return Err(Status::INVALID_ARGS);
            }
            if (reg & SgiRegister::UNSUPPORTED_MASK) != 0 {
                core::hint::cold_path();
                return Err(Status::NOT_SUPPORTED);
            }
            let sgi = SgiRegister::new(reg);

            let mask = if sgi.all_but_local {
                let vpid = bits(guest_state.vmpidr_el2, 16, 0);
                !1u64.wrapping_shl(vpid as u32)
            } else {
                u64::from(sgi.target_list)
            };
            write_guest_vcpu_interrupt_packet(packet, mask, sgi.int_id);
            next_pc(guest_state);
            Err(Status::NEXT)
        }
        SystemRegister::DC_ISW | SystemRegister::DC_CISW | SystemRegister::DC_CSW => {
            // Clean and invalidate the cache.
            //
            // The guest will typically need to iterate over a large number of
            // sets/ways to do a full clean/invalidate. To avoid doing several full
            // cache cleans in a row, we only do a cache operation when the guest is
            // operating on set/way 0.
            //
            // The guest can't know the mapping between set/way and physical memory,
            // so are required to iterate through every set/way. If the guest
            // doesn't do this, they shouldn't be surprised if not everything has
            // been cleaned.
            let set_way = bits_shift(reg, 31, 4);
            if set_way == 0 {
                core::hint::cold_path();
                gpa.arch_aspace().arm_aspace().clean_invalidate_guest_cache();
                // Invalidate the guest i-cache once after the stage-2 page table walk in
                // `clean_invalidate_guest_cache` completes, rather than per page or table entry.
                invalidate_global_instruction_cache();
            }

            // If the MMU or caches are off, start monitoring guest SCTLR register
            // accesses so we can determine when the MMU/caches are turned on again.
            //
            // When the MMU or caches are turned off and the guest has just cleared
            // caches, the guest can reasonably assume that the caches will remain
            // clear, and that they won't need to invalidate them again prior to the
            // MMU being turned on again.
            //
            // We (the host) can't guarantee that we won't inadvertently cause
            // the cache lines to load again (e.g., through speculative CPU
            // accesses). Instead, we force caching on using the DC control.
            let sctlr = SystemControlRegisterEl1::from(guest_state.system_state.sctlr_el1);
            if !sctlr.m() || !sctlr.c() {
                *hcr |= HCR_EL2_TVM | HCR_EL2_DC;
            }

            next_pc(guest_state);
            Ok(())
        }
        SystemRegister::ID_AA64PFR0_EL1 => {
            // Disable SCXTNUM_EL0/EL1 (HCR_EL2.ENSCXT = 0), SVE, AMU, and MPAM.
            read_sysreg!(
                ID_AA64PFR0_EL1
                    .read()
                    .set_csv2(IdAa64Pfr0Csv2::None)
                    .set_amu(IdAa64Pfr0Amu::None)
                    .set_mpam(IdAa64Pfr0Mpam::None)
                    .set_sve(IdAa64Pfr0Sve::None)
                    .bits()
            )
        }
        SystemRegister::ID_AA64PFR1_EL1 => {
            // Disable MTE (HCR_EL2.ATA = 0), SCXTNUM_EL0/EL1 (HCR_EL2.ENSCXT = 0), SME, GCS, and
            // THE.
            read_sysreg!(
                ID_AA64PFR1_EL1
                    .read()
                    .set_mtex(IdAa64Pfr1El1Mtex::None)
                    .set_the(IdAa64Pfr1El1The::None)
                    .set_gcs(IdAa64Pfr1El1Gcs::None)
                    .set_mte_frac(IdAa64Pfr1El1MteFrac::None)
                    .set_csv2_frac(IdAa64Pfr1El1Csv2Frac::None)
                    .set_sme(IdAa64Pfr1El1Sme::None)
                    .set_mte(IdAa64Pfr1El1Mte::None)
                    .bits()
            )
        }
        SystemRegister::ID_AA64DFR0_EL1 => read_sysreg!(ID_AA64DFR0_EL1.read().bits()),
        SystemRegister::ID_AA64ISAR0_EL1 => read_sysreg!(ID_AA64ISAR0_EL1.read().bits()),
        SystemRegister::ID_AA64ISAR1_EL1 => {
            // Disable Pointer Authentication (HCR_EL2.APK = 0, HCR_EL2.API = 0).
            read_sysreg!(
                ID_AA64ISAR1_EL1
                    .read()
                    .set_gpi(IdAa64IsaR1Gpi::None)
                    .set_gpa(IdAa64IsaR1Gpa::None)
                    .set_api(IdAa64IsaR1Pauth::None)
                    .set_apa(IdAa64IsaR1Pauth::None)
                    .bits()
            )
        }
        SystemRegister::ID_AA64ISAR2_EL1 => {
            // Disable Pointer Authentication (HCR_EL2.APK = 0, HCR_EL2.API = 0).
            read_sysreg!(
                ID_AA64ISAR2_EL1
                    .read()
                    .set_pac_frac(IdAa64IsaR2PacFrac::None)
                    .set_apa3(IdAa64IsaR2Apa3::None)
                    .set_gpa3(IdAa64IsaR2Gpa3::None)
                    .bits()
            )
        }
        SystemRegister::ID_AA64MMFR0_EL1 => read_sysreg!(ID_AA64MMFR0_EL1.read().bits()),
        SystemRegister::ID_AA64MMFR1_EL1 => read_sysreg!(ID_AA64MMFR1_EL1.read().bits()),
        SystemRegister::ID_AA64MMFR2_EL1 => read_sysreg!(ID_AA64MMFR2_EL1.read().bits()),
        _ => {
            // Other Group 3 ID registers trapped by HCR_EL2.TID3 (Op0=3, Op1=0, CRn=0, CRm=1..7)
            // are Read-As-Zero (RAZ).
            let raw = system_instruction.sysreg.0;
            if (raw & 0xc7f0) == 0xc000 && (1..=7).contains(&(raw & 0x000f)) {
                read_sysreg!(0);
            }
            log_unhandled_sysreg(u32::from(raw));
            Err(Status::NOT_SUPPORTED)
        }
    }
}

/// According to ARM section D13.2.47 on the HPFAR_EL2, the HPFAR_EL2 is written for:
///
/// * Translation or Access faults in the second stage of translation.
/// * An abort in the second stage of translation performed during the translation table walk of a
///   first stage translation, caused by a Translation fault, an Access flag fault, or a Permission
///   fault.
/// * A stage 2 Address size fault.
#[inline]
fn hpfar_iss_valid(iss: u32) -> bool {
    let iss = u64::from(iss);
    let dfsc = bits(iss, 5, 0);
    // First check if this is some kind of permission fault.
    if (dfsc & 0b001100) == 0b001100 {
        // Only supported if due to loading a translation table entry.
        return bit_set(iss, 7);
    }
    // All the synchronous and other miscellaneous faults have at least one high bit set.
    if (dfsc & 0b110000) != 0 {
        return false;
    }
    // Anything left over is an address size, translation or access fault.
    true
}

#[inline]
fn handle_instruction_abort(
    iss: u32,
    guest_state: &GuestState,
    gpa: &GuestPhysicalAspace,
) -> Result<(), Status> {
    if !hpfar_iss_valid(iss) {
        core::hint::cold_path();
        return Err(Status::NOT_SUPPORTED);
    }
    let guest_paddr = guest_state.hpfar_el2 as zx_gpaddr_t;
    let result = gpa.page_fault(guest_paddr);
    if result.is_err() {
        log_unhandled_instruction_abort(guest_paddr);
    }
    result
}

/// # Safety-usable invariant
///
/// When `traps` already contains a trap matching `guest_state.hpfar_el2` on entry (since
/// `TrapMap` never removes traps until drop) and this returns `Ok(())` or `Err(Status::NEXT)`,
/// `packet` has been fully initialized (with all struct and union padding bytes zeroed) via
/// `MaybeUninit::write`.
#[inline]
fn handle_data_abort(
    iss: u32,
    guest_state: &mut GuestState,
    gpa: &GuestPhysicalAspace,
    traps: &TrapMap,
    packet: &mut MaybeUninit<zx_port_packet_t>,
) -> Result<(), Status> {
    if !hpfar_iss_valid(iss) {
        core::hint::cold_path();
        return Err(Status::NOT_SUPPORTED);
    }
    let mut guest_paddr = guest_state.hpfar_el2 as zx_gpaddr_t;
    let trap = match traps.find_trap(ZX_GUEST_TRAP_BELL, guest_paddr) {
        Ok(trap) => trap,
        Err(Status::NOT_FOUND) => {
            let result = gpa.page_fault(guest_paddr);
            if result.is_err() {
                log_unhandled_data_abort(guest_paddr);
            }
            return result;
        }
        Err(err) => {
            core::hint::cold_path();
            return Err(err);
        }
    };
    next_pc(guest_state);

    // Combine the lower bits of FAR_EL2 with HPFAR_EL2 to get the exact IPA.
    guest_paddr |= (guest_state.far_el2 as usize) & page::MASK;
    ltracef!("guest far_el2: {:#x}\n", guest_state.far_el2);

    let data_abort = DataAbort::new(iss);
    match trap.kind() {
        ZX_GUEST_TRAP_BELL => {
            if data_abort.read {
                core::hint::cold_path();
                return Err(Status::NOT_SUPPORTED);
            }
            let bell_packet = write_guest_bell_packet(packet, trap.key(), guest_paddr);
            if !trap.has_port() {
                core::hint::cold_path();
                return Err(Status::BAD_STATE);
            }
            trap.queue(bell_packet, None)
        }
        ZX_GUEST_TRAP_MEM => {
            if !data_abort.valid {
                core::hint::cold_path();
                return Err(Status::IO_DATA_INTEGRITY);
            }
            let data = if !data_abort.read {
                guest_state.x.get(usize::from(data_abort.xt)).copied().unwrap_or(0)
            } else {
                0
            };
            write_guest_mem_packet(packet, trap.key(), guest_paddr, data_abort, data);
            Err(Status::NEXT)
        }
        _ => {
            core::hint::cold_path();
            Err(Status::BAD_STATE)
        }
    }
}

fn error_type_to_string(error_type: SErrorErrorType) -> &'static str {
    match error_type {
        SErrorErrorType::UNCONTAINABLE => "Uncontainable",
        SErrorErrorType::UNRECOVERABLE_STATE => "Unrecoverable State",
        SErrorErrorType::RESTARTABLE_STATE => "Restartable State",
        SErrorErrorType::RECOVERABLE_STATE => "Recoverable State",
        SErrorErrorType::CORRECTED => "Corrected",
        _ => "Unknown",
    }
}

fn data_fault_status_code_to_string(code: SErrorDataFaultStatusCode) -> &'static str {
    match code {
        SErrorDataFaultStatusCode::UNCATEGORIZED => "Uncategorized",
        SErrorDataFaultStatusCode::ASYNC_SERROR => "Async SError",
        _ => "Unknown",
    }
}

#[cold]
#[inline(never)]
fn handle_serror_interrupt(guest_state: &GuestState, iss: u32) {
    // We received a system error (`SError`) exception.
    //
    // This isn't necessarily the guest's fault. It might be the host (kernel or
    // userspace) triggered the `SError`, but it wasn't reported until the guest
    // happened to be running.
    //
    // Print out a log and continue.
    let serror = SError::new(iss);
    let aet_string = error_type_to_string(serror.aet());
    let dfsc_string = data_fault_status_code_to_string(serror.dfsc());
    dprintf!(
        CRITICAL,
        "hypervisor: Received SError while running guest. Ignoring. (Guest at EL{}, PC={:#x}. \
         CPU: {}, Syndrome: ISS={:#x} [IDS={}; IESB={}; AET={:#x} ({}); EA={}; \
         DFSC={:#x} ({})])\n",
        guest_state.el(),
        guest_state.system_state.elr_el2,
        arch_curr_cpu_num(),
        serror.iss,
        serror.ids(),
        serror.iesb(),
        serror.aet().0,
        aet_string,
        serror.ea(),
        serror.dfsc().0,
        dfsc_string,
    );
}

#[inline(never)]
fn track_timer_interrupt(gich_state: &GichState) {
    gich_state.track_const::<TIMER_VECTOR>();
}

/// Injects the virtual timer interrupt into `gich_state` if the guest's virtual timer is enabled,
/// unmasked, and past its compare value deadline.
#[inline]
pub fn timer_maybe_interrupt(guest_state: &GuestState, gich_state: &GichState) {
    if timer_enabled(guest_state) {
        let guest_ticks_deadline =
            convert_raw_ticks_to_mono_ticks(guest_state.cntv_cval_el0 as i64);
        if timer_current_mono_ticks() >= guest_ticks_deadline {
            track_timer_interrupt(gich_state);
        }
    }
}

#[cold]
#[inline(never)]
fn log_vmexit_error(esr: ExceptionSyndromeRegister, guest_state: &GuestState, err: Status) {
    let (ec_raw, ec_opt) = match esr.try_ec() {
        Ok(ec) => (ec as u8, Some(ec)),
        Err(invalid) => (invalid.0, None),
    };
    dprintf!(
        CRITICAL,
        "hypervisor: VM exit handler for {} ({}) in EL{} at {:#x} returned {}\n",
        ec_raw,
        exception_class_name(ec_opt),
        guest_state.el(),
        guest_state.system_state.elr_el2,
        err.into_raw(),
    );
}

/// Dispatches an ARM64 guest VM exit based on `guest_state.esr_el2`.
///
/// # Safety
///
/// The caller must ensure that:
/// - `gich_state` remains live and pinned with no concurrent `&mut GichState`, move, or destruction
///   for the entire duration of this call (including while blocked), and its list-register bitmap
///   (`lr_tracker_`) is not concurrently mutated.
/// - The calling thread is a running thread where blocking is permitted (`!arch_ints_disabled()`,
///   `!arch_blocking_disallowed()`, preemption enabled), with no spinlocks held and no active
///   `ChainLockTransaction`.
///
/// Postconditions on `packet`:
/// - When returning `Err(Status::NEXT)` (from `PSCI64_CPU_ON`, `ICC_SGI1R_EL1`, or
///   `ZX_GUEST_TRAP_MEM`), `packet` is fully initialized with all struct and union padding bytes
///   zeroed.
/// - On `ZX_GUEST_TRAP_BELL` traps, `packet` is also fully initialized (with all padding bytes
///   zeroed) before queuing to the port (including if `!trap.has_port()` returns
///   `Err(Status::BAD_STATE)`).
/// - On all other return paths, `packet` may remain uninitialized.
pub unsafe fn vmexit_handler(
    hcr: &mut u64,
    guest_state: &mut GuestState,
    gich_state: &GichState,
    gpa: &GuestPhysicalAspace,
    traps: &TrapMap,
    packet: &mut MaybeUninit<zx_port_packet_t>,
) -> Result<(), Status> {
    ltracef!("guest esr_el1: {:#x}\n", guest_state.system_state.esr_el1);
    ltracef!("guest esr_el2: {:#x}\n", guest_state.esr_el2.value);
    ltracef!("guest elr_el2: {:#x}\n", guest_state.system_state.elr_el2);
    ltracef!("guest spsr_el2: {:#x}\n", guest_state.system_state.spsr_el2);

    let esr = ExceptionSyndromeRegister::from(u64::from(guest_state.esr_el2.value));
    let iss = esr.iss();
    let result = match esr.try_ec() {
        Ok(ExceptionClass::Wf) => {
            ltracef!("handling wfi/wfe instruction, iss {:#x}\n", iss);
            guest_stats_inc!(wfi_wfe_instructions);
            // SAFETY: The caller guarantees `gich_state` remains live and pinned across blocking,
            // `gich_state.lr_tracker_` is not concurrently mutated, and the calling thread is a
            // running thread where blocking is permitted with no spinlocks held and no active
            // `ChainLockTransaction`.
            unsafe { handle_wfi_wfe_instruction(iss, guest_state, gich_state) }
        }
        Ok(ExceptionClass::Smc64) => {
            ltracef!("handling smc instruction, iss {:#x} func {:#x}\n", iss, guest_state.x[0]);
            guest_stats_inc!(smc_instructions);
            ktrace_vcpu_exit(VcpuExit::SmcInstruction, guest_state.system_state.elr_el2);
            handle_smc_instruction(iss, guest_state, packet)
        }
        Ok(ExceptionClass::Msr) => {
            ltracef!("handling system instruction\n");
            guest_stats_inc!(system_instructions);
            ktrace_vcpu_exit(VcpuExit::SystemInstruction, guest_state.system_state.elr_el2);
            handle_system_instruction(iss, hcr, guest_state, gpa, packet)
        }
        Ok(ExceptionClass::InstructionAbortLowerEl) => {
            ltracef!("handling instruction abort at {:#x}\n", guest_state.hpfar_el2);
            guest_stats_inc!(instruction_aborts);
            ktrace_vcpu_exit(VcpuExit::InstructionAbort, guest_state.system_state.elr_el2);
            handle_instruction_abort(iss, guest_state, gpa)
        }
        Ok(ExceptionClass::DataAbortLowerEl) => {
            ltracef!("handling data abort at {:#x}\n", guest_state.hpfar_el2);
            guest_stats_inc!(data_aborts);
            ktrace_vcpu_exit(VcpuExit::DataAbort, guest_state.system_state.elr_el2);
            handle_data_abort(iss, guest_state, gpa, traps, packet)
        }
        Ok(ExceptionClass::Serror) => {
            core::hint::cold_path();
            ltracef!("handling serror interrupt at {:#x}\n", guest_state.hpfar_el2);
            ktrace_vcpu_exit(VcpuExit::SerrorInterrupt, guest_state.system_state.elr_el2);
            handle_serror_interrupt(guest_state, iss);
            Ok(())
        }
        other => {
            core::hint::cold_path();
            let ec_raw = match other {
                Ok(ec) => ec as u8,
                Err(invalid) => invalid.0,
            };
            ltracef!("unhandled exception syndrome, ec {:#x} iss {:#x}\n", ec_raw, iss);
            ktrace_vcpu_exit(VcpuExit::NotSupported, guest_state.system_state.elr_el2);
            Err(Status::NOT_SUPPORTED)
        }
    };

    match result {
        Ok(())
        | Err(
            Status::NEXT
            | Status::STOP
            | Status::UNAVAILABLE
            | ZX_ERR_INTERNAL_INTR_RETRY
            | ZX_ERR_INTERNAL_INTR_KILLED,
        ) => {}
        Err(err) => {
            core::hint::cold_path();
            log_vmexit_error(esr, guest_state, err);
        }
    }
    result
}

/// Unit tests for ARM64 hypervisor VM exit syndrome decoding and exit handling.
#[cfg(ktest)]
#[unittest::suite(name = "arm64_vmexit")]
mod tests {
    use crate::hypervisor::hypervisor_unittest::{
        MMU_FLAGS, create_mapping, create_vmo, hypervisor_supported,
    };
    use crate::object::PortDispatcher;
    use crate::vm::arch_vm_aspace::{
        ARCH_MMU_FLAG_PERM_READ, ARCH_MMU_FLAG_PERM_WRITE, ArchMmuFlags,
    };
    use crate::vm::pmm;
    use crate::vm::vm_address_region::flag as vmar_flag;
    use crate::vm::vm_object::VmObjectInterface;
    use crate::vm::vm_object_paged::VmObjectPaged;
    use libarch::arm64::{
        InstructionSetAttributeRegister1, InstructionSetAttributeRegister2,
        ProcessorFeatureRegister0, ProcessorFeatureRegister1,
    };
    use pin_init::stack_pin_init;
    use unittest::{
        assert_err, assert_ok, expect_eq, expect_err, expect_false, expect_ok, expect_true,
        unwrap_ok,
    };
    use zx_types::ZX_CACHE_POLICY_UNCACHED;

    /// Allocates a zeroed [`GuestState`] on the heap inside a `#[test]` body to keep its
    /// 1,040-byte frame off the 8 KiB kernel stack.
    macro_rules! boxed_guest_state {
        () => {{
            let uninit = unwrap_ok!(kalloc::Box::<GuestState>::try_new_zeroed());
            // SAFETY: `try_new_zeroed()` initialized all bytes of the allocated `GuestState` to
            // zero, `GuestState` (`#[repr(C)]` of integer and array fields) is valid when all-zero,
            // and the returned `Box<GuestState>` transfers exclusive ownership of that initialized
            // value, satisfying `kalloc::Box::assume_init`'s contract.
            unsafe { uninit.assume_init() }
        }};
    }

    /// Encodes a `SystemRegister(u16)`, `xt`, and `read` bit into an `ESR_EL2.ISS` value.
    fn encode_sysreg_iss(sysreg: SystemRegister, xt: u8, read: bool) -> u32 {
        let raw = u32::from(sysreg.0);
        let op_crn = (raw >> 4) << 10;
        let crm = (raw & 0xf) << 1;
        op_crn | (u32::from(xt & 0x1f) << 5) | crm | u32::from(read)
    }

    /// Encodes an `ESR_EL2` value from `ec` (`[31:26]`), `il` (`[25]`), and `iss` (`[24:0]`).
    fn encode_esr(ec: u8, il: bool, iss: u32) -> u32 {
        (u32::from(ec & 0x3f) << 26) | (u32::from(il) << 25) | (iss & 0x01ff_ffff)
    }

    fn read_u32(bytes: &[u8; 32], offset: usize) -> u32 {
        u32::from_ne_bytes([bytes[offset], bytes[offset + 1], bytes[offset + 2], bytes[offset + 3]])
    }

    fn read_u64(bytes: &[u8; 32], offset: usize) -> u64 {
        u64::from_ne_bytes([
            bytes[offset],
            bytes[offset + 1],
            bytes[offset + 2],
            bytes[offset + 3],
            bytes[offset + 4],
            bytes[offset + 5],
            bytes[offset + 6],
            bytes[offset + 7],
        ])
    }

    fn fill_packet_ff(packet: &mut MaybeUninit<zx_port_packet_t>) {
        // Write `0xff` across the entire buffer so tests can verify packet writers overwrite all
        // fields and padding bytes (`zx_port_packet_t` is `#[repr(C)]` with no padding).
        //
        // SAFETY: `packet: &mut MaybeUninit<zx_port_packet_t>` yields a non-null, 1-byte-aligned
        // `u8` pointer valid for exclusive writes of `size_of::<zx_port_packet_t>()` bytes within
        // a single live allocation, and `MaybeUninit<zx_port_packet_t>` permits any byte pattern.
        unsafe {
            packet.as_mut_ptr().cast::<u8>().write_bytes(0xff, size_of::<zx_port_packet_t>());
        }
    }

    /// Verifies `ExceptionSyndromeRegister` and `exception_class_name` for known and unknown ECs.
    #[test]
    fn exception_syndrome_decoding() {
        let cases = [
            (ExceptionClass::Wf as u8, Some(ExceptionClass::Wf), "WFI_WFE_INSTRUCTION"),
            (ExceptionClass::Smc64 as u8, Some(ExceptionClass::Smc64), "SMC_INSTRUCTION"),
            (ExceptionClass::Msr as u8, Some(ExceptionClass::Msr), "SYSTEM_INSTRUCTION"),
            (
                ExceptionClass::InstructionAbortLowerEl as u8,
                Some(ExceptionClass::InstructionAbortLowerEl),
                "INSTRUCTION_ABORT",
            ),
            (
                ExceptionClass::DataAbortLowerEl as u8,
                Some(ExceptionClass::DataAbortLowerEl),
                "DATA_ABORT",
            ),
            (ExceptionClass::Serror as u8, Some(ExceptionClass::Serror), "SERROR_INTERRUPT"),
            (ExceptionClass::Unknown as u8, Some(ExceptionClass::Unknown), "UNKNOWN"),
            (0b111111, None, "UNKNOWN"),
        ];
        for (raw_ec, expected_ec, expected_name) in cases {
            let esr = encode_esr(raw_ec, true, 0x01ab_cdef);
            let syndrome = ExceptionSyndromeRegister::from(u64::from(esr));
            match (syndrome.try_ec().ok(), expected_ec) {
                (Some(actual), Some(expected)) => {
                    expect_eq!(actual as u8, expected as u8);
                }
                (None, None) => {}
                _ => {
                    expect_true!(false);
                }
            }
            // Bit 25 (`IL`) must be masked out of `iss`.
            expect_eq!(syndrome.iss(), 0x01ab_cdef);
            expect_true!(exception_class_name(syndrome.try_ec().ok()) == expected_name);
        }
    }

    /// Verifies `WaitInstruction` and `SmcInstruction` bitfield extraction.
    #[test]
    fn wait_and_smc_instruction_decoding() {
        expect_false!(WaitInstruction::new(0).is_wfe);
        expect_true!(WaitInstruction::new(1).is_wfe);
        expect_false!(WaitInstruction::new(0xffff_fffe).is_wfe);

        expect_eq!(SmcInstruction::new(0).imm, 0);
        expect_eq!(SmcInstruction::new(0x01ff_abcd).imm, 0xabcd);
    }

    /// Verifies `SystemInstruction` round-trip decoding across all `SystemRegister` constants.
    #[test]
    fn system_instruction_decoding() {
        let regs = [
            SystemRegister::AFSR0_EL1,
            SystemRegister::AFSR1_EL1,
            SystemRegister::ESR_EL1,
            SystemRegister::FAR_EL1,
            SystemRegister::MAIR_EL1,
            SystemRegister::AMAIR_EL1,
            SystemRegister::SCTLR_EL1,
            SystemRegister::TCR_EL1,
            SystemRegister::TTBR0_EL1,
            SystemRegister::TTBR1_EL1,
            SystemRegister::CONTEXTIDR_EL1,
            SystemRegister::OSLAR_EL1,
            SystemRegister::OSLSR_EL1,
            SystemRegister::OSDLR_EL1,
            SystemRegister::DBGPRCR_EL1,
            SystemRegister::ICC_SGI1R_EL1,
            SystemRegister::DC_ISW,
            SystemRegister::DC_CISW,
            SystemRegister::DC_CSW,
            SystemRegister::ID_AA64PFR0_EL1,
            SystemRegister::ID_AA64PFR1_EL1,
            SystemRegister::ID_AA64DFR0_EL1,
            SystemRegister::ID_AA64ISAR0_EL1,
            SystemRegister::ID_AA64ISAR1_EL1,
            SystemRegister::ID_AA64ISAR2_EL1,
            SystemRegister::ID_AA64MMFR0_EL1,
            SystemRegister::ID_AA64MMFR1_EL1,
            SystemRegister::ID_AA64MMFR2_EL1,
        ];
        for (i, reg) in regs.into_iter().enumerate() {
            let xt = (i as u8) % 32;
            let read = (i % 2) == 0;
            let decoded = SystemInstruction::new(encode_sysreg_iss(reg, xt, read));
            expect_eq!(decoded.sysreg.0, reg.0);
            expect_eq!(decoded.xt, xt);
            expect_eq!(decoded.read, read);
        }
    }

    /// Verifies `SgiRegister` decoding, `UNSUPPORTED_MASK`, and 8-bit `target_list` masking.
    #[test]
    fn sgi_register_decoding() {
        let raw: u64 = (0xaa << 48)
            | (0xb << 44)
            | (1 << 40)
            | (0xcc << 32)
            | (0xd << 24)
            | (0xee << 16)
            | 0xff5a;
        expect_eq!(
            raw & SgiRegister::UNSUPPORTED_MASK,
            (0xaa << 48) | (0xb << 44) | (0xcc << 32) | (0xee << 16)
        );
        expect_eq!((raw & !SgiRegister::UNSUPPORTED_MASK) & SgiRegister::UNSUPPORTED_MASK, 0);
        let sgi = SgiRegister::new(raw);
        expect_true!(sgi.all_but_local);
        expect_eq!(sgi.int_id, 0x0d);
        expect_eq!(sgi.target_list, 0x005a);
    }

    /// Verifies `DataAbort` decoding across access sizes, sign extension, `xt`, and R/W polarity.
    #[test]
    fn data_abort_decoding() {
        for (sas, expected_bytes) in [(0u32, 1u8), (1, 2), (2, 4), (3, 8)] {
            let load_iss = (1 << 24) | (sas << 22) | (1 << 21) | (17 << 16);
            let load = DataAbort::new(load_iss);
            expect_true!(load.valid);
            expect_eq!(load.access_size, expected_bytes);
            expect_true!(load.sign_extend);
            expect_eq!(load.xt, 17);
            expect_true!(load.read);

            let store_iss = (sas << 22) | (31 << 16) | (1 << 6);
            let store = DataAbort::new(store_iss);
            expect_false!(store.valid);
            expect_eq!(store.access_size, expected_bytes);
            expect_false!(store.sign_extend);
            expect_eq!(store.xt, 31);
            expect_false!(store.read);
        }
    }

    /// Verifies `SError` syndrome subfield extraction and formatting strings.
    #[test]
    fn serror_decoding_and_strings() {
        let iss = (1 << 24) | (1 << 13) | (0b110 << 10) | (1 << 9) | 0b010001;
        let serror = SError::new(iss);
        expect_eq!(serror.ids(), 1);
        expect_eq!(serror.iesb(), 1);
        expect_eq!(serror.aet().0, SErrorErrorType::CORRECTED.0);
        expect_eq!(serror.ea(), 1);
        expect_eq!(serror.dfsc().0, SErrorDataFaultStatusCode::ASYNC_SERROR.0);

        for (aet, expected) in [
            (SErrorErrorType::UNCONTAINABLE, "Uncontainable"),
            (SErrorErrorType::UNRECOVERABLE_STATE, "Unrecoverable State"),
            (SErrorErrorType::RESTARTABLE_STATE, "Restartable State"),
            (SErrorErrorType::RECOVERABLE_STATE, "Recoverable State"),
            (SErrorErrorType::CORRECTED, "Corrected"),
            (SErrorErrorType(0b111), "Unknown"),
        ] {
            expect_true!(error_type_to_string(aet) == expected);
        }

        for (dfsc, expected) in [
            (SErrorDataFaultStatusCode::UNCATEGORIZED, "Uncategorized"),
            (SErrorDataFaultStatusCode::ASYNC_SERROR, "Async SError"),
            (SErrorDataFaultStatusCode(0x3f), "Unknown"),
        ] {
            expect_true!(data_fault_status_code_to_string(dfsc) == expected);
        }
    }

    /// Verifies `GuestState::el`, `timer_enabled`, `next_pc` wrapping, and `hpfar_iss_valid`.
    #[test]
    fn guest_state_timer_and_hpfar_helpers() {
        let mut guest_state = boxed_guest_state!();
        guest_state.system_state.spsr_el2 = 0b0101;
        expect_eq!(guest_state.el(), 1);
        guest_state.system_state.spsr_el2 = 0b0000;
        expect_eq!(guest_state.el(), 0);

        guest_state.system_state.elr_el2 = u64::MAX - 3;
        next_pc(&mut guest_state);
        expect_eq!(guest_state.system_state.elr_el2, 0);

        expect_false!(timer_enabled(&guest_state));
        guest_state.cntv_ctl_el0 = Algn32::new(TimerControl::ENABLE);
        expect_true!(timer_enabled(&guest_state));
        guest_state.cntv_ctl_el0 = Algn32::new(TimerControl::ENABLE | TimerControl::IMASK);
        expect_false!(timer_enabled(&guest_state));

        // Wrap-around on guest-controlled `cntv_cval_el0` must not panic.
        let offset = timer_get_mono_ticks_offset();
        expect_eq!(convert_raw_ticks_to_mono_ticks(i64::MAX).0, i64::MAX.wrapping_add(offset));
        expect_eq!(convert_raw_ticks_to_mono_ticks(i64::MIN).0, i64::MIN.wrapping_add(offset));

        // Translation / access / address-size faults accepted.
        expect_true!(hpfar_iss_valid(0b000100));
        expect_true!(hpfar_iss_valid(0b001001));
        // Permission faults require `S1PTW` (bit 7).
        expect_false!(hpfar_iss_valid(0b001111));
        expect_true!(hpfar_iss_valid((1 << 7) | 0b001111));
        // Synchronous external / alignment / TLB conflict faults (`dfsc[5:4] != 0`) rejected.
        expect_false!(hpfar_iss_valid(0b010000));
        expect_false!(hpfar_iss_valid(0b100001));
    }

    /// Verifies `handle_smc_instruction` for PSCI and unknown SMC calls.
    #[test]
    fn smc_psci_dispatch() {
        let mut guest_state = boxed_guest_state!();
        let mut packet = MaybeUninit::<zx_port_packet_t>::uninit();

        // PSCI_VERSION -> 0.2, PC + 4.
        guest_state.system_state.elr_el2 = 0x1000;
        guest_state.x[0] = u64::from(PSCI64_PSCI_VERSION);
        expect_ok!(handle_smc_instruction(0, &mut guest_state, &mut packet));
        expect_eq!(guest_state.x[0], 2);
        expect_eq!(guest_state.system_state.elr_el2, 0x1004);

        // PSCI_CPU_ON -> populates `ZX_PKT_GUEST_VCPU_STARTUP`, sets `x0 = PSCI_SUCCESS`, returns
        // `Status::NEXT`.
        fill_packet_ff(&mut packet);
        guest_state.x[0] = u64::from(PSCI64_CPU_ON);
        guest_state.x[1] = 0x01;
        guest_state.x[2] = 0x4000_0000;
        guest_state.x[3] = 0xdead_beef;
        assert_err!(handle_smc_instruction(0, &mut guest_state, &mut packet), Status::NEXT);
        expect_eq!(guest_state.x[0], PSCI_SUCCESS as u64);
        expect_eq!(guest_state.system_state.elr_el2, 0x1008);
        // SAFETY: `handle_smc_instruction` returned `Err(Status::NEXT)`, so its `# Safety-usable
        // invariant` guarantees `packet` is fully initialized, and no other reference to `packet`
        // exists, satisfying `MaybeUninit::assume_init_ref`'s contract.
        let pkt = unsafe { packet.assume_init_ref() };
        expect_eq!(pkt.key, 0);
        expect_eq!(pkt.status, 0);
        expect_eq!(pkt.packet_type, zx_packet_type_t::ZX_PKT_TYPE_GUEST_VCPU);
        expect_eq!(
            read_u32(&pkt.union, 0),
            zx_packet_guest_vcpu_type_t::ZX_PKT_GUEST_VCPU_STARTUP as u32
        );
        expect_eq!(read_u32(&pkt.union, 4), 0);
        expect_eq!(read_u64(&pkt.union, 8), 0x01);
        expect_eq!(read_u64(&pkt.union, 16), 0x4000_0000);
        expect_eq!(read_u64(&pkt.union, 24), 0xdead_beef);

        // PSCI_CPU_OFF, PSCI_SYSTEM_OFF, PSCI_SYSTEM_RESET.
        guest_state.x[0] = u64::from(PSCI64_CPU_OFF);
        expect_err!(handle_smc_instruction(0, &mut guest_state, &mut packet), Status::STOP);
        guest_state.x[0] = u64::from(PSCI64_SYSTEM_OFF);
        expect_err!(handle_smc_instruction(0, &mut guest_state, &mut packet), Status::UNAVAILABLE);
        guest_state.x[0] = u64::from(PSCI64_SYSTEM_RESET);
        expect_err!(handle_smc_instruction(0, &mut guest_state, &mut packet), Status::CANCELED);
        expect_eq!(guest_state.system_state.elr_el2, 0x1014);

        // Non-PSCI immediate (`imm != 0`) -> `x0 = !0u64`, `Ok(())`.
        guest_state.x[0] = u64::from(PSCI64_PSCI_VERSION);
        expect_ok!(handle_smc_instruction(1, &mut guest_state, &mut packet));
        expect_eq!(guest_state.x[0], u64::MAX);
        expect_eq!(guest_state.system_state.elr_el2, 0x1018);

        // Unknown PSCI function -> `x0 = PSCI_NOT_SUPPORTED as u64`, `Ok(())`.
        guest_state.x[0] = 0x8400_ffff;
        expect_ok!(handle_smc_instruction(0, &mut guest_state, &mut packet));
        expect_eq!(guest_state.x[0], PSCI_NOT_SUPPORTED as u64);
        expect_eq!(guest_state.system_state.elr_el2, 0x101c);
    }

    /// Verifies `handle_system_instruction` across trapped system registers.
    #[test]
    fn system_instruction_handling() {
        let gpa = GuestPhysicalAspace::default();
        let mut guest_state = boxed_guest_state!();
        let mut packet = MaybeUninit::<zx_port_packet_t>::uninit();
        let mut hcr =
            HypervisorConfigurationRegister::TVM_MASK | HypervisorConfigurationRegister::DC_MASK;

        // `MAIR_EL1` write updates `system_state.mair_el1` and advances PC.
        guest_state.x[3] = 0x00ff_4400;
        expect_ok!(handle_system_instruction(
            encode_sysreg_iss(SystemRegister::MAIR_EL1, 3, false),
            &mut hcr,
            &mut guest_state,
            &gpa,
            &mut packet,
        ));
        expect_eq!(guest_state.system_state.mair_el1, 0x00ff_4400);
        expect_eq!(guest_state.system_state.elr_el2, 4);

        // `SCTLR_EL1` read is rejected; write with `M | C` clears `HCR_EL2.TVM | HCR_EL2.DC`.
        expect_err!(
            handle_system_instruction(
                encode_sysreg_iss(SystemRegister::SCTLR_EL1, 0, true),
                &mut hcr,
                &mut guest_state,
                &gpa,
                &mut packet,
            ),
            Status::NOT_SUPPORTED
        );
        guest_state.x[0] = SystemControlRegisterEl1::M_MASK | SystemControlRegisterEl1::C_MASK;
        expect_ok!(handle_system_instruction(
            encode_sysreg_iss(SystemRegister::SCTLR_EL1, 0, false),
            &mut hcr,
            &mut guest_state,
            &gpa,
            &mut packet,
        ));
        expect_eq!(hcr, 0);

        // `DC_ISW` with non-zero set/way skips page-table walk and re-enables `TVM | DC` when
        // guest `SCTLR_EL1.M` or `C` is clear.
        guest_state.system_state.sctlr_el1 = 0;
        guest_state.x[1] = 1 << 4;
        expect_ok!(handle_system_instruction(
            encode_sysreg_iss(SystemRegister::DC_ISW, 1, false),
            &mut hcr,
            &mut guest_state,
            &gpa,
            &mut packet,
        ));
        expect_eq!(
            hcr,
            HypervisorConfigurationRegister::TVM_MASK | HypervisorConfigurationRegister::DC_MASK
        );

        // RAZ/WI debug register read zeroes `x[xt]`; `xt == 31` (`XZR`) does not panic.
        guest_state.x[5] = 0x1234;
        expect_ok!(handle_system_instruction(
            encode_sysreg_iss(SystemRegister::OSLSR_EL1, 5, true),
            &mut hcr,
            &mut guest_state,
            &gpa,
            &mut packet,
        ));
        expect_eq!(guest_state.x[5], 0);
        expect_ok!(handle_system_instruction(
            encode_sysreg_iss(SystemRegister::OSLAR_EL1, 31, true),
            &mut hcr,
            &mut guest_state,
            &gpa,
            &mut packet,
        ));

        // `ICC_SGI1R_EL1`: read rejected; non-zero affinity rejected; `all_but_local` and
        // `target_list` populate `ZX_PKT_GUEST_VCPU_INTERRUPT`.
        expect_err!(
            handle_system_instruction(
                encode_sysreg_iss(SystemRegister::ICC_SGI1R_EL1, 2, true),
                &mut hcr,
                &mut guest_state,
                &gpa,
                &mut packet,
            ),
            Status::INVALID_ARGS
        );
        for unsupported in [1 << 16, 1 << 32, 1 << 44, 1 << 48] {
            guest_state.x[2] = unsupported; // aff1 / aff2 / rs / aff3 != 0
            expect_err!(
                handle_system_instruction(
                    encode_sysreg_iss(SystemRegister::ICC_SGI1R_EL1, 2, false),
                    &mut hcr,
                    &mut guest_state,
                    &gpa,
                    &mut packet,
                ),
                Status::NOT_SUPPORTED
            );
        }
        guest_state.vmpidr_el2 = (1 << 31) | 3;
        for (sgi_reg, expected_mask, expected_vector) in
            [((1 << 40) | (7 << 24), !(1u64 << 3), 7u8), ((5 << 24) | 0xffa5, 0x00a5, 5)]
        {
            guest_state.x[2] = sgi_reg;
            fill_packet_ff(&mut packet);
            assert_err!(
                handle_system_instruction(
                    encode_sysreg_iss(SystemRegister::ICC_SGI1R_EL1, 2, false),
                    &mut hcr,
                    &mut guest_state,
                    &gpa,
                    &mut packet,
                ),
                Status::NEXT
            );
            // SAFETY: `handle_system_instruction` returned `Err(Status::NEXT)`, so its
            // `# Safety-usable invariant` guarantees `packet` is fully initialized, and no other
            // reference to `packet` exists, satisfying `MaybeUninit::assume_init_ref`'s contract.
            let pkt = unsafe { packet.assume_init_ref() };
            expect_eq!(pkt.key, 0);
            expect_eq!(pkt.status, 0);
            expect_eq!(pkt.packet_type, zx_packet_type_t::ZX_PKT_TYPE_GUEST_VCPU);
            expect_eq!(
                read_u32(&pkt.union, 0),
                zx_packet_guest_vcpu_type_t::ZX_PKT_GUEST_VCPU_INTERRUPT as u32
            );
            expect_eq!(read_u32(&pkt.union, 4), 0);
            expect_eq!(read_u64(&pkt.union, 8), expected_mask);
            expect_eq!(pkt.union[16], expected_vector);
            expect_true!(pkt.union[17..].iter().all(|&byte| byte == 0));
        }

        // Feature ID register (`ID_AA64PFR0_EL1`) masks CSV2, AMU, MPAM, and SVE; write rejected.
        expect_err!(
            handle_system_instruction(
                encode_sysreg_iss(SystemRegister::ID_AA64PFR0_EL1, 4, false),
                &mut hcr,
                &mut guest_state,
                &gpa,
                &mut packet,
            ),
            Status::INVALID_ARGS
        );
        guest_state.x[4] = u64::MAX;
        expect_ok!(handle_system_instruction(
            encode_sysreg_iss(SystemRegister::ID_AA64PFR0_EL1, 4, true),
            &mut hcr,
            &mut guest_state,
            &gpa,
            &mut packet,
        ));
        let pfr0 = ProcessorFeatureRegister0::from(guest_state.x[4]);
        expect_eq!(pfr0.csv2() as u8, IdAa64Pfr0Csv2::None as u8);
        expect_eq!(pfr0.amu() as u8, IdAa64Pfr0Amu::None as u8);
        expect_eq!(pfr0.mpam() as u8, IdAa64Pfr0Mpam::None as u8);
        expect_eq!(pfr0.sve() as u8, IdAa64Pfr0Sve::None as u8);

        guest_state.x[4] = u64::MAX;
        expect_ok!(handle_system_instruction(
            encode_sysreg_iss(SystemRegister::ID_AA64PFR1_EL1, 4, true),
            &mut hcr,
            &mut guest_state,
            &gpa,
            &mut packet,
        ));
        let pfr1 = ProcessorFeatureRegister1::from(guest_state.x[4]);
        expect_eq!(pfr1.mtex() as u8, IdAa64Pfr1El1Mtex::None as u8);
        expect_eq!(pfr1.the() as u8, IdAa64Pfr1El1The::None as u8);
        expect_eq!(pfr1.gcs() as u8, IdAa64Pfr1El1Gcs::None as u8);
        expect_eq!(pfr1.mte_frac() as u8, IdAa64Pfr1El1MteFrac::None as u8);
        expect_eq!(pfr1.csv2_frac() as u8, IdAa64Pfr1El1Csv2Frac::None as u8);
        expect_eq!(pfr1.sme() as u8, IdAa64Pfr1El1Sme::None as u8);
        expect_eq!(pfr1.mte() as u8, IdAa64Pfr1El1Mte::None as u8);

        guest_state.x[4] = u64::MAX;
        expect_ok!(handle_system_instruction(
            encode_sysreg_iss(SystemRegister::ID_AA64ISAR1_EL1, 4, true),
            &mut hcr,
            &mut guest_state,
            &gpa,
            &mut packet,
        ));
        let isar1 = InstructionSetAttributeRegister1::from(guest_state.x[4]);
        expect_eq!(isar1.gpi() as u8, IdAa64IsaR1Gpi::None as u8);
        expect_eq!(isar1.gpa() as u8, IdAa64IsaR1Gpa::None as u8);
        expect_eq!(isar1.api() as u8, IdAa64IsaR1Pauth::None as u8);
        expect_eq!(isar1.apa() as u8, IdAa64IsaR1Pauth::None as u8);

        guest_state.x[4] = u64::MAX;
        expect_ok!(handle_system_instruction(
            encode_sysreg_iss(SystemRegister::ID_AA64ISAR2_EL1, 4, true),
            &mut hcr,
            &mut guest_state,
            &gpa,
            &mut packet,
        ));
        let isar2 = InstructionSetAttributeRegister2::from(guest_state.x[4]);
        expect_eq!(isar2.pac_frac() as u8, IdAa64IsaR2PacFrac::None as u8);
        expect_eq!(isar2.apa3() as u8, IdAa64IsaR2Apa3::None as u8);
        expect_eq!(isar2.gpa3() as u8, IdAa64IsaR2Gpa3::None as u8);

        // Unassigned Group 3 ID register (`Op0=3, Op1=0, CRn=0, CRm=3, Op2=7`) reads as zero.
        let group3_raz = SystemRegister(0xc000 | (7 << 11) | 3);
        guest_state.x[6] = 0xfeed_face;
        expect_ok!(handle_system_instruction(
            encode_sysreg_iss(group3_raz, 6, true),
            &mut hcr,
            &mut guest_state,
            &gpa,
            &mut packet,
        ));
        expect_eq!(guest_state.x[6], 0);

        // Unhandled non-Group-3 system register (`Op0=3, Op1=0, CRn=1, CRm=0, Op2=0`) fails.
        let unhandled_sysreg = SystemRegister(0xc000 | (1 << 4));
        expect_err!(
            handle_system_instruction(
                encode_sysreg_iss(unhandled_sysreg, 6, true),
                &mut hcr,
                &mut guest_state,
                &gpa,
                &mut packet,
            ),
            Status::NOT_SUPPORTED
        );

        // `DC_CSW` and `DC_ISW` leave `hcr` unchanged when `SCTLR_EL1.M | C` are both enabled.
        hcr = 0;
        guest_state.system_state.sctlr_el1 =
            SystemControlRegisterEl1::M_MASK | SystemControlRegisterEl1::C_MASK;
        guest_state.x[1] = 1 << 4;
        for dc_reg in [SystemRegister::DC_CSW, SystemRegister::DC_ISW] {
            expect_ok!(handle_system_instruction(
                encode_sysreg_iss(dc_reg, 1, false),
                &mut hcr,
                &mut guest_state,
                &gpa,
                &mut packet,
            ));
            expect_eq!(hcr, 0);
        }
    }

    /// Verifies `handle_data_abort` for `ZX_GUEST_TRAP_MEM` and `ZX_GUEST_TRAP_BELL` traps.
    #[test]
    fn data_abort_mem_and_bell_traps() {
        let gpa = GuestPhysicalAspace::default();
        stack_pin_init!(let traps = TrapMap::new());
        let (port_handle, _) = unwrap_ok!(PortDispatcher::create(0));
        let port = port_handle.dispatcher();

        expect_ok!(traps.insert_trap(ZX_GUEST_TRAP_MEM, 0x1000, 0x1000, None, 0x11));
        expect_ok!(traps.insert_trap(ZX_GUEST_TRAP_BELL, 0x3000, 0x1000, Some(port.clone()), 0x22));
        expect_ok!(traps.insert_trap(ZX_GUEST_TRAP_BELL, 0x5000, 0x1000, None, 0x33));

        let mut guest_state = boxed_guest_state!();
        let mut packet = MaybeUninit::<zx_port_packet_t>::uninit();

        // 4-byte MMIO store from `x7` at IPA `0x1000 + 0x248`.
        guest_state.hpfar_el2 = 0x1000;
        guest_state.far_el2 = 0xffff_0000_0000_0248;
        guest_state.x[7] = 0x89ab_cdef;
        let store_iss = (1 << 24) | (2 << 22) | (7 << 16) | (1 << 6);
        fill_packet_ff(&mut packet);
        assert_err!(
            handle_data_abort(store_iss, &mut guest_state, &gpa, &traps, &mut packet),
            Status::NEXT
        );
        // SAFETY: `guest_state.hpfar_el2` (`0x1000`) already matches the `ZX_GUEST_TRAP_MEM` trap
        // in `traps` on entry and `handle_data_abort` returned `Err(Status::NEXT)`, so its
        // `# Safety-usable invariant` guarantees `packet` is fully initialized, and no other
        // reference to `packet` exists, satisfying `MaybeUninit::assume_init_ref`'s contract.
        let pkt = unsafe { packet.assume_init_ref() };
        expect_eq!(pkt.key, 0x11);
        expect_eq!(pkt.status, 0);
        expect_eq!(pkt.packet_type, zx_packet_type_t::ZX_PKT_TYPE_GUEST_MEM);
        expect_eq!(read_u64(&pkt.union, 0), 0x1248);
        expect_eq!(pkt.union[8], 4);
        expect_eq!(pkt.union[9], 0);
        expect_eq!(pkt.union[10], 7);
        expect_eq!(pkt.union[11], 0);
        expect_eq!(read_u64(&pkt.union, 16), 0x89ab_cdef);

        // 2-byte sign-extending MMIO load into `x9` zero-fills `data` and all padding even when
        // `packet` holds stale bytes from a previous exit.
        fill_packet_ff(&mut packet);
        let mem_load_iss = (1 << 24) | (1 << 22) | (1 << 21) | (9 << 16);
        assert_err!(
            handle_data_abort(mem_load_iss, &mut guest_state, &gpa, &traps, &mut packet),
            Status::NEXT
        );
        // SAFETY: `guest_state.hpfar_el2` (`0x1000`) already matches the `ZX_GUEST_TRAP_MEM` trap
        // in `traps` on entry and `handle_data_abort` returned `Err(Status::NEXT)`, so its
        // `# Safety-usable invariant` guarantees `packet` is fully initialized, and no other
        // reference to `packet` exists, satisfying `MaybeUninit::assume_init_ref`'s contract.
        let pkt = unsafe { packet.assume_init_ref() };
        expect_eq!(pkt.key, 0x11);
        expect_eq!(pkt.status, 0);
        expect_eq!(pkt.packet_type, zx_packet_type_t::ZX_PKT_TYPE_GUEST_MEM);
        expect_eq!(read_u64(&pkt.union, 0), 0x1248);
        expect_eq!(pkt.union[8], 2);
        expect_eq!(pkt.union[9], 1);
        expect_eq!(pkt.union[10], 9);
        expect_eq!(pkt.union[11], 1);
        expect_true!(pkt.union[12..].iter().all(|&byte| byte == 0));

        // Invalid `ISV == 0` syndrome on `ZX_GUEST_TRAP_MEM` returns `Status::IO_DATA_INTEGRITY`.
        expect_err!(
            handle_data_abort(0, &mut guest_state, &gpa, &traps, &mut packet),
            Status::IO_DATA_INTEGRITY
        );

        // Bell trap rejects reads (`Status::NOT_SUPPORTED`), rejects bells without a port
        // (`Status::BAD_STATE`), and queues valid zero-padded writes onto `port`.
        guest_state.hpfar_el2 = 0x3000;
        guest_state.far_el2 = 0x18;
        let load_iss = 1 << 24;
        expect_err!(
            handle_data_abort(load_iss, &mut guest_state, &gpa, &traps, &mut packet),
            Status::NOT_SUPPORTED
        );
        fill_packet_ff(&mut packet);
        assert_ok!(handle_data_abort(store_iss, &mut guest_state, &gpa, &traps, &mut packet));
        // SAFETY: `guest_state.hpfar_el2` (`0x3000`) already matches the `ZX_GUEST_TRAP_BELL` trap
        // in `traps` on entry and `handle_data_abort` returned `Ok(())`, so its
        // `# Safety-usable invariant` guarantees `packet` is fully initialized, and no other
        // reference to `packet` exists, satisfying `MaybeUninit::assume_init_ref`'s contract.
        let pkt = unsafe { packet.assume_init_ref() };
        expect_eq!(pkt.key, 0x22);
        expect_eq!(pkt.status, 0);
        expect_eq!(pkt.packet_type, zx_packet_type_t::ZX_PKT_TYPE_GUEST_BELL);
        expect_eq!(read_u64(&pkt.union, 0), 0x3018);
        expect_true!(pkt.union[8..].iter().all(|&byte| byte == 0));
        expect_ok!(port.cancel_key(0x22));

        guest_state.hpfar_el2 = 0x5000;
        expect_err!(
            handle_data_abort(store_iss, &mut guest_state, &gpa, &traps, &mut packet),
            Status::BAD_STATE
        );
    }

    /// Verifies stage-2 abort page faulting and set/way cache maintenance.
    #[test]
    fn stage2_abort_and_cache_maintenance() {
        // Stage-2 TLB invalidation during `GuestPhysicalAspace` destruction (`arm64_el2_tlbi_vmid`)
        // requires EL2 with `FEAT_VHE`.
        if !hypervisor_supported() {
            return true;
        }

        let mut guest_state = boxed_guest_state!();
        let gpa = unwrap_ok!(GuestPhysicalAspace::create());
        // SAFETY:
        // - By `GuestPhysicalAspace::create`'s safety-usable invariant, `gpa` exclusively owns a
        //   freshly initialized, undestroyed guest (`ARCH_ASPACE_FLAG_GUEST`) `ArchVmAspace` with
        //   no mappings installed and no concurrent operations.
        // - By `hypervisor_supported()`'s safety-usable invariant, the kernel is executing at EL2
        //   with `FEAT_VHE` enabled.
        // - `1` is non-zero and fits within the 8-bit hardware VMID width.
        // - By type encapsulation, no safe API can attach or enter a `Vcpu` on a standalone
        //   `GuestPhysicalAspace`, so `gpa` is never entered with `HCR_EL2.VM == 1`.
        unsafe {
            gpa.arch_aspace().arch_set_asid(1);
        }

        let cached_vmo = unwrap_ok!(create_vmo(page::SIZE));
        // Write a non-zero sentinel with descriptor bits `0b11` and an unmapped physical address so
        // `DC_CISW` fails immediately if `clean_invalidate_cache` misinterprets an L3 page entry
        // as a table descriptor.
        expect_ok!(cached_vmo.write(0, &u64::MAX.to_ne_bytes()));
        expect_ok!(create_mapping(&gpa.root_vmar(), cached_vmo, 0, MMU_FLAGS));

        let uncached_vmo = unwrap_ok!(create_vmo(page::SIZE));
        // SAFETY: `uncached_vmo` was just created with no existing mappings or children, and all
        // future mappings of `uncached_vmo` use this `ZX_CACHE_POLICY_UNCACHED` policy (it is
        // mapped only once below into the test `gpa` with no cached aliases), satisfying
        // `VmObjectPaged::set_mapping_cache_policy`'s `# Safety` contract.
        expect_ok!(unsafe {
            uncached_vmo.set_mapping_cache_policy(ZX_CACHE_POLICY_UNCACHED as ArchMmuFlags)
        });
        expect_ok!(create_mapping(
            &gpa.root_vmar(),
            uncached_vmo,
            page::SIZE,
            ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_PERM_WRITE,
        ));

        // Map a 2 MiB contiguous block at `0x20_0000` so `DC_CISW` exercises
        // `MMU_PTE_L012_DESCRIPTOR_BLOCK` and contiguous-run cache coalescing.
        const TWO_MIB: usize = 2 * 1024 * 1024;
        let block_vmo =
            unwrap_ok!(VmObjectPaged::create_contiguous(pmm::ALLOC_FLAG_ANY, TWO_MIB as u64, 21));
        let block_mapping = unwrap_ok!(gpa.root_vmar().create_vm_mapping_no_overwrite(
            TWO_MIB,
            TWO_MIB,
            0,
            vmar_flag::SPECIFIC,
            VmObjectPaged::into_vm_object(block_vmo),
            0,
            MMU_FLAGS,
        ));
        expect_ok!(block_mapping.mapping.map_range(0, TWO_MIB, true, false));

        // Invalid `ISS` (e.g. synchronous external fault) rejected before consulting `gpa`.
        expect_err!(handle_instruction_abort(0b01_0000, &guest_state, &gpa), Status::NOT_SUPPORTED);

        // Instruction abort faults in mapped cached page at `0x0` and rejects unmapped IPA.
        guest_state.hpfar_el2 = 0x10_0000;
        expect_err!(handle_instruction_abort(0b00_0100, &guest_state, &gpa), Status::NOT_FOUND);
        guest_state.hpfar_el2 = 0;
        expect_ok!(handle_instruction_abort(0b00_0100, &guest_state, &gpa));

        // Data abort with no matching trap faults in mapped uncached page at `page::SIZE`.
        stack_pin_init!(let traps = TrapMap::new());
        let mut packet = MaybeUninit::<zx_port_packet_t>::uninit();
        expect_err!(
            handle_data_abort(0b01_0000, &mut guest_state, &gpa, &traps, &mut packet),
            Status::NOT_SUPPORTED
        );
        guest_state.hpfar_el2 = 0x10_0000;
        expect_err!(
            handle_data_abort(0b00_0100, &mut guest_state, &gpa, &traps, &mut packet),
            Status::NOT_FOUND
        );
        guest_state.hpfar_el2 = page::SIZE as u64;
        expect_ok!(handle_data_abort(0b00_0100, &mut guest_state, &gpa, &traps, &mut packet));

        // `DC_CISW` with `set_way == 0` walks `gpa` under its lock (cleaning normal memory at
        // `0x0` and the 2 MiB block at `0x20_0000`, and skipping uncached memory at `page::SIZE`)
        // and invalidates the instruction cache.
        let mut hcr = 0;
        guest_state.x[0] = 0;
        expect_ok!(handle_system_instruction(
            encode_sysreg_iss(SystemRegister::DC_CISW, 0, false),
            &mut hcr,
            &mut guest_state,
            &gpa,
            &mut packet,
        ));
        expect_eq!(
            hcr,
            HypervisorConfigurationRegister::TVM_MASK | HypervisorConfigurationRegister::DC_MASK
        );
    }
}
