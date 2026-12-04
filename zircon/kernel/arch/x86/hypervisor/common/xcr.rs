// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Backend-agnostic x86 extended control register (XCR0) and XSAVE state management.

use zx_status::Status;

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
    // not alter interrupts, control/extended registers, or either XSAVE buffer.
    // `extended_register_state` is an exclusively borrowed 64-byte-aligned
    // `X86_MAX_EXTENDED_REGISTER_SIZE` buffer, so `extended_register_save_state` writes the
    // guest's extended state without aliasing. When `load_host` is true, `extended_register_init`
    // established `CR4.OSXSAVE == 1` on every online CPU, so `xgetbv(0)` (when `save_guest`) and
    // `xsetbv(0, host_xcr0)` are valid; restoring `host_xcr0` before
    // `extended_register_restore_state` ensures hardware `XCR0` is a superset of the host thread
    // buffer's `xcomp_bv`, where `x86_thread_extended_register_buffer(thread)` is the live current
    // thread's exclusively accessible 64-byte-aligned buffer still holding the valid host
    // XSAVE/FXSAVE image saved by `load_extended_registers`.
    unsafe {
        extended_register_save_state(extended_register_state.as_mut_ptr());
        let guest_xcr0 = if save_guest { Some(xgetbv(0)) } else { None };
        if load_host {
            xsetbv(0, host_xcr0);
        }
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

/// Validates a guest `XSETBV` instruction writing `xcr0` to extended control register `rcx` while
/// the guest has `guest_cr4`, returning the validated XCR0 value on success.
pub(in super::super) fn validate_xsetbv(
    guest_cr4: u64,
    rcx: u64,
    xcr0: u64,
) -> Result<u64, Status> {
    if guest_cr4 & X86_CR4_OSXSAVE == 0 {
        return Err(Status::INVALID_ARGS);
    }

    // We only support XCR0.
    if rcx != 0 {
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
