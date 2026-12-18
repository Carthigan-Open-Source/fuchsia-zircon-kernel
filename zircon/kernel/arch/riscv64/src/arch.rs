// Copyright 2023 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! RISC-V 64 architectural initialization, control registers, and CPU lifecycle management.

use core::sync::atomic::{Ordering, compiler_fence};
use debug::dprintf;
use phys_handoff::ArchHandoff;

#[allow(dead_code)]
const LOCAL_TRACE: u32 = 0;

// RISC-V CSR constants.
const RISCV64_CSR_SMODE_BITS: u16 = 1 << 8;

const RISCV64_CSR_CYCLE: u16 = 0xc00;
pub const RISCV64_CSR_TIME: u16 = 0xc01;
const RISCV64_CSR_INSRET: u16 = 0xc02;
const RISCV64_CSR_CYCLEH: u16 = 0xc80;
const RISCV64_CSR_TIMEH: u16 = 0xc81;
const RISCV64_CSR_INSRETH: u16 = 0xc82;

pub const RISCV64_CSR_SSTATUS: u16 = RISCV64_CSR_SMODE_BITS;
pub const RISCV64_CSR_SIE: u16 = 0x004 | RISCV64_CSR_SMODE_BITS;
const RISCV64_CSR_STVEC: u16 = 0x005 | RISCV64_CSR_SMODE_BITS;
const RISCV64_CSR_SCOUNTEREN: u16 = 0x006 | RISCV64_CSR_SMODE_BITS;
const RISCV64_CSR_SENVCFG: u16 = 0x00a | RISCV64_CSR_SMODE_BITS;
const RISCV64_CSR_SSCRATCH: u16 = 0x040 | RISCV64_CSR_SMODE_BITS;
const RISCV64_CSR_SEPC: u16 = 0x041 | RISCV64_CSR_SMODE_BITS;
const RISCV64_CSR_SCAUSE: u16 = 0x042 | RISCV64_CSR_SMODE_BITS;
pub const RISCV64_CSR_STVAL: u16 = 0x043 | RISCV64_CSR_SMODE_BITS;
const RISCV64_CSR_SIP: u16 = 0x044 | RISCV64_CSR_SMODE_BITS;
pub const RISCV64_CSR_STIMECMP: u16 = 0x04d | RISCV64_CSR_SMODE_BITS;
pub const RISCV64_CSR_SATP: u16 = 0x080 | RISCV64_CSR_SMODE_BITS;
pub const RISCV64_CSR_VLENB: u16 = 0xc22;

const RISCV64_CSR_SSTATUS_SIE: u64 = 1 << 1;
pub const RISCV64_CSR_SSTATUS_SPIE: u64 = 1 << 5;
const RISCV64_CSR_SSTATUS_UBE: u64 = 1 << 6;
pub const RISCV64_CSR_SSTATUS_SPP: u64 = 1 << 8;
pub const RISCV64_CSR_SSTATUS_VS_SHIFT: u64 = 9;
pub const RISCV64_CSR_SSTATUS_VS_MASK: u64 = 3 << 9;
const RISCV64_CSR_SSTATUS_VS_OFF: u64 = 0;
pub const RISCV64_CSR_SSTATUS_VS_INITIAL: u64 = 1 << 9;
pub const RISCV64_CSR_SSTATUS_VS_CLEAN: u64 = 2 << 9;
const RISCV64_CSR_SSTATUS_VS_DIRTY: u64 = 3 << 9;
pub const RISCV64_CSR_SSTATUS_FS_SHIFT: u64 = 13;
pub const RISCV64_CSR_SSTATUS_FS_MASK: u64 = 3 << 13;
const RISCV64_CSR_SSTATUS_FS_OFF: u64 = 0;
pub const RISCV64_CSR_SSTATUS_FS_INITIAL: u64 = 1 << 13;
pub const RISCV64_CSR_SSTATUS_FS_CLEAN: u64 = 2 << 13;
const RISCV64_CSR_SSTATUS_FS_DIRTY: u64 = 3 << 13;
const RISCV64_CSR_SSTATUS_SUM: u64 = 1 << 18;
const RISCV64_CSR_SSTATUS_MXR: u64 = 1 << 19;
const RISCV64_CSR_SSTATUS_UXL_MASK: u64 = 3 << 32;
const RISCV64_CSR_SSTATUS_UXL_32BIT: u64 = 1 << 32;
pub const RISCV64_CSR_SSTATUS_UXL_64BIT: u64 = 2 << 32;
const RISCV64_CSR_SSTATUS_UXL_128BIT: u64 = 3 << 32;
pub const RISCV64_CSR_SSTATUS_SD: u64 = 1 << 63;

