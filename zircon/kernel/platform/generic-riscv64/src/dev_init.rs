// Copyright 2023 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Dispatch of the physboot driver handoff to the platform's drivers.

use crate::arch_rs::riscv64::timer::riscv_generic_timer_init_early;
use crate::plic::{plic_init_early, plic_init_late, plic_init_post_vm};
use phys_handoff::ArchHandoff;

/// Early driver initialization from the handoff: the PLIC and the generic timer, each only if
/// physboot handed off a driver configuration for it.
///
/// # Safety
///
/// Must be called once, on the boot CPU with interrupts disabled, before secondary CPUs are
/// started, with the valid physboot `arch_handoff`.
pub unsafe fn platform_driver_handoff_early(arch_handoff: &ArchHandoff) {
    if let Some(plic) = Option::from(arch_handoff.plic_driver) {
        plic_init_early(&plic);
    }
    if let Some(timer) = Option::from(arch_handoff.generic_timer_driver) {
        // SAFETY: The caller upholds the one-time, boot-CPU contract above.
        unsafe { riscv_generic_timer_init_early(&timer) };
    }
}

/// Post-VM driver initialization from the handoff: the PLIC, if configured.
///
/// # Safety
///
/// Must be called once during post-VM boot, on the boot CPU before secondary CPUs are started,
/// with the valid physboot `arch_handoff`.
pub unsafe fn platform_driver_handoff_post_vm(arch_handoff: &ArchHandoff) {
    if let Some(plic) = Option::from(arch_handoff.plic_driver) {
        plic_init_post_vm(&plic);
    }
}

/// Late driver initialization from the handoff: the PLIC, if configured.
///
/// # Safety
///
/// Must be called once during late boot, after post-VM handoff and resource-filter
/// initialization, with the valid physboot `arch_handoff`.
pub unsafe fn platform_driver_handoff_late(arch_handoff: &ArchHandoff) {
    if let Some(plic) = Option::from(arch_handoff.plic_driver) {
        plic_init_late(&plic);
    }
}
