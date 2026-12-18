// Copyright 2023 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Restricted execution mode state management, transitions, and register handling for RISC-V 64.

use super::vm::is_user_accessible;
use core::mem::{align_of, offset_of, size_of};
use debug::ltracef;
use zx_status::Status;
use zx_types::{zx_restricted_state_t, zx_thread_state_general_regs_t};

const LOCAL_TRACE: u32 = 0;

/// Architecture-specific saved normal mode state for riscv64.
///
/// riscv64 has no extra normal mode state to save across restricted mode entry. This type is only
/// used from Rust and has no C++ counterpart.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ArchSavedNormalState {}

#[inline(always)]
fn ints_disabled() -> bool {
    super::arch::arch_ints_disabled()
}

/// Returns the HART ID of the currently executing hardware thread.
#[inline(always)]
pub fn curr_hart_id() -> u32 {
    super::mp::riscv64_curr_hart_id()
}

/// Returns the HART ID of the boot hardware thread.
#[inline(always)]
pub fn boot_hart_id() -> u32 {
    super::mp::riscv64_boot_hart_id()
}

#[inline(always)]
fn get_sstatus_fp_v() -> u64 {
    // SAFETY: reading `sstatus` has no side effects and cannot fault; only the
    // FS and VS fields are kept.
    unsafe {
        super::arch::riscv64_csr_read::<{ super::arch::RISCV64_CSR_SSTATUS }>()
            & (super::arch::RISCV64_CSR_SSTATUS_FS_MASK | super::arch::RISCV64_CSR_SSTATUS_VS_MASK)
    }
}

/// Architectural interrupt/trap frame holding registers saved on entering the kernel via
/// architectural exception (`RISCV64_IFRAME_*` in `<arch/regs.h>`).
#[repr(C, align(16))]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Iframe {
    pub status: u64,
    pub regs: zx_thread_state_general_regs_t,
}

/// Registers saved on entering the kernel via syscall.
pub type SyscallRegs = Iframe;