pub const RISCV64_CSR_VTYPE_VILL: u64 = 1 << 63;

// Match the subset of CSR constants shared with assembly and C++ in `<arch/riscv64.h>`.
zr::static_assert!(RISCV64_CSR_SMODE_BITS as u32 == riscv64_asm_bindings::RISCV64_CSR_SMODE_BITS);
zr::static_assert!(RISCV64_CSR_SSTATUS as u32 == riscv64_asm_bindings::RISCV64_CSR_SSTATUS);
zr::static_assert!(RISCV64_CSR_SSCRATCH as u32 == riscv64_asm_bindings::RISCV64_CSR_SSCRATCH);
zr::static_assert!(RISCV64_CSR_SSTATUS_SIE == riscv64_asm_bindings::RISCV64_CSR_SSTATUS_SIE as u64);
zr::static_assert!(
    RISCV64_CSR_SSTATUS_VS_CLEAN == riscv64_asm_bindings::RISCV64_CSR_SSTATUS_VS_CLEAN as u64
);
zr::static_assert!(
    RISCV64_CSR_SSTATUS_VS_DIRTY == riscv64_asm_bindings::RISCV64_CSR_SSTATUS_VS_DIRTY as u64
);
zr::static_assert!(
    RISCV64_CSR_SSTATUS_FS_CLEAN == riscv64_asm_bindings::RISCV64_CSR_SSTATUS_FS_CLEAN as u64
);
zr::static_assert!(
    RISCV64_CSR_SSTATUS_FS_DIRTY == riscv64_asm_bindings::RISCV64_CSR_SSTATUS_FS_DIRTY as u64
);
zr::static_assert!(RISCV64_CSR_SSTATUS_SUM == riscv64_asm_bindings::RISCV64_CSR_SSTATUS_SUM as u64);
// Bindgen emits `1ul << 63` as `i64::MIN`; compare its bit pattern via `cast_unsigned()`.
zr::static_assert!(
    RISCV64_CSR_VTYPE_VILL == riscv64_asm_bindings::RISCV64_CSR_VTYPE_VILL.cast_unsigned()
);

const RISCV64_CSR_SIE_SSIE: u64 = 1 << 1;
pub const RISCV64_CSR_SIE_STIE: u64 = 1 << 5;
const RISCV64_CSR_SIE_SEIE: u64 = 1 << 9;

pub const RISCV64_CSR_SIP_SSIP: u64 = 1 << 1;
const RISCV64_CSR_SIP_STIP: u64 = 1 << 5;
const RISCV64_CSR_SIP_SEIP: u64 = 1 << 9;

const RISCV64_CSR_SCOUNTEREN_CY: u64 = 1 << 0;
const RISCV64_CSR_SCOUNTEREN_TM: u64 = 1 << 1;
const RISCV64_CSR_SCOUNTEREN_IR: u64 = 1 << 2;

const RISCV64_CSR_SENVCFG_FIOM: u64 = 1 << 0;
const RISCV64_CSR_SENVCFG_CBIE_MASK: u64 = 3 << 4;
const RISCV64_CSR_SENVCFG_CBIE_ILLEGAL: u64 = 0 << 4;
const RISCV64_CSR_SENVCFG_CBIE_FLUSH: u64 = 1 << 4;
const RISCV64_CSR_SENVCFG_CBIE_INVAL: u64 = 3 << 4;
const RISCV64_CSR_SENVCFG_CBCFE: u64 = 1 << 6;
const RISCV64_CSR_SENVCFG_CBZE: u64 = 1 << 7;

