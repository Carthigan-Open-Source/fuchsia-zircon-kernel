// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Backend-agnostic x86 extended control register (XCR0) and XSAVE state management.

use zx_status::Status;

use super::local_apic::LocalApicState;
use super::regs::edx_eax;
use crate::arch_rs::x86::feature::{CpuidLeaf, X86CpuidLeafNum, get_cpuid_subleaf};
use crate::arch_rs::x86::registers::{
    X86_CR4_OSXSAVE, X86_MAX_EXTENDED_REGISTER_SIZE, X86_XSAVE_STATE_BIT_AVX,
    X86_XSAVE_STATE_BIT_SSE, X86_XSAVE_STATE_BIT_X87, extended_register_init_state,
    extended_register_init_state_from_bv, extended_register_restore_state,
    extended_register_save_state, xgetbv, xsave_supported, xsetbv,
};
use crate::arch_rs::x86::x86::x86_thread_extended_register_buffer;
use crate::kernel::thread::current_get;

/// Mask of XCR0 state components permitted for guest execution.
pub(in super::super) const GUEST_XCR0_MASK: u64 =
    X86_XSAVE_STATE_BIT_X87 | X86_XSAVE_STATE_BIT_SSE | X86_XSAVE_STATE_BIT_AVX;

const FIRST_EXTENDED_STATE_COMPONENT: u32 = 2;
const LAST_EXTENDED_STATE_COMPONENT: u32 = 9;
/// From Intel SDM Vol. 1, Section 13.4.
const XSAVE_LEGACY_REGION_SIZE: u32 = 512;
const XSAVE_HEADER_SIZE: u32 = 64;

/// The 64-byte-aligned XSAVE area of a VCPU.
#[derive(pin_init::Zeroable)]
#[repr(C, align(64))]
pub(in super::super) struct ExtendedRegisterState([u8; X86_MAX_EXTENDED_REGISTER_SIZE]);

impl ExtendedRegisterState {
    #[inline]
    fn as_ptr(&self) -> *const u8 {
        self.0.as_ptr()
    }

    #[inline]
    fn as_mut_ptr(&mut self) -> *mut u8 {
        self.0.as_mut_ptr()
    }
}

/// Initializes a new VCPU's extended register buffer and returns `Some((host_xcr0, guest_xcr0))`
/// when XSAVE is supported, or `None` otherwise.
///
/// # Safety
///
/// - `extended_register_init` must have completed on every online CPU (establishing
///   `CR4.OSXSAVE == 1` on each CPU when `xsave_supported()` is true), and CPL must be 0.
/// - `extended_register_state` must be zeroed on entry so extended state components `>= 2` enabled
///   in `guest_xcr0` start zeroed (as `extended_register_init_state_from_bv` writes only the first
///   576 bytes).
///
/// Postconditions:
///
/// - On return, `extended_register_state` holds a valid XSAVE/FXSAVE image suitable for
///   [`load_extended_registers`].
/// - When `xsave_supported()` is true, returns `Some((host_xcr0, guest_xcr0))` where `host_xcr0`
///   is the current hardware `XCR0` (a superset of `extended_register_state`'s `xcomp_bv`) and
///   `guest_xcr0 == host_xcr0 & GUEST_XCR0_MASK`; otherwise returns `None`.
pub(in super::super) unsafe fn init_extended_register_state(
    extended_register_state: &mut ExtendedRegisterState,
) -> Option<(u64, u64)> {
    if xsave_supported() {
        // SAFETY: Caller guarantees `extended_register_init` has completed on every online CPU (so
        // `CR4.OSXSAVE == 1` on each CPU whenever `xsave_supported()` is true), CPL is 0, and
        // `extended_register_state` is a zeroed, 64-byte-aligned
        // `X86_MAX_EXTENDED_REGISTER_SIZE` buffer with exclusive write access.
        unsafe {
            // Enable x87, SSE, and (if enabled in host XCR0) AVX in initial guest XCR0.
            let host_xcr0 = xgetbv(0);
            let guest_xcr0 = host_xcr0 & GUEST_XCR0_MASK;
            extended_register_init_state_from_bv(extended_register_state.as_mut_ptr(), guest_xcr0);
            Some((host_xcr0, guest_xcr0))
        }
    } else {
        // SAFETY: Caller guarantees `extended_register_init` has completed on every online CPU,
        // and `extended_register_state` is a 64-byte-aligned `X86_MAX_EXTENDED_REGISTER_SIZE`
        // buffer with exclusive write access.
        unsafe {
            extended_register_init_state(extended_register_state.as_mut_ptr());
        }
        None
    }
}