zr::static_assert!(size_of::<Iframe>().is_multiple_of(16));
zr::static_assert!(size_of::<Iframe>() == riscv64_asm_bindings::RISCV64_IFRAME_SIZE as usize);
zr::static_assert!(align_of::<Iframe>() == riscv64_asm_bindings::RISCV64_IFRAME_ALIGN as usize);
zr::static_assert!(
    offset_of!(Iframe, status) == riscv64_asm_bindings::RISCV64_IFRAME_OFFSET_STATUS as usize
);
zr::static_assert!(
    offset_of!(Iframe, regs.pc) == riscv64_asm_bindings::RISCV64_IFRAME_OFFSET_PC as usize
);
zr::static_assert!(
    offset_of!(Iframe, regs.ra) == riscv64_asm_bindings::RISCV64_IFRAME_OFFSET_RA as usize
);
zr::static_assert!(
    offset_of!(Iframe, regs.sp) == riscv64_asm_bindings::RISCV64_IFRAME_OFFSET_SP as usize
);
zr::static_assert!(
    offset_of!(Iframe, regs.gp) == riscv64_asm_bindings::RISCV64_IFRAME_OFFSET_GP as usize
);
zr::static_assert!(
    offset_of!(Iframe, regs.tp) == riscv64_asm_bindings::RISCV64_IFRAME_OFFSET_TP as usize
);
zr::static_assert!(
    offset_of!(Iframe, regs.t0) == riscv64_asm_bindings::RISCV64_IFRAME_OFFSET_T0 as usize
);
zr::static_assert!(
    offset_of!(Iframe, regs.t1) == riscv64_asm_bindings::RISCV64_IFRAME_OFFSET_T1 as usize
);
zr::static_assert!(
    offset_of!(Iframe, regs.t2) == riscv64_asm_bindings::RISCV64_IFRAME_OFFSET_T2 as usize
);
zr::static_assert!(
    offset_of!(Iframe, regs.s0) == riscv64_asm_bindings::RISCV64_IFRAME_OFFSET_S0 as usize
);
zr::static_assert!(
    offset_of!(Iframe, regs.s1) == riscv64_asm_bindings::RISCV64_IFRAME_OFFSET_S1 as usize
);
zr::static_assert!(
    offset_of!(Iframe, regs.a0) == riscv64_asm_bindings::RISCV64_IFRAME_OFFSET_A0 as usize
);
zr::static_assert!(
    offset_of!(Iframe, regs.a1) == riscv64_asm_bindings::RISCV64_IFRAME_OFFSET_A1 as usize
);
zr::static_assert!(
    offset_of!(Iframe, regs.a2) == riscv64_asm_bindings::RISCV64_IFRAME_OFFSET_A2 as usize
);
zr::static_assert!(
    offset_of!(Iframe, regs.a3) == riscv64_asm_bindings::RISCV64_IFRAME_OFFSET_A3 as usize
);
zr::static_assert!(
    offset_of!(Iframe, regs.a4) == riscv64_asm_bindings::RISCV64_IFRAME_OFFSET_A4 as usize
);
zr::static_assert!(
    offset_of!(Iframe, regs.a5) == riscv64_asm_bindings::RISCV64_IFRAME_OFFSET_A5 as usize
);
zr::static_assert!(
    offset_of!(Iframe, regs.a6) == riscv64_asm_bindings::RISCV64_IFRAME_OFFSET_A6 as usize
);
zr::static_assert!(
    offset_of!(Iframe, regs.a7) == riscv64_asm_bindings::RISCV64_IFRAME_OFFSET_A7 as usize
);
zr::static_assert!(
    offset_of!(Iframe, regs.s2) == riscv64_asm_bindings::RISCV64_IFRAME_OFFSET_S2 as usize
);
zr::static_assert!(
    offset_of!(Iframe, regs.s3) == riscv64_asm_bindings::RISCV64_IFRAME_OFFSET_S3 as usize
);
zr::static_assert!(
    offset_of!(Iframe, regs.s4) == riscv64_asm_bindings::RISCV64_IFRAME_OFFSET_S4 as usize
);
zr::static_assert!(
    offset_of!(Iframe, regs.s5) == riscv64_asm_bindings::RISCV64_IFRAME_OFFSET_S5 as usize
);
zr::static_assert!(
    offset_of!(Iframe, regs.s6) == riscv64_asm_bindings::RISCV64_IFRAME_OFFSET_S6 as usize
);
zr::static_assert!(
    offset_of!(Iframe, regs.s7) == riscv64_asm_bindings::RISCV64_IFRAME_OFFSET_S7 as usize
);
zr::static_assert!(
    offset_of!(Iframe, regs.s8) == riscv64_asm_bindings::RISCV64_IFRAME_OFFSET_S8 as usize
);
zr::static_assert!(
    offset_of!(Iframe, regs.s9) == riscv64_asm_bindings::RISCV64_IFRAME_OFFSET_S9 as usize
);
zr::static_assert!(
    offset_of!(Iframe, regs.s10) == riscv64_asm_bindings::RISCV64_IFRAME_OFFSET_S10 as usize
);
zr::static_assert!(
    offset_of!(Iframe, regs.s11) == riscv64_asm_bindings::RISCV64_IFRAME_OFFSET_S11 as usize
);
zr::static_assert!(
    offset_of!(Iframe, regs.t3) == riscv64_asm_bindings::RISCV64_IFRAME_OFFSET_T3 as usize
);
zr::static_assert!(
    offset_of!(Iframe, regs.t4) == riscv64_asm_bindings::RISCV64_IFRAME_OFFSET_T4 as usize
);
zr::static_assert!(
    offset_of!(Iframe, regs.t5) == riscv64_asm_bindings::RISCV64_IFRAME_OFFSET_T5 as usize
);
zr::static_assert!(
    offset_of!(Iframe, regs.t6) == riscv64_asm_bindings::RISCV64_IFRAME_OFFSET_T6 as usize
);