unsafe extern "C" {
    fn Riscv64ExceptionEntry();
}

/// Writes `val` into CSR `CSR`.
///
/// # Safety
/// Caller must ensure that writing `val` to `CSR` is valid for the current processor state.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub unsafe fn riscv64_csr_write<const CSR: u16>(val: u64) {
    // SAFETY: Assembly instruction csrw writes register val to CSR constant.
    // Omit `nomem` so this serves as a compiler barrier for control registers.
    unsafe {
        core::arch::asm!(
            "csrw {csr}, {val}",
            csr = const CSR,
            val = in(reg) val,
            options(nostack),
        );
    }
}

/// Reads the current value of CSR `CSR`.
///
/// # Safety
/// Caller must ensure reading `CSR` is valid for the current processor state.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub unsafe fn riscv64_csr_read<const CSR: u16>() -> u64 {
    let val: u64;
    // SAFETY: Assembly instruction csrr reads CSR constant into register val.
    // Omit `nomem` so CSR reads maintain ordering against memory operations.
    unsafe {
        core::arch::asm!(
            "csrr {val}, {csr}",
            csr = const CSR,
            val = out(reg) val,
            options(nostack),
        );
    }
    val
}

/// Sets bits specified by `val` in CSR `CSR`.
///
/// # Safety
/// Caller must ensure setting `val` in `CSR` is valid.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub unsafe fn riscv64_csr_set<const CSR: u16>(val: u64) {
    // SAFETY: Assembly instruction csrs sets bits in CSR constant.
    // Omit `nomem` so this serves as a compiler barrier.
    unsafe {
        core::arch::asm!(
            "csrs {csr}, {val}",
            csr = const CSR,
            val = in(reg) val,
            options(nostack),
        );
    }
}

/// Sets bits specified by the 5-bit immediate `IMM` in CSR `CSR`.
///
/// # Safety
///
/// Caller must ensure setting the bits in `IMM` in `CSR` is valid for the current processor state.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub unsafe fn riscv64_csr_set_imm<const CSR: u16, const IMM: u8>() {
    const { assert!(IMM < 32) };
    // SAFETY: `IMM < 32` is enforced at compile time, so `csrsi` encodes a valid 5-bit immediate
    // and sets those bits in `CSR`. Caller guarantees setting them is valid for the current
    // processor state. Omit `nomem` so this serves as a compiler barrier.
    unsafe {
        core::arch::asm!(
            "csrsi {csr}, {imm}",
            csr = const CSR,
            imm = const IMM,
            options(nostack),
        );
    }
}

/// Clears bits specified by `val` in CSR `CSR`.
///
/// # Safety
/// Caller must ensure clearing `val` in `CSR` is valid.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub unsafe fn riscv64_csr_clear<const CSR: u16>(val: u64) {
    // SAFETY: Assembly instruction csrc clears bits in CSR constant.
    // Omit `nomem` so this serves as a compiler barrier.
    unsafe {
        core::arch::asm!(
            "csrc {csr}, {val}",
            csr = const CSR,
            val = in(reg) val,
            options(nostack),
        );
    }
}

/// Clears bits specified by the 5-bit immediate `IMM` in CSR `CSR`.
///
/// # Safety
///
/// Caller must ensure clearing the bits in `IMM` in `CSR` is valid for the current processor
/// state.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub unsafe fn riscv64_csr_clear_imm<const CSR: u16, const IMM: u8>() {
    const { assert!(IMM < 32) };
    // SAFETY: `IMM < 32` is enforced at compile time, so `csrci` encodes a valid 5-bit immediate
    // and clears those bits in `CSR`. Caller guarantees clearing them is valid for the current
    // processor state. Omit `nomem` so this serves as a compiler barrier.
    unsafe {
        core::arch::asm!(
            "csrci {csr}, {imm}",
            csr = const CSR,
            imm = const IMM,
            options(nostack),
        );
    }
}

