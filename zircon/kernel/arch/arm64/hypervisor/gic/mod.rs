// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! ARM64 hypervisor GICv2 and GICv3 virtual interface support.

pub mod gicv2;
pub mod gicv3;

use core::ptr;
use zr::static_assert;

pub use super::el2_state::IchState;

const MAX_APRS: usize = hypervisor_bindings::IS_MAX_APRS as usize;
const MAX_LRS: usize = hypervisor_bindings::IS_MAX_LRS as usize;

/// Maximum APR count per group handled by the computed jump tables in `gic/el2.S`.
const EL2_GICV3_MAX_APRS: usize = 4;
/// Maximum LR count handled by the computed jump tables in `gic/el2.S`.
const EL2_GICV3_MAX_LRS: usize = 16;
static_assert!(EL2_GICV3_MAX_APRS == MAX_APRS);
static_assert!(EL2_GICV3_MAX_LRS <= MAX_LRS);

/// Reads the calling CPU's GICv3 `ICH_*_EL2` registers into `state` and zeroes `ICH_HCR_EL2`.
///
/// # Panics
///
/// Panics if `state.num_aprs > EL2_GICV3_MAX_APRS` (`4`) or
/// `state.num_lrs > EL2_GICV3_MAX_LRS` (`16`).
///
/// # Safety
///
/// The caller must ensure:
///
/// - The calling CPU is executing at EL2 with GICv3/v4 virtual interface system registers
///   implemented, `ICC_SRE_EL2.SRE == 1` (established at boot in
///   `zircon/kernel/lib/arch/arm64/drop-el.S`), and interrupts and preemption disabled.
/// - `state.num_aprs` and `state.num_lrs` do not exceed the hardware-implemented counts reported by
///   `ICH_VTR_EL2` (`1 << ((ICH_VTR_EL2.PREbits + 1) - 5)`, i.e. `1 << (gic_get_num_pres() - 5)`,
///   and `ICH_VTR_EL2.ListRegs + 1`).
#[inline]
unsafe fn el2_gicv3_read_gich_state(state: &mut IchState) {
    // Protect the computed jump tables in `gic/el2.S` against out-of-bounds branches.
    assert!(usize::from(state.num_aprs) <= EL2_GICV3_MAX_APRS);
    assert!(usize::from(state.num_lrs) <= EL2_GICV3_MAX_LRS);
    // SAFETY: `el2_state::IchState` matches the layout and alignment of
    // `hypervisor_bindings::IchState` (verified by `static_assert!` in `el2_state.rs`).
    // `state: &mut IchState` guarantees a non-null, 8-byte aligned pointer valid for reads and
    // writes of `size_of::<IchState>()` bytes within a single live allocation with exclusive access
    // for the duration of this call (and `el2.S` writes only valid integer register fields). The
    // release asserts enforce the `gic/el2.S` jump-table bounds (`state.num_aprs <=
    // EL2_GICV3_MAX_APRS` and `state.num_lrs <= EL2_GICV3_MAX_LRS`), and the caller guarantees EL2
    // execution with GICv3/v4 system registers implemented, `ICC_SRE_EL2.SRE == 1`, interrupts and
    // preemption disabled on the calling CPU, and counts within hardware-implemented `ICH_VTR_EL2`
    // limits.
    unsafe {
        hypervisor_bindings::arm64_el2_gicv3_read_gich_state(
            ptr::from_mut(state).cast::<hypervisor_bindings::IchState>(),
        );
    }
}

/// Writes `state` and `hcr` into the calling CPU's GICv3 `ICH_*_EL2` system registers.
///
/// # Panics
///
/// Panics if `state.num_aprs > EL2_GICV3_MAX_APRS` (`4`) or
/// `state.num_lrs > EL2_GICV3_MAX_LRS` (`16`).
///
/// # Safety
///
/// The caller must ensure:
///
/// - The calling CPU is executing at EL2 with GICv3/v4 virtual interface system registers
///   implemented, `ICC_SRE_EL2.SRE == 1` (established at boot in
///   `zircon/kernel/lib/arch/arm64/drop-el.S`), and interrupts and preemption disabled.
/// - `state.num_aprs` and `state.num_lrs` do not exceed the hardware-implemented counts reported by
///   `ICH_VTR_EL2` (`1 << ((ICH_VTR_EL2.PREbits + 1) - 5)`, i.e. `1 << (gic_get_num_pres() - 5)`,
///   and `ICH_VTR_EL2.ListRegs + 1`).
#[inline]
unsafe fn el2_gicv3_write_gich_state(state: &IchState, hcr: u32) {
    // Protect the computed jump tables in `gic/el2.S` against out-of-bounds branches.
    assert!(usize::from(state.num_aprs) <= EL2_GICV3_MAX_APRS);
    assert!(usize::from(state.num_lrs) <= EL2_GICV3_MAX_LRS);
    // SAFETY: `el2_state::IchState` matches the layout and alignment of
    // `hypervisor_bindings::IchState` (verified by `static_assert!` in `el2_state.rs`).
    // `state: &IchState` guarantees a non-null, 8-byte aligned pointer valid for reads of
    // `size_of::<IchState>()` bytes within a single live allocation with no concurrent mutation for
    // the duration of this call, and `el2.S` loads `vmcr` with a 32-bit `ldr` so `Algn32` padding
    // is never read. The release asserts enforce the `gic/el2.S` jump-table bounds (`state.num_aprs
    // <= EL2_GICV3_MAX_APRS` and `state.num_lrs <= EL2_GICV3_MAX_LRS`), and the caller guarantees
    // EL2 execution with GICv3/v4 system registers implemented, `ICC_SRE_EL2.SRE == 1`, interrupts
    // and preemption disabled on the calling CPU, and counts within hardware-implemented
    // `ICH_VTR_EL2` limits.
    unsafe {
        hypervisor_bindings::arm64_el2_gicv3_write_gich_state(
            ptr::from_ref(state).cast::<hypervisor_bindings::IchState>(),
            u64::from(hcr),
        );
    }
}

/// Reads the calling CPU's `ICH_VTR_EL2` system register.
///
/// # Safety
///
/// The caller must ensure the calling CPU is executing at EL2, implements the GICv3/v4 virtual
/// interface system registers (`ICH_VTR_EL2`), and has `ICC_SRE_EL2.SRE == 1` (established at
/// boot in `zircon/kernel/lib/arch/arm64/drop-el.S`).
#[inline]
unsafe fn el2_gicv3_read_gich_vtr() -> u32 {
    // SAFETY: Forwarded from the caller, which guarantees EL2 execution with `ICH_VTR_EL2`
    // implemented and `ICC_SRE_EL2.SRE == 1`.
    unsafe { hypervisor_bindings::arm64_el2_gicv3_read_gich_vtr() }
}