/// Saves the current host thread's extended register state and XCR0, then restores the VCPU's
/// extended register state and guest XCR0, returning `Some(host_xcr0)` when XSAVE is supported.
///
/// `guest_cr4` is evaluated lazily only when `xsave_supported()` is true.
///
/// # Safety
///
/// - Must be called by the thread of the VCPU with interrupts and preemption disabled, where
///   `current_get()` is a live, non-aliasing `Thread` whose extended register buffer is exclusively
///   accessible to the calling thread. The caller must keep interrupts and preemption continuously
///   disabled until a matching [`save_extended_registers`] call restores host `XCR0` and host
///   extended register state before re-enabling interrupts or preemption or context-switching.
/// - CPL must be 0, `CR0.EM == 0`, `CR0.TS == 0`, and `extended_register_init` must have completed
///   on every online CPU (establishing `CR4.OSXSAVE == 1` on each CPU when `xsave_supported()` is
///   true).
/// - `extended_register_state` must contain a valid XSAVE/FXSAVE image previously created by
///   [`init_extended_register_state`] or [`save_extended_registers`] (an all-zeroes buffer faults
///   `#GP(0)` on `xrstors`), and hardware `XCR0` must currently match host `XCR0` (a superset of
///   `extended_register_state`'s `xcomp_bv`).
/// - `guest_cr4` must not re-enable interrupts, block or reschedule, modify `CR0`, `CR4`, `XCR0`,
///   or extended registers, or access `extended_register_state` or the current thread's extended
///   register buffer.
///
/// Postconditions:
///
/// - On return, the calling thread's extended register buffer holds a valid host XSAVE/FXSAVE
///   image (until overwritten by a subsequent save), the hardware extended registers hold
///   `extended_register_state`'s image, and when `xsave_supported()` is true this returns
///   `Some(host_xcr0)` (the host `XCR0`, a superset of that saved image's `xcomp_bv`) while
///   hardware `XCR0` is either unchanged or narrowed to a valid subset of `host_xcr0`.
#[inline]
pub(in super::super) unsafe fn load_extended_registers(
    extended_register_state: &ExtendedRegisterState,
    guest_cr4: impl FnOnce() -> u64,
    guest_xcr0: u64,
) -> Option<u64> {
    let thread = current_get();
    let save_host = xsave_supported();
    let load_guest = save_host && (guest_cr4() & X86_CR4_OSXSAVE != 0);
    // SAFETY: Both buffers are 64-byte-aligned `X86_MAX_EXTENDED_REGISTER_SIZE` areas (the live
    // current thread's buffer and `&ExtendedRegisterState`), and only the current thread accesses
    // them while interrupts are disabled (`guest_cr4` did not alter interrupts, control/extended
    // registers, or either buffer). `extended_register_state` contains a valid XSAVE/FXSAVE image
    // and restoring it before narrowing `XCR0` ensures hardware `XCR0` still matches host `XCR0`
    // (a superset of `xcomp_bv`), avoiding `#GP(0)` in `xrstors`. When `load_guest` is true,
    // `extended_register_init` established `CR4.OSXSAVE == 1` on each online CPU and hardware
    // support for x87 and SSE, and masking `guest_xcr0` with `host_xcr0 & GUEST_XCR0_MASK`
    // (preserving x87 and clearing AVX when SSE is clear) guarantees a valid `XCR0` configuration
    // supported by the CPU and fitting within `X86_MAX_EXTENDED_REGISTER_SIZE`.
    unsafe {
        extended_register_save_state(x86_thread_extended_register_buffer(thread));
        let host_xcr0 = if save_host { Some(xgetbv(0)) } else { None };
        extended_register_restore_state(extended_register_state.as_ptr());
        if load_guest && let Some(host_xcr0) = host_xcr0 {
            let mut sanitized_guest_xcr0 =
                (guest_xcr0 & host_xcr0 & GUEST_XCR0_MASK) | X86_XSAVE_STATE_BIT_X87;
            if sanitized_guest_xcr0 & X86_XSAVE_STATE_BIT_SSE == 0 {
                sanitized_guest_xcr0 &= !X86_XSAVE_STATE_BIT_AVX;
            }
            xsetbv(0, sanitized_guest_xcr0);
        }
        host_xcr0
    }
}