/// Clears bits specified by `val` in CSR `CSR` and returns the CSR's previous value.
///
/// # Safety
/// Caller must ensure clearing `val` in `CSR` is valid.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub unsafe fn riscv64_csr_read_clear<const CSR: u16>(val: u64) -> u64 {
    let val_out: u64;
    // SAFETY: Assembly instruction csrrc atomically reads CSR constant into register val_out and
    // clears the bits of register val in it. Omit `nomem` so this serves as a compiler barrier.
    unsafe {
        core::arch::asm!(
            "csrrc {val_out}, {csr}, {val}",
            csr = const CSR,
            val = in(reg) val,
            val_out = lateout(reg) val_out,
            options(nostack),
        );
    }
    val_out
}

/// Clears bits specified by the 5-bit immediate `IMM` in CSR `CSR` and returns the CSR's previous
/// value.
///
/// # Safety
///
/// Caller must ensure clearing the bits in `IMM` in `CSR` is valid for the current processor
/// state.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub unsafe fn riscv64_csr_read_clear_imm<const CSR: u16, const IMM: u8>() -> u64 {
    const { assert!(IMM < 32) };
    let val_out: u64;
    // SAFETY: `IMM < 32` is enforced at compile time, so `csrrci` encodes a valid 5-bit immediate,
    // atomically reads `CSR` into `val_out`, and clears those bits in `CSR`. Caller guarantees
    // clearing them is valid for the current processor state. Omit `nomem` so this serves as a
    // compiler barrier.
    unsafe {
        core::arch::asm!(
            "csrrci {val_out}, {csr}, {imm}",
            csr = const CSR,
            imm = const IMM,
            val_out = out(reg) val_out,
            options(nostack),
        );
    }
    val_out
}

/// Hint to the processor that the CPU is in a spin-wait loop.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub fn arch_yield() {
    // SAFETY: Low-level RISC-V pause instruction.
    unsafe {
        core::arch::asm!("pause", options(nostack, preserves_flags));
    }
}

// Implementation of riscv64 specific routines to disable and reenable
// local interrupts on the current CPU.

/// Query whether interrupts are disabled on the current CPU.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub fn arch_ints_disabled() -> bool {
    // SAFETY: Reading SSTATUS CSR to inspect the Supervisor Interrupt Enable (SIE) bit.
    unsafe { (riscv64_csr_read::<RISCV64_CSR_SSTATUS>() & RISCV64_CSR_SSTATUS_SIE) == 0 }
}

/// Save whether supervisor interrupts are enabled and disable them on the current CPU.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[must_use]
#[inline(always)]
pub fn arch_interrupt_save() -> bool {
    // SAFETY: Clears the Supervisor Interrupt Enable (SIE) bit in SSTATUS CSR, returning its
    // previous value.
    let old_state = unsafe {
        riscv64_csr_read_clear_imm::<RISCV64_CSR_SSTATUS, { RISCV64_CSR_SSTATUS_SIE as u8 }>()
            & RISCV64_CSR_SSTATUS_SIE
    } != 0;
    compiler_fence(Ordering::SeqCst);
    old_state
}

/// Re-enable supervisor interrupts on the current CPU if `old_state`, which
/// [`arch_interrupt_save`] returned, says they were enabled.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub fn arch_interrupt_restore(old_state: bool) {
    compiler_fence(Ordering::SeqCst);
    // SAFETY: Sets the Supervisor Interrupt Enable (SIE) bit in SSTATUS CSR if it was set when
    // `old_state` was saved, and otherwise sets no bits.
    unsafe {
        riscv64_csr_set::<RISCV64_CSR_SSTATUS>(if old_state { RISCV64_CSR_SSTATUS_SIE } else { 0 })
    };
}