/// Validates that register state is safe prior to restricted mode entry.
pub fn validate_state_pre_restricted_entry(state: &zx_restricted_state_t) -> Result<(), Status> {
    // Validate that PC is within userspace.
    if !is_user_accessible(state.pc as usize) {
        ltracef!("fail due to bad PC {:#x}\n", state.pc);
        return Err(Status::BAD_STATE);
    }
    Ok(())
}

/// Dump the restricted state registers for debugging.
pub fn dump(state: &zx_restricted_state_t) {
    use core::fmt::Write;
    use debug::ltrace::KernelConsoleWriter;
    let mut w = KernelConsoleWriter;
    let _ = write!(
        w,
        "PC: {:#18x}\nRA: {:#18x}\nSP: {:#18x}\nGP: {:#18x}\n\
         TP: {:#18x}\nT0: {:#18x}\nT1: {:#18x}\nT2: {:#18x}\n\
         S0: {:#18x}\nS1: {:#18x}\nA0: {:#18x}\nA1: {:#18x}\n\
         A2: {:#18x}\nA3: {:#18x}\nA4: {:#18x}\nA5: {:#18x}\n\
         A6: {:#18x}\nA7: {:#18x}\nS2: {:#18x}\nS3: {:#18x}\n\
         S4: {:#18x}\nS5: {:#18x}\nS6: {:#18x}\nS7: {:#18x}\n\
         S8: {:#18x}\nS9: {:#18x}\nS10: {:#18x}\nS11: {:#18x}\n\
         T3: {:#18x}\nT4: {:#18x}\nT5: {:#18x}\nT6: {:#18x}\n",
        state.pc,
        state.ra,
        state.sp,
        state.gp,
        state.tp,
        state.t0,
        state.t1,
        state.t2,
        state.s0,
        state.s1,
        state.a0,
        state.a1,
        state.a2,
        state.a3,
        state.a4,
        state.a5,
        state.a6,
        state.a7,
        state.s2,
        state.s3,
        state.s4,
        state.s5,
        state.s6,
        state.s7,
        state.s8,
        state.s9,
        state.s10,
        state.s11,
        state.t3,
        state.t4,
        state.t5,
        state.t6,
    );
}

pub fn save_state_pre_restricted_entry(_state: &mut ArchSavedNormalState) {}

/// Enter restricted mode with the provided state. Does not return.
pub fn enter_restricted(state: &zx_restricted_state_t) -> ! {
    debug_assert!(ints_disabled());
    // Create an iframe for restricted mode and set the status to a reasonable
    // initial value. Keep FP and V status since that register state should be
    // preserved when entering/exiting restricted mode.
    let fp_v_status = get_sstatus_fp_v();
    let iframe = Iframe {
        status: super::arch::RISCV64_CSR_SSTATUS_SPIE
            | super::arch::RISCV64_CSR_SSTATUS_UXL_64BIT
            | fp_v_status,
        regs: *state,
    };

    // Enter userspace.
    // SAFETY: Enters user space in restricted mode using constructed iframe. Does not return.
    unsafe { super::thread::arch_enter_uspace(&iframe) };
}

pub fn save_restricted_syscall_state(state: &mut zx_restricted_state_t, regs: &SyscallRegs) {
    debug_assert!(ints_disabled());
    *state = regs.regs;
}

pub fn save_restricted_iframe_state(state: &mut zx_restricted_state_t, frame: &Iframe) {
    debug_assert!(ints_disabled());
    // On riscv64, Iframe and SyscallRegs are the same type.
    save_restricted_syscall_state(state, frame);
}