/// Saves the VCPU's extended register state and guest XCR0, then restores the host thread's XCR0
/// and extended register state, returning `Some(guest_xcr0)` when XSAVE is supported and the guest
/// has `CR4.OSXSAVE` enabled.
///
/// `guest_cr4` is evaluated lazily only when `xsave_supported()` is true.
///
/// # Safety
///
/// - Must be called by the thread of the VCPU with interrupts and preemption continuously disabled
///   since the matching [`load_extended_registers`] on this entry (so no context switch ran
///   `extended_register_context_switch` in between), where `current_get()` is a live, non-aliasing
///   `Thread` whose extended register buffer is exclusively accessible to the calling thread and
///   still contains the valid host XSAVE/FXSAVE image saved by [`load_extended_registers`] whose
///   `xcomp_bv` is a subset of `host_xcr0`.
/// - CPL must be 0, `CR0.EM == 0`, `CR0.TS == 0`, and `extended_register_init` must have completed
///   on every online CPU (establishing `CR4.OSXSAVE == 1` on each CPU when `xsave_supported()` is
///   true).
/// - When `xsave_supported()` is true, `host_xcr0` must be the valid host `XCR0` value returned by
///   the matching `load_extended_registers` (a superset of the host thread buffer's `xcomp_bv`).
/// - `guest_cr4` must not re-enable interrupts, block or reschedule, modify `CR0`, `CR4`, `XCR0`,
///   or extended registers, or access `extended_register_state` or the current thread's extended
///   register buffer.
///
/// Postconditions:
///
/// - On return, `extended_register_state` holds a valid XSAVE/FXSAVE image saved by
///   `extended_register_save_state` (suitable for a subsequent [`load_extended_registers`]),
///   hardware `XCR0` is restored to `host_xcr0` (when `xsave_supported()` is true), and the
///   hardware extended registers are restored from the current thread's extended register buffer.
#[inline]
pub(in super::super) unsafe fn save_extended_registers(
    extended_register_state: &mut ExtendedRegisterState,
    guest_cr4: impl FnOnce() -> u64,
    host_xcr0: u64,
) -> Option<u64> {
    let thread = current_get();
    let load_host = xsave_supported();
    let save_guest = load_host && (guest_cr4() & X86_CR4_OSXSAVE != 0);
    // SAFETY: Caller guarantees CPL 0, `CR0.EM == 0`, `CR0.TS == 0`, interrupts and preemption
    // continuously disabled since the matching `load_extended_registers`, and that `guest_cr4` did
    // not alter interrupts, control/extended registers, or either XSAVE buffer. When `load_host`
    // is true, `extended_register_init` established `CR4.OSXSAVE == 1` on every online CPU, so
    // `xgetbv(0)` (when `save_guest`) and `xsetbv(0, host_xcr0)` are valid; `xsetbv` only updates
    // `XCR0` without modifying live x87/SSE/AVX register contents. Restoring `host_xcr0` before
    // `extended_register_save_state` ensures `RFBM = !0 & XCR0` captures SSE even when a guest
    // narrowed `XCR0` to `0x1` while keeping `CR4.OSFXSR == 1` (preventing silent guest SSE loss
    // on both SVM and VMX), and also ensures hardware `XCR0` is a superset of the host thread
    // buffer's `xcomp_bv` for `extended_register_restore_state`. `extended_register_state` is an
    // exclusively borrowed 64-byte-aligned `X86_MAX_EXTENDED_REGISTER_SIZE` buffer, so
    // `extended_register_save_state` writes the guest's extended state without aliasing, and
    // `x86_thread_extended_register_buffer(thread)` is the live current thread's exclusively
    // accessible 64-byte-aligned buffer still holding the valid host XSAVE/FXSAVE image saved by
    // `load_extended_registers`.
    unsafe {
        let guest_xcr0 = if save_guest { Some(xgetbv(0)) } else { None };
        if load_host {
            xsetbv(0, host_xcr0);
        }
        extended_register_save_state(extended_register_state.as_mut_ptr());
        extended_register_restore_state(x86_thread_extended_register_buffer(thread));
        guest_xcr0
    }
}

