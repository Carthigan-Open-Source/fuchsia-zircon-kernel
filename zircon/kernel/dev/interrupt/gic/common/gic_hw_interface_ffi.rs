// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Temporary C-ABI shims for `<dev/interrupt/arm_gic_hw_interface.h>`.

// TODO(https://fxbug.dev/572853263): Remove once guest.cc and vcpu.cc are ported to Rust.

use core::mem::MaybeUninit;

use super::InterruptState;
use crate::arch_rs::arm64::hypervisor::gic::IchState;
use zx_status::Status;
use zx_types::{zx_paddr_t, zx_status_t};

/// C-ABI shim for `gic_get_gicv`.
///
/// # Panics
///
/// Panics if [`super::arm_gic_hw_interface_register`] has not initialized `GIC_OPS`.
///
/// # Safety
///
/// The caller must ensure `gicv_paddr` is non-null, properly aligned (`align_of::<zx_paddr_t>()`),
/// and valid for exclusive writes of `size_of::<zx_paddr_t>()` bytes within a single live
/// allocation (no concurrent reads or writes) for the duration of this call.
// SAFETY: Symbol name is globally unique across the kernel link unit and matches the `extern "C"`
// declaration in `<dev/interrupt/arm_gic_hw_interface.h>`.
#[unsafe(no_mangle)]
unsafe extern "C" fn gic_get_gicv(gicv_paddr: &mut MaybeUninit<zx_paddr_t>) -> zx_status_t {
    Status::result_into_raw(super::gic_get_gicv().map(|paddr| {
        gicv_paddr.write(paddr.0);
    }))
}

/// C-ABI shim for `gic_read_gich_state`.
///
/// # Panics
///
/// Panics if `GIC_OPS` is uninitialized, or under the panic conditions of
/// [`super::gic_read_gich_state`] for the registered GIC driver.
///
/// # Safety
///
/// The caller must ensure:
///
/// - `state` is non-null, `align_of::<IchState>()`-aligned (8-byte aligned), valid for reads and
///   writes of `size_of::<IchState>()` bytes within a single live allocation, points to an
///   initialized `IchState`, and is exclusively accessed for the duration of this call.
/// - Interrupts and preemption are disabled on the calling CPU, and on GICv3 the calling CPU is
///   executing at EL2 with GICv3/v4 virtual interface system registers implemented,
///   `ICC_SRE_EL2.SRE == 1`, and `state.num_aprs` / `state.num_lrs` do not exceed the hardware
///   `ICH_VTR_EL2` limits.
// SAFETY: Symbol name is globally unique across the kernel link unit and matches the `extern "C"`
// declaration in `<dev/interrupt/arm_gic_hw_interface.h>`.
#[unsafe(no_mangle)]
unsafe extern "C" fn gic_read_gich_state(state: &mut IchState) {
    // SAFETY: Caller guarantees interrupts and preemption are disabled on the calling CPU, and on
    // GICv3 that the CPU is at EL2 with GICv3/v4 system registers implemented, `ICC_SRE_EL2.SRE ==
    // 1`, and `state.num_aprs` / `state.num_lrs` within hardware `ICH_VTR_EL2` limits.
    unsafe { super::gic_read_gich_state(state) };
}

/// C-ABI shim for `gic_write_gich_state`.
///
/// # Panics
///
/// Panics if `GIC_OPS` is uninitialized, or under the panic conditions of
/// [`super::gic_write_gich_state`] for the registered GIC driver.
///
/// # Safety
///
/// The caller must ensure:
///
/// - `state` is non-null, `align_of::<IchState>()`-aligned (8-byte aligned), valid for reads of
///   `size_of::<IchState>()` bytes within a single live allocation, points to an initialized
///   `IchState`, and is not concurrently mutated for the duration of this call.
/// - Interrupts and preemption are disabled on the calling CPU, and on GICv3 the calling CPU is
///   executing at EL2 with GICv3/v4 virtual interface system registers implemented,
///   `ICC_SRE_EL2.SRE == 1`, and `state.num_aprs` / `state.num_lrs` do not exceed the hardware
///   `ICH_VTR_EL2` limits.
// SAFETY: Symbol name is globally unique across the kernel link unit and matches the `extern "C"`
// declaration in `<dev/interrupt/arm_gic_hw_interface.h>`.
#[unsafe(no_mangle)]
unsafe extern "C" fn gic_write_gich_state(state: &IchState, hcr: u32) {
    // SAFETY: Caller guarantees interrupts and preemption are disabled on the calling CPU, and on
    // GICv3 that the CPU is at EL2 with GICv3/v4 system registers implemented, `ICC_SRE_EL2.SRE ==
    // 1`, and `state.num_aprs` / `state.num_lrs` within hardware `ICH_VTR_EL2` limits.
    unsafe { super::gic_write_gich_state(state, hcr) };
}