/// Saves restricted mode register state during exception handling.
///
/// # Safety
///
/// The caller must ensure that:
/// - The calling thread (`current_get()`) is a live user `Thread` stopped in an exception with
///   saved user state (and any non-null `suspended_general_regs` frame valid, writable, and
///   unaliased for the duration of the call).
/// - No chain lock transaction is active on the calling CPU.
pub unsafe fn save_restricted_exception_state(state: &mut zx_restricted_state_t) {
    let mut regs = zx_thread_state_general_regs_t::default();
    // SAFETY: Caller guarantees `current_get()` is a live `Thread` stopped in an exception with
    // saved user state and no active chain lock transaction, and `regs` is a stack local disjoint
    // from the thread's state.
    let status = unsafe {
        super::debugger::arch_get_general_regs(
            crate::kernel::thread::current_get().cast(),
            &mut regs,
        )
    };
    // This will only fail if register state has not been saved, but this will always
    // have happened by this stage of exception handling.
    debug_assert!(status.is_ok());
    *state = regs;
}

/// Redirects an exception in restricted mode back to normal mode's `vector_table`.
///
/// # Safety
///
/// The caller must ensure that:
/// - The calling thread (`current_get()`) is a live user `Thread` stopped in an exception with
///   saved user state (and any non-null `suspended_general_regs` frame valid, writable, and
///   unaliased for the duration of the call).
/// - No chain lock transaction is active on the calling CPU.
pub unsafe fn redirect_restricted_exception_to_normal(
    _arch_state: &ArchSavedNormalState,
    vector_table: usize,
    context: usize,
    reason: u64,
) {
    let regs = zx_thread_state_general_regs_t {
        pc: vector_table as u64,
        a0: context as u64,
        a1: reason,
        ..Default::default()
    };
    // SAFETY: Caller guarantees `current_get()` is a live `Thread` stopped in a synchronous
    // exception with saved user state and no active chain lock transaction, and `regs` is a stack
    // local disjoint from the thread's state.
    let status = unsafe {
        super::debugger::arch_set_general_regs(crate::kernel::thread::current_get().cast(), &regs)
    };
    // This will only fail if register state has not been saved, but this will always
    // have happened by this stage of exception handling.
    debug_assert!(status.is_ok());
}

pub fn enter_full(
    _arch_state: &ArchSavedNormalState,
    vector_table: usize,
    context: usize,
    code: u64,
) -> ! {
    debug_assert!(ints_disabled());
    // Set status to a valid initial value. Keep FP and V status since that register state should be
    // preserved when entering/exiting restricted mode.
    let fp_v_status = get_sstatus_fp_v();
    let iframe = Iframe {
        status: super::arch::RISCV64_CSR_SSTATUS_SPIE
            | super::arch::RISCV64_CSR_SSTATUS_UXL_64BIT
            | fp_v_status,
        regs: zx_restricted_state_t {
            pc: vector_table as u64,
            a0: context as u64,
            a1: code,
            ..Default::default()
        },
    };

    // Enter normal mode.
    // SAFETY: Enters user space in normal mode using constructed iframe. Does not return.
    unsafe { super::thread::arch_enter_uspace(&iframe) };
}

#[cfg(ktest)]
/// Unit tests for restricted mode address validation and state preparation.
#[unittest::suite(name = "riscv64_restricted")]
mod tests {
    use super::validate_state_pre_restricted_entry;
    use unittest::assert_true;
    use zx_status::Status;
    use zx_types::zx_restricted_state_t;

    /// Test validation of PC register before entering restricted execution.
    #[test]
    fn test_validate_state_pre_restricted_entry() {
        let state = zx_restricted_state_t { pc: 0x1000, ..Default::default() };
        assert_true!(validate_state_pre_restricted_entry(&state).is_ok());

        let state_bad = zx_restricted_state_t { pc: 0xffff_ffff_8000_0000, ..Default::default() };
        assert_true!(validate_state_pre_restricted_entry(&state_bad) == Err(Status::BAD_STATE));
    }
}
