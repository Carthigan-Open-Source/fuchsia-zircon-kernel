// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! ARM64 hypervisor GICv2 and GICv3 virtual interface support.

pub mod gicv2;
pub mod gicv3;

use core::mem::{MaybeUninit, align_of, offset_of, size_of};
use core::ptr;
use zr::static_assert;

use super::vmexit::Algn32;

const MAX_APRS: usize = hypervisor_bindings::IS_MAX_APRS as usize;
const MAX_APR_GROUPS: usize = hypervisor_bindings::IS_MAX_APR_GROUPS as usize;
const MAX_LRS: usize = hypervisor_bindings::IS_MAX_LRS as usize;
/// Byte offset of `IchState::lr[0]`, derived from `IS_AP0R0` because `el2_state.h` defines
/// `IS_LR0` via the function-like macro `IS_APR(...)`, which `bindgen` skips.
const IS_LR0_OFFSET: usize = (hypervisor_bindings::IS_AP0R0
    + hypervisor_bindings::IS_MAX_APR_GROUPS * hypervisor_bindings::IS_MAX_APRS * 8)
    as usize;

/// Maximum APR count per group handled by the computed jump tables in `gic/el2.S`.
const EL2_GICV3_MAX_APRS: usize = 4;
/// Maximum LR count handled by the computed jump tables in `gic/el2.S`.
const EL2_GICV3_MAX_LRS: usize = 16;
static_assert!(EL2_GICV3_MAX_APRS == MAX_APRS);
static_assert!(EL2_GICV3_MAX_LRS <= MAX_LRS);

// TODO(https://fxbug.dev/572853263): Share this definition across hypervisor modules once
// `el2_state.h` consumers (`vcpu.cc`, `hypervisor-bindings`) are ported to Rust.
/// Saved virtual interrupt controller register state (`struct IchState` in
/// `<arch/arm64/hypervisor/el2_state.h>`).
#[derive(Debug)]
#[repr(C, align(8))]
pub struct IchState {
    /// Number of active priority registers per group.
    pub num_aprs: u8,
    /// Number of implemented list registers.
    pub num_lrs: u8,
    _pad0: [MaybeUninit<u8>; 6],
    /// Virtual Machine Control Register (`GICH_VMCR` / `ICH_VMCR_EL2`), 8-byte aligned for `el2.S`.
    pub vmcr: Algn32,
    /// Maintenance Interrupt Status Register (`GICH_MISR` / `ICH_MISR_EL2`), 8-byte aligned.
    pub misr: Algn32,
    /// Empty List Register Status Register (`GICH_ELRSR` / `ICH_ELRSR_EL2`).
    pub elrsr: u64,
    /// Active Priority Registers (`GICH_APR` / `ICH_AP{0,1}R<n>_EL2`).
    pub apr: [[u64; MAX_APRS]; MAX_APR_GROUPS],
    /// List Registers (`GICH_LR<n>` / `ICH_LR<n>_EL2`).
    pub lr: [u64; MAX_LRS],
}

static_assert!(offset_of!(IchState, num_aprs) == hypervisor_bindings::IS_NUM_APRS as usize);
static_assert!(offset_of!(IchState, num_lrs) == hypervisor_bindings::IS_NUM_LRS as usize);
static_assert!(offset_of!(IchState, vmcr) == hypervisor_bindings::IS_VMCR as usize);
static_assert!(offset_of!(IchState, misr) == hypervisor_bindings::IS_MISR as usize);
static_assert!(offset_of!(IchState, elrsr) == hypervisor_bindings::IS_ELRSR as usize);
static_assert!(offset_of!(IchState, apr) == hypervisor_bindings::IS_AP0R0 as usize);
static_assert!(offset_of!(IchState, lr) == IS_LR0_OFFSET);
static_assert!(size_of::<IchState>() == size_of::<hypervisor_bindings::IchState>());
static_assert!(align_of::<IchState>() == align_of::<hypervisor_bindings::IchState>());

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
    // SAFETY: `IchState` matches the layout and alignment of `hypervisor_bindings::IchState`
    // (verified by `static_assert!` above). `state: &mut IchState` guarantees a non-null, 8-byte
    // aligned pointer valid for reads and writes of `size_of::<IchState>()` bytes within a single
    // live allocation with exclusive access for the duration of this call (and `el2.S` writes only
    // valid integer register fields). The release asserts enforce the `gic/el2.S` jump-table
    // bounds (`state.num_aprs <= EL2_GICV3_MAX_APRS` and `state.num_lrs <= EL2_GICV3_MAX_LRS`),
    // and the caller guarantees EL2 execution with GICv3/v4 system registers implemented,
    // `ICC_SRE_EL2.SRE == 1`, interrupts and preemption disabled on the calling CPU, and counts
    // within hardware-implemented `ICH_VTR_EL2` limits.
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
    // SAFETY: `IchState` matches the layout and alignment of `hypervisor_bindings::IchState`
    // (verified by `static_assert!` above). `state: &IchState` guarantees a non-null, 8-byte
    // aligned pointer valid for reads of `size_of::<IchState>()` bytes within a single live
    // allocation with no concurrent mutation for the duration of this call, and `el2.S` loads
    // `vmcr` with a 32-bit `ldr` so `Algn32` padding is never read. The release asserts enforce the
    // `gic/el2.S` jump-table bounds (`state.num_aprs <= EL2_GICV3_MAX_APRS` and `state.num_lrs <=
    // EL2_GICV3_MAX_LRS`), and the caller guarantees EL2 execution with GICv3/v4 system registers
    // implemented, `ICC_SRE_EL2.SRE == 1`, interrupts and preemption disabled on the calling CPU,
    // and counts within hardware-implemented `ICH_VTR_EL2` limits.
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