/// Computes the XSAVE area size required by features enabled in `guest_xcr0`.
///
/// From Intel SDM Vol. 2, Section 3.2, Table 3-8 "Processor Extended State Enumeration Main Leaf
/// (EAX = 0DH, ECX = 0)": Bits 31-00 report the maximum size (bytes, from the beginning of the
/// XSAVE/XRSTOR save area) required by enabled features in XCR0. May be different than ECX if some
/// features at the end of the XSAVE save area are not enabled.
pub(in super::super) fn compute_xsave_size(guest_xcr0: u64) -> Result<u32, Status> {
    let mut xsave_size = XSAVE_LEGACY_REGION_SIZE + XSAVE_HEADER_SIZE;
    for i in FIRST_EXTENDED_STATE_COMPONENT..=LAST_EXTENDED_STATE_COMPONENT {
        if guest_xcr0 & (1 << i) == 0 {
            continue;
        }
        let Some(leaf) = get_cpuid_subleaf(X86CpuidLeafNum::XSave, i) else {
            return Err(Status::INTERNAL);
        };
        if leaf == (CpuidLeaf { a: 0, b: 0, c: 0, d: 0 }) {
            continue;
        }
        let component_offset = leaf.b;
        let component_size = leaf.a;
        xsave_size = component_offset.wrapping_add(component_size);
    }
    Ok(xsave_size)
}

/// Validates a guest `XSETBV` instruction writing `xcr0` to extended control register `ecx` while
/// the guest has `guest_cr4`, returning the validated XCR0 value on success.
fn validate_xsetbv(guest_cr4: u64, ecx: u32, xcr0: u64) -> Result<u64, Status> {
    if guest_cr4 & X86_CR4_OSXSAVE == 0 {
        return Err(Status::INVALID_ARGS);
    }

    // We only support XCR0.
    if ecx != 0 {
        return Err(Status::INVALID_ARGS);
    }

    let Some(leaf) = get_cpuid_subleaf(X86CpuidLeafNum::XSave, 0) else {
        return Err(Status::INTERNAL);
    };

    // Check that XCR0 is valid.
    let xcr0_bitmap = edx_eax(leaf.d, leaf.a);
    if !xcr0_bitmap & xcr0 != 0
        // x87 state must be enabled.
        || (xcr0 & X86_XSAVE_STATE_BIT_X87) != X86_XSAVE_STATE_BIT_X87
        // If AVX state is enabled, SSE state must be enabled.
        || (xcr0 & (X86_XSAVE_STATE_BIT_AVX | X86_XSAVE_STATE_BIT_SSE)) == X86_XSAVE_STATE_BIT_AVX
    {
        return Err(Status::INVALID_ARGS);
    }

    Ok(xcr0)
}

/// Validates and applies a guest `XSETBV` instruction writing `edx_eax` to extended control
/// register `ecx` (taking `u32` to enforce architectural 32-bit `ECX` truncation by type).
///
/// Returns `Ok(true)` if the instruction succeeded and `guest_xcr0` was updated (the caller should
/// advance guest RIP), `Ok(false)` if `#GP(0)` was injected via `local_apic_state` without
/// modifying `guest_xcr0` (the caller must not advance RIP), or `Err(status)` on a
/// `validate_xsetbv` failure (leaving `guest_xcr0` and pending interrupts unchanged).
pub(in super::super) fn emulate_xsetbv(
    cpl0: bool,
    guest_cr4: u64,
    ecx: u32,
    edx_eax: u64,
    guest_xcr0: &mut u64,
    host_xcr0: u64,
    local_apic_state: &LocalApicState,
) -> Result<bool, Status> {
    if !cpl0 {
        core::hint::cold_path();
        local_apic_state.inject_gp_fault();
        return Ok(false);
    }
    let xcr0 = validate_xsetbv(guest_cr4, ecx, edx_eax)?;
    if xsave_supported() && (xcr0 & !(host_xcr0 & GUEST_XCR0_MASK)) != 0 {
        core::hint::cold_path();
        local_apic_state.inject_gp_fault();
        return Ok(false);
    }
    *guest_xcr0 = xcr0;
    Ok(true)
}