/// Disable supervisor interrupts on the current CPU.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub fn arch_disable_ints() {
    // SAFETY: Clears the Supervisor Interrupt Enable (SIE) bit in SSTATUS CSR.
    unsafe { riscv64_csr_clear_imm::<RISCV64_CSR_SSTATUS, { RISCV64_CSR_SSTATUS_SIE as u8 }>() };
    compiler_fence(Ordering::SeqCst);
}

/// Enable supervisor interrupts on the current CPU.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub fn arch_enable_ints() {
    compiler_fence(Ordering::SeqCst);
    // SAFETY: Sets the Supervisor Interrupt Enable (SIE) bit in SSTATUS CSR.
    unsafe { riscv64_csr_set_imm::<RISCV64_CSR_SSTATUS, { RISCV64_CSR_SSTATUS_SIE as u8 }>() };
}

/// First code to initialize each CPU.
pub(super) fn riscv64_init_percpu() {
    // SAFETY: Sets up initial control registers (scratch, exception vector, sie, scounteren)
    // and zeros FPU state on the current CPU.
    unsafe {
        // set the top level exception handler
        riscv64_csr_write::<RISCV64_CSR_SSCRATCH>(0); // Handler expects zero.
        riscv64_csr_write::<RISCV64_CSR_STVEC>(
            (Riscv64ExceptionEntry as unsafe extern "C" fn()) as usize as u64,
        );

        // set up the default sstatus for the current cpu
        riscv64_csr_write::<RISCV64_CSR_SSTATUS>(0);

        // enable software interrupts and external interrupts, disable everything else
        riscv64_csr_write::<RISCV64_CSR_SIE>(RISCV64_CSR_SIE_SSIE | RISCV64_CSR_SIE_SEIE);

        // enable all of the counters
        riscv64_csr_write::<RISCV64_CSR_SCOUNTEREN>(
            RISCV64_CSR_SCOUNTEREN_CY | RISCV64_CSR_SCOUNTEREN_TM | RISCV64_CSR_SCOUNTEREN_IR,
        );

        // Zero out the fpu state, and set to initial
        super::fpu::riscv64_fpu_zero();
    }
}

/// Bootstraps the boot CPU as CPU 0 right after the kernel takes over from physboot, even when its
/// hardware hart ID is nonzero.
///
/// # Safety
///
/// The caller must call this once on the boot CPU with interrupts disabled during early handoff,
/// and `arch_handoff` must be non-null, properly aligned, point to the initialized
/// `ArchHandoff` populated by physboot for this hardware (including valid `Optional`
/// discriminants and accurate `cpu_features`), and remain unmodified for the duration of this
/// call.
pub(crate) unsafe fn post_handoff_bootstrap(arch_handoff: *const ArchHandoff) {
    debug_assert!(!arch_handoff.is_null());
    // SAFETY: Caller guarantees `arch_handoff` is non-null, properly aligned, initialized, and
    // unmodified for the duration of this call.
    let arch_handoff = unsafe { &*arch_handoff };
    let hart_id = arch_handoff.boot_hart_id as u32;
    riscv64_init_percpu();
    super::mp::riscv64_mp_early_init_percpu(hart_id, 0);
    // SAFETY: Caller guarantees this runs once on the boot CPU with interrupts disabled during
    // early handoff, before any other CPU or thread can read the feature globals, and that
    // `arch_handoff` is the valid `ArchHandoff` populated by physboot for this hardware.
    unsafe { super::feature::riscv64_feature_early_init(arch_handoff) };
}

/// Architecture early initialization before MMU/heap.
///
/// # Safety
///
/// Must be called once on the boot CPU with interrupts disabled after `post_handoff_bootstrap`,
/// before any secondary CPUs start.
pub unsafe fn arch_early_init() {
    super::sbi::riscv64_sbi_early_init();
    super::mmu::riscv64_mmu_early_init();
    // mark the boot cpu online
    crate::kernel::mp::set_curr_cpu_online();
}

/// Architecture pre-VM initialization.
///
/// # Safety
///
/// Must be called once on the boot CPU during early boot before VM initialization.
pub unsafe fn arch_prevm_init() {
    super::mmu::riscv64_mmu_prevm_init();
}