/// C-ABI shim for `gic_default_gich_vmcr`.
///
/// # Panics
///
/// Panics if [`super::arm_gic_hw_interface_register`] has not initialized `GIC_OPS`.
// SAFETY: Symbol name is globally unique across the kernel link unit and matches the `extern "C"`
// declaration in `<dev/interrupt/arm_gic_hw_interface.h>`.
#[unsafe(no_mangle)]
extern "C" fn gic_default_gich_vmcr() -> u32 {
    super::gic_default_gich_vmcr()
}

/// C-ABI shim for `gic_get_lr_from_vector`.
///
/// # Panics
///
/// Panics if [`super::arm_gic_hw_interface_register`] has not initialized `GIC_OPS`.
// SAFETY: Symbol name is globally unique across the kernel link unit and matches the `extern "C"`
// declaration in `<dev/interrupt/arm_gic_hw_interface.h>`.
#[unsafe(no_mangle)]
extern "C" fn gic_get_lr_from_vector(prio: u8, state: u8, vector: u32) -> u64 {
    debug_assert!(state <= InterruptState::PendingAndActive as u8);
    super::gic_get_lr_from_vector(prio, InterruptState::from_bits(state), vector)
}

/// C-ABI shim for `gic_get_vector_from_lr`.
///
/// # Panics
///
/// Panics if [`super::arm_gic_hw_interface_register`] has not initialized `GIC_OPS`.
///
/// # Safety
///
/// The caller must ensure `state` is non-null, properly aligned, and valid for exclusive writes of
/// `size_of::<u8>()` bytes within a single live allocation (no concurrent reads or writes) for the
/// duration of this call.
// SAFETY: Symbol name is globally unique across the kernel link unit and matches the `extern "C"`
// declaration in `<dev/interrupt/arm_gic_hw_interface.h>`.
#[unsafe(no_mangle)]
unsafe extern "C" fn gic_get_vector_from_lr(lr: u64, state: &mut MaybeUninit<u8>) -> u32 {
    let (vector, int_state) = super::gic_get_vector_from_lr(lr);
    state.write(int_state as u8);
    vector
}

/// C-ABI shim for `gic_get_num_pres`.
///
/// # Panics
///
/// Panics if `GIC_OPS` is uninitialized, or on GICv2 if `GICH` is uninitialized.
///
/// # Safety
///
/// The caller must ensure that on GICv3 the calling CPU is executing at EL2, implements
/// `ICH_VTR_EL2`, and has `ICC_SRE_EL2.SRE == 1`.
// SAFETY: Symbol name is globally unique across the kernel link unit and matches the `extern "C"`
// declaration in `<dev/interrupt/arm_gic_hw_interface.h>`.
#[unsafe(no_mangle)]
unsafe extern "C" fn gic_get_num_pres() -> u8 {
    // SAFETY: Caller guarantees that on GICv3 the calling CPU is executing at EL2, implements
    // `ICH_VTR_EL2`, and has `ICC_SRE_EL2.SRE == 1`.
    unsafe { super::gic_get_num_pres() }
}

/// C-ABI shim for `gic_get_num_lrs`.
///
/// # Panics
///
/// Panics if `GIC_OPS` is uninitialized, or on GICv2 if `GICH` is uninitialized.
///
/// # Safety
///
/// The caller must ensure that on GICv3 the calling CPU is executing at EL2, implements
/// `ICH_VTR_EL2`, and has `ICC_SRE_EL2.SRE == 1`.
// SAFETY: Symbol name is globally unique across the kernel link unit and matches the `extern "C"`
// declaration in `<dev/interrupt/arm_gic_hw_interface.h>`.
#[unsafe(no_mangle)]
unsafe extern "C" fn gic_get_num_lrs() -> u8 {
    // SAFETY: Caller guarantees that on GICv3 the calling CPU is executing at EL2, implements
    // `ICH_VTR_EL2`, and has `ICC_SRE_EL2.SRE == 1`.
    unsafe { super::gic_get_num_lrs() }
}