/// Unit tests for extended control register and XSAVE state management.
#[cfg(ktest)]
#[unittest::suite(name = "x86_hypervisor_xcr")]
mod tests {
    use core::pin::Pin;
    use kalloc::prelude::*;
    use pin_init::stack_pin_init;
    use unittest::{
        assert_true, expect_eq, expect_err, expect_false, expect_true, unwrap_ok, unwrap_some,
    };
    use zx_status::Status;

    use super::{
        ExtendedRegisterState, GUEST_XCR0_MASK, XSAVE_LEGACY_REGION_SIZE, emulate_xsetbv,
        init_extended_register_state, load_extended_registers, save_extended_registers,
    };
    use crate::arch_rs::x86::feature::{X86CpuidLeafNum, get_cpuid_subleaf};
    use crate::arch_rs::x86::hypervisor::common::local_apic::LocalApicState;
    use crate::arch_rs::x86::hypervisor::common::regs::edx_eax;
    use crate::arch_rs::x86::interrupts::X86_INT_GP_FAULT;
    use crate::arch_rs::x86::registers::{
        X86_CR4_OSXSAVE, X86_XSAVE_STATE_BIT_SSE, X86_XSAVE_STATE_BIT_X87, xgetbv, xsave_supported,
    };
    use crate::arch_rs::{arch_interrupt_restore, arch_interrupt_save};
    use crate::kernel::auto_preempt_disabler::AutoPreemptDisabler;

    /// Byte offset of `XMM0` in the architectural FXSAVE/XSAVE legacy area (Intel SDM Vol. 1,
    /// Table 10-2); identical in standard and compacted XSAVE formats.
    const XSAVE_LEGACY_XMM0_OFFSET: usize = 160;