/// Architecture main initialization after heap/MMU are available.
///
/// # Safety
///
/// Must be called once on the boot CPU after `arch_early_init` and VM/heap initialization, before
/// secondary CPUs are booted.
pub unsafe fn arch_init() {
    // print some arch info
    dprintf!(INFO, "RISCV: Boot HART ID {}\n", super::boot_hart_id());
    dprintf!(INFO, "RISCV: Supervisor mode\n");

    super::feature::riscv64_feature_init();
    super::sbi::riscv64_sbi_init();
    super::mmu::riscv64_mmu_init();
}

/// Architecture late per-CPU initialization.
///
/// # Safety
///
/// Must be called on the target CPU after feature initialization (`arch_init`) with interrupts
/// disabled or thread migration prevented.
pub unsafe fn arch_late_init_percpu() {
    // While it would be nicer to zero out vector state - and set it to initial -
    // earlier and next to the call to do so for FPU state, that is too early for
    // vector feature bit to have been set.
    if super::feature::has_vector() {
        // SAFETY: Zeroes the vector registers on the current CPU; only reached once the
        // vector extension is known to be present.
        unsafe { super::vector::riscv64_vector_zero() };
    }

    if super::feature::has_zicbom() {
        // allow userspace to perform FLUSH and CLEAN operations, but forbid INVAL
        // SAFETY: Configures the SENVCFG cache-block bits on the current CPU.
        unsafe {
            riscv64_csr_set::<RISCV64_CSR_SENVCFG>(RISCV64_CSR_SENVCFG_CBCFE);
            riscv64_csr_clear::<RISCV64_CSR_SENVCFG>(RISCV64_CSR_SENVCFG_CBIE_MASK);
            riscv64_csr_set::<RISCV64_CSR_SENVCFG>(RISCV64_CSR_SENVCFG_CBIE_ILLEGAL);
        }
    }
    if super::feature::has_zicboz() {
        // Allow user space to perform zeroing
        // SAFETY: Configures the SENVCFG cache-block-zero enable on the current CPU.
        unsafe { riscv64_csr_set::<RISCV64_CSR_SENVCFG>(RISCV64_CSR_SENVCFG_CBZE) };
    }

    // per cpu on each secondary (and the boot cpu a second time)
    crate::kernel::mp::set_curr_cpu_online();
}

/// Places the CPU in a low-power idle state waiting for an interrupt.
///
/// # Safety
///
/// Caller upholds the idle-thread, interrupt-disabled, and preempt-disabled invariants.
pub unsafe extern "C" fn arch_enter_idle_state() {
    // SAFETY: WFI puts the CPU in low power wait-for-interrupt state.
    // Omit `nomem` so this serves as a compiler barrier against memory reordering across idle.
    unsafe {
        core::arch::asm!("wfi", options(nostack));
    }
}

#[cfg(ktest)]
/// Tests for RISC-V 64 architectural initialization and CSRs.
#[unittest::suite(name = "riscv64_arch")]
mod tests {
    use unittest::assert_eq;

    /// Test RISC-V CSR constant values.
    #[test]
    fn test_csr_constants() {
        assert_eq!(RISCV64_CSR_SSTATUS, 0x100);
        assert_eq!(RISCV64_CSR_SIE, 0x104);
        assert_eq!(RISCV64_CSR_STVEC, 0x105);
        assert_eq!(RISCV64_CSR_SCOUNTEREN, 0x106);
        assert_eq!(RISCV64_CSR_SENVCFG, 0x10a);
        assert_eq!(RISCV64_CSR_SSCRATCH, 0x140);
        assert_eq!(RISCV64_CSR_SEPC, 0x141);
        assert_eq!(RISCV64_CSR_SCAUSE, 0x142);
        assert_eq!(RISCV64_CSR_STVAL, 0x143);
        assert_eq!(RISCV64_CSR_SIP, 0x144);
        assert_eq!(RISCV64_CSR_STIMECMP, 0x14d);
        assert_eq!(RISCV64_CSR_SATP, 0x180);
    }
}
