// Copyright 2021 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Kernel driver handoff initialization stages.

use handoff::PhysHandoff;

use crate::platform_rs::debug::{
    uart_driver_handoff_early, uart_driver_handoff_late, uart_driver_handoff_post_vm,
};

/// Initializes the kernel's drivers at the early stage (immediately after early platform
/// initialization, before the VM and heap are set up), as a function of the configurations
/// described in the physboot handoff.
///
/// # Safety
///
/// Must be called once during single-threaded early kernel boot, on the boot CPU with interrupts
/// disabled, before secondary CPUs are started, with the valid physboot `handoff` reference while
/// temporary handoff memory remains mapped.
pub unsafe fn driver_handoff_early(handoff: &PhysHandoff) {
    // SAFETY: Caller upholds the one-time single-threaded early boot contract on the boot CPU with
    // interrupts disabled before secondary CPUs start, with a valid `handoff` while temporary
    // handoff memory remains mapped.
    unsafe {
        uart_driver_handoff_early(&handoff.uart);
        #[cfg(target_arch = "aarch64")]
        crate::generic_arm::dev_init::platform_driver_handoff_early(&handoff.arch_handoff);
        #[cfg(target_arch = "riscv64")]
        crate::generic_riscv64::dev_init::platform_driver_handoff_early(&handoff.arch_handoff);
    }
}

/// Initializes the kernel's drivers at the post-VM stage (immediately after the main virtual
/// memory system is initialized, so drivers can use the VM to map physical memory), as a function
/// of the configurations described in the physboot handoff.
///
/// # Safety
///
/// Must be called once during post-VM kernel boot, on the boot CPU after [`driver_handoff_early`]
/// has run (passed the same valid physboot `handoff` reference) and after the VM system is ready,
/// before secondary CPUs are started, and before any `gic_*` hardware interface calls run.
pub unsafe fn driver_handoff_post_vm(handoff: &PhysHandoff) {
    uart_driver_handoff_post_vm(&handoff.uart);
    // SAFETY: Caller upholds the one-time post-VM boot contract on the boot CPU after
    // `driver_handoff_early` (with the same valid `handoff`), after VM setup, before secondary CPUs
    // start, and before any `gic_*` hardware interface calls run.
    #[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
    unsafe {
        #[cfg(target_arch = "aarch64")]
        crate::generic_arm::dev_init::platform_driver_handoff_post_vm(&handoff.arch_handoff);
        #[cfg(target_arch = "riscv64")]
        crate::generic_riscv64::dev_init::platform_driver_handoff_post_vm(&handoff.arch_handoff);
    }
}

/// Initializes the kernel's drivers at the late stage (immediately after main platform
/// initialization, once the VM, heap, threading, and general kernel facilities are available), as
/// a function of the configurations described in the physboot handoff.
///
/// # Safety
///
/// Must be called once during late kernel boot, after [`driver_handoff_early`] and
/// [`driver_handoff_post_vm`] (passed the same `handoff`), heap initialization, and
/// resource-filter initialization, while temporary handoff memory remains mapped. The caller must
/// ensure:
/// - No concurrent UART RX/IRQ/poll-timer accesses occur before `uart_driver_handoff_late` starts
///   them.
/// - `handoff` contains valid physboot-supplied peripheral addresses.
/// - This call is ordered with respect to any `hw_rng_*` calls as required by `hw_rng_register`
///   (no concurrent `hw_rng_*` calls; happens-before both ways).
pub unsafe fn driver_handoff_late(handoff: &PhysHandoff) {
    // SAFETY: Caller upholds the one-time late boot contract, prior early/post-VM handoff with the
    // same `handoff`, temporary handoff memory mapping, valid physboot peripheral addresses, and
    // UART / `hw_rng_*` ordering preconditions.
    unsafe {
        uart_driver_handoff_late(&handoff.uart);
        #[cfg(target_arch = "aarch64")]
        crate::generic_arm::dev_init::platform_driver_handoff_late(&handoff.arch_handoff);
        #[cfg(target_arch = "riscv64")]
        crate::generic_riscv64::dev_init::platform_driver_handoff_late(&handoff.arch_handoff);
    }
}