    /// Verifies `save_extended_registers` preserves guest SSE when `XCR0` is narrowed to `0x1`.
    #[test]
    fn save_captures_sse_under_narrowed_xcr0() {
        if xsave_supported() {
            const SENTINEL: [u8; 16] = [
                0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
                0xee, 0xff,
            ];

            let mut guest_in =
                Pin::into_inner(unwrap_ok!(kalloc::Box::try_pin_init(pin_init::zeroed::<
                    ExtendedRegisterState,
                >())));
            let mut guest_out =
                Pin::into_inner(unwrap_ok!(kalloc::Box::try_pin_init(pin_init::zeroed::<
                    ExtendedRegisterState,
                >())));
            // SAFETY: `extended_register_init` completed on every online CPU during boot, CPL is 0,
            // and `guest_in` is a zeroed 64-byte-aligned `ExtendedRegisterState`.
            let (init_host_xcr0, init_guest_xcr0) =
                unwrap_some!(unsafe { init_extended_register_state(&mut guest_in) });
            assert_true!(init_guest_xcr0 & X86_XSAVE_STATE_BIT_SSE != 0);
            guest_in.0[XSAVE_LEGACY_XMM0_OFFSET..XSAVE_LEGACY_XMM0_OFFSET + SENTINEL.len()]
                .copy_from_slice(&SENTINEL);

            let mut apd = AutoPreemptDisabler::new_deferred();
            let int_state = arch_interrupt_save();
            apd.disable();
            // SAFETY: `current_get()` is the live ktest thread whose extended register buffer is
            // exclusively accessible while interrupts and preemption are disabled (kept disabled
            // until the matching `save_extended_registers` call below). Running at CPL 0 with
            // `CR0.EM == 0`, `CR0.TS == 0`, and `extended_register_init` completed on every online
            // CPU. `guest_in` holds a valid XSAVE image initialized above, and overwriting legacy
            // `XMM0` bytes (`160..176`) keeps it valid because `init_guest_xcr0` has SSE set and
            // any 128-bit pattern is valid for `XMM0`; hardware `XCR0` matches host `XCR0`, and
            // `|| X86_CR4_OSXSAVE` has no side effects.
            let loaded_host_xcr0 = unsafe {
                load_extended_registers(&guest_in, || X86_CR4_OSXSAVE, X86_XSAVE_STATE_BIT_X87)
            };
            // SAFETY: `xsave_supported()` is true, `extended_register_init` completed on every
            // online CPU during boot (establishing `CR4.OSXSAVE == 1`), `load_extended_registers`
            // leaves `CR4` unchanged, interrupts and preemption remain disabled, CPL is 0, and `0`
            // is the `XCR0` index.
            let hw_xcr0_during = unsafe { xgetbv(0) };
            let host_xcr0 = loaded_host_xcr0.unwrap_or(init_host_xcr0);
            // SAFETY: Matches `load_extended_registers` immediately above with interrupts and
            // preemption continuously disabled (no intervening context switch), where
            // `current_get()` is the live ktest thread whose extended register buffer is
            // exclusively accessible and still holds the saved host XSAVE image. Because
            // `xsave_supported()` is true, `load_extended_registers` is guaranteed by its
            // postcondition to return `Some(host_xcr0)` equal to the host `XCR0` (so `unwrap_or`
            // yields that exact value, a superset of the host buffer's `xcomp_bv`). CPL is 0,
            // `CR0.EM == 0`, `CR0.TS == 0`, `extended_register_init` completed on every online
            // CPU, `|| X86_CR4_OSXSAVE` has no side effects, and `guest_out` is an exclusively
            // borrowed 64-byte-aligned buffer distinct from `guest_in` (so `xsaveopt`/`xsaves`
            // writes state).
            let saved_guest_xcr0 =
                unsafe { save_extended_registers(&mut guest_out, || X86_CR4_OSXSAVE, host_xcr0) };
            // SAFETY: `xsave_supported()` is true, `extended_register_init` completed on every
            // online CPU during boot (establishing `CR4.OSXSAVE == 1`), `load_extended_registers`
            // and `save_extended_registers` leave `CR4` unchanged, interrupts and preemption remain
            // disabled, CPL is 0, and `0` is the `XCR0` index.
            let hw_xcr0_after = unsafe { xgetbv(0) };
            arch_interrupt_restore(int_state);
            drop(apd);

            expect_eq!(unwrap_some!(loaded_host_xcr0), init_host_xcr0);
            expect_eq!(hw_xcr0_during, X86_XSAVE_STATE_BIT_X87);
            expect_eq!(unwrap_some!(saved_guest_xcr0), X86_XSAVE_STATE_BIT_X87);
            expect_eq!(hw_xcr0_after, init_host_xcr0);
            let xstate_bv_off = XSAVE_LEGACY_REGION_SIZE as usize;
            let mut bv_bytes = [0u8; 8];
            bv_bytes.copy_from_slice(&guest_out.0[xstate_bv_off..xstate_bv_off + 8]);
            let saved_xstate_bv = u64::from_le_bytes(bv_bytes);
            expect_true!(saved_xstate_bv & X86_XSAVE_STATE_BIT_SSE != 0);
            expect_true!(
                guest_out.0[XSAVE_LEGACY_XMM0_OFFSET..XSAVE_LEGACY_XMM0_OFFSET + SENTINEL.len()]
                    == SENTINEL
            );
        }
    }

