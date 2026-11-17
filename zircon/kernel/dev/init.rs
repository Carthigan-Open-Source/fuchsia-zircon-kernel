// Copyright 2021 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Kernel driver handoff initialization stages, mirroring `<dev/init.h>`.

#[cfg(not(target_arch = "x86_64"))]
use handoff::ArchPhysHandoff;
use handoff::PhysHandoff;

use crate::platform_rs::debug::{
    uart_driver_handoff_early, uart_driver_handoff_late, uart_driver_handoff_post_vm,
};

/// These routines initialize the kernel's drivers, as a function of the
/// configurations described in the physboot hand-off, at two stages:
/// * "early" refers to immediately after early platform initialization, before
///   the VM and heap are set up;
/// * "post vm" refers to immediately after the main virtual memory system is
///   initialized, so drivers can use the VM to map physical memory.
/// * "late" refers to immediately after the main platform initialization, once
///   the VM, the heap, threading, and general kernel facilities are available.
///
/// # Safety
///
/// Must be called once during early kernel boot with the valid physboot `handoff` reference.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn DriverHandoffEarly(handoff: &PhysHandoff) {
    // SAFETY: `handoff` is the valid physboot handoff structure for the early handoff stage.
    unsafe {
        uart_driver_handoff_early(&handoff.uart);
        #[cfg(not(target_arch = "x86_64"))]
        PlatformDriverHandoffEarly(&handoff.arch_handoff);
    }
}

/// Initializes the kernel's drivers at the "post vm" stage (immediately after the main virtual
/// memory system is initialized, so drivers can use the VM to map physical memory), as a function
/// of the configurations described in the physboot hand-off.
///
/// # Safety
///
/// Must be called once during post-VM kernel boot with the valid physboot `handoff` reference.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn DriverHandoffPostVm(handoff: &PhysHandoff) {
    uart_driver_handoff_post_vm(&handoff.uart);
    #[cfg(not(target_arch = "x86_64"))]
    // SAFETY: `handoff` is the valid physboot handoff structure for the post-VM handoff stage.
    unsafe {
        PlatformDriverHandoffPostVm(&handoff.arch_handoff);
    }
}

/// Initializes the kernel's drivers at the "late" stage (immediately after the main platform
/// initialization, once the VM, the heap, threading, and general kernel facilities are available),
/// as a function of the configurations described in the physboot hand-off.
///
/// # Safety
///
/// Must be called once during late kernel boot with the valid physboot `handoff` reference.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn DriverHandoffLate(handoff: &PhysHandoff) {
    // SAFETY: `handoff` is the valid physboot handoff structure for the late handoff stage.
    unsafe {
        uart_driver_handoff_late(&handoff.uart);
        #[cfg(not(target_arch = "x86_64"))]
        PlatformDriverHandoffLate(&handoff.arch_handoff);
    }
}

#[cfg(not(target_arch = "x86_64"))]
unsafe extern "C" {
    /// Early platform-specific driver initialization routine.
    fn PlatformDriverHandoffEarly(arch_handoff: &ArchPhysHandoff);
    /// Post-VM platform-specific driver initialization routine.
    fn PlatformDriverHandoffPostVm(arch_handoff: &ArchPhysHandoff);
    /// Late platform-specific driver initialization routine.
    fn PlatformDriverHandoffLate(arch_handoff: &ArchPhysHandoff);
}