    /// Verifies `emulate_xsetbv` CPL, `XCR0` bounds, error paths, and hardware `XCR0` isolation.
    #[test]
    fn xsetbv_emulation() {
        const GP_VEC: u32 = X86_INT_GP_FAULT.0 as u32;
        stack_pin_init!(let local_apic = LocalApicState::init());
        let host_mask = X86_XSAVE_STATE_BIT_X87 | X86_XSAVE_STATE_BIT_SSE;
        let mut guest_xcr0 = host_mask;

        // Non-zero CPL must inject `#GP(0)` without advancing RIP or modifying `guest_xcr0`.
        let advance = unwrap_ok!(emulate_xsetbv(
            false,
            X86_CR4_OSXSAVE,
            0,
            X86_XSAVE_STATE_BIT_X87,
            &mut guest_xcr0,
            X86_XSAVE_STATE_BIT_X87,
            &local_apic,
        ));
        expect_false!(advance);
        expect_eq!(unwrap_some!(unwrap_ok!(local_apic.pop_next_interrupt())), GP_VEC);
        expect_eq!(guest_xcr0, host_mask);

        if xsave_supported() {
            // Requesting SSE when `host_xcr0` only permits x87 must inject `#GP(0)`.
            let advance = unwrap_ok!(emulate_xsetbv(
                true,
                X86_CR4_OSXSAVE,
                0,
                host_mask,
                &mut guest_xcr0,
                X86_XSAVE_STATE_BIT_X87,
                &local_apic,
            ));
            expect_false!(advance);
            expect_eq!(unwrap_some!(unwrap_ok!(local_apic.pop_next_interrupt())), GP_VEC);
            expect_eq!(guest_xcr0, host_mask);

            // If host CPUID advertises any XCR0 bit outside `GUEST_XCR0_MASK` (e.g. AVX-512), it
            // must be rejected with `#GP(0)` even when present in `host_xcr0`.
            if let Some(leaf) = get_cpuid_subleaf(X86CpuidLeafNum::XSave, 0) {
                let extra_bits = edx_eax(leaf.d, leaf.a) & !GUEST_XCR0_MASK;
                if extra_bits != 0 {
                    let extra_bit = 1u64 << extra_bits.trailing_zeros();
                    let req = host_mask | extra_bit;
                    let advance = unwrap_ok!(emulate_xsetbv(
                        true,
                        X86_CR4_OSXSAVE,
                        0,
                        req,
                        &mut guest_xcr0,
                        req,
                        &local_apic,
                    ));
                    expect_false!(advance);
                    expect_eq!(unwrap_some!(unwrap_ok!(local_apic.pop_next_interrupt())), GP_VEC);
                    expect_eq!(guest_xcr0, host_mask);
                }
            }

            // Valid write with `ecx == 0` updates `guest_xcr0` and leaves live hardware `XCR0`
            // untouched.
            let mut apd = AutoPreemptDisabler::new_deferred();
            let int_state = arch_interrupt_save();
            apd.disable();
            // SAFETY: `xsave_supported()` is true, `extended_register_init` completed on every
            // online CPU during boot (establishing `CR4.OSXSAVE == 1` whenever `xsave_supported()`
            // is true), CPL is 0, interrupts and preemption are disabled, and `0` is the `XCR0`
            // index.
            let hw_before = unsafe { xgetbv(0) };
            let res = emulate_xsetbv(
                true,
                X86_CR4_OSXSAVE,
                0,
                X86_XSAVE_STATE_BIT_X87,
                &mut guest_xcr0,
                host_mask,
                &local_apic,
            );
            // SAFETY: As above; `emulate_xsetbv` does not modify `CR4` while interrupts and
            // preemption remain disabled.
            let hw_after = unsafe { xgetbv(0) };
            arch_interrupt_restore(int_state);
            drop(apd);

            expect_true!(unwrap_ok!(res));
            expect_true!(unwrap_ok!(local_apic.pop_next_interrupt()).is_none());
            expect_eq!(guest_xcr0, X86_XSAVE_STATE_BIT_X87);
            expect_eq!(hw_after, hw_before);

            // Non-zero `ecx` (unsupported XCR) with a distinct value (`host_mask != guest_xcr0`)
            // must return `Status::INVALID_ARGS` without updating `guest_xcr0` or injecting `#GP`.
            expect_err!(
                emulate_xsetbv(
                    true,
                    X86_CR4_OSXSAVE,
                    1,
                    host_mask,
                    &mut guest_xcr0,
                    host_mask,
                    &local_apic,
                ),
                Status::INVALID_ARGS
            );
            expect_eq!(guest_xcr0, X86_XSAVE_STATE_BIT_X87);
            expect_true!(unwrap_ok!(local_apic.pop_next_interrupt()).is_none());

            // Missing `CR4.OSXSAVE` with a distinct value (`host_mask != guest_xcr0`) must return
            // `Status::INVALID_ARGS` without updating `guest_xcr0` or injecting `#GP`.
            expect_err!(
                emulate_xsetbv(true, 0, 0, host_mask, &mut guest_xcr0, host_mask, &local_apic),
                Status::INVALID_ARGS
            );
            expect_eq!(guest_xcr0, X86_XSAVE_STATE_BIT_X87);
            expect_true!(unwrap_ok!(local_apic.pop_next_interrupt()).is_none());
        }
    }
}
