// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! FFI wrappers for C++ `el2_cpu_state.cc` VMID allocation.

// TODO(https://fxbug.dev/572853263): Remove once `el2_cpu_state.cc` is ported to Rust.

use guest_bindings as bindings;
use zx_status::Status;

/// Allocates a VMID for a new guest, initializing `El2CpuState` if this is the first active guest.
///
/// # Safety
///
/// The caller must ensure:
///
/// - The kernel is executing at EL2 with `FEAT_VHE` enabled (`arm64_get_boot_el() >= 2 &&
///   arm64_mmu_features_vhe()`).
/// - Early platform/GIC initialization (`platform_driver_handoff_early` /
///   `platform_driver_handoff_post_vm`, registering the GIC with `pdev_interrupt` and
///   `arm_gic_hw_interface_register`) and `LK_INIT_LEVEL_SMP_READY` have been reached so all
///   boot CPUs are online and `unmask_interrupt(kMaintenanceVector)` / `mp_sync_exec` are
///   valid, with no CPU hotplug or cold secondary-CPU bringup while guests are active.
/// - This is called in a normal thread context (`!ints_disabled()`, `!blocking_disallowed()`, and
///   no spinlocks held) so `GuestMutex` can be acquired.
///
/// Postconditions:
///
/// - On `Ok(vmid)`, `El2CpuState` is active (with `VTCR_EL2`, including `VTCR_EL2.VS` matching
///   the returned VMID's width, configured and `kMaintenanceVector` unmasked on all CPUs online at
///   creation, and on all online CPUs provided no CPU hotplug or cold secondary-CPU bringup
///   occurs) and stays active until `free_vmid(vmid)` is called.
/// - `vmid` is a freshly allocated, non-zero VMID that fits within the active hardware VMID width
///   (`1..=u8::MAX as u16`, or `1..u16::MAX` when 16-bit VMIDs are enabled in `VTCR_EL2.VS`) and
///   will not be returned by another [`alloc_vmid`] call until freed via [`free_vmid`].
// TODO(https://fxbug.dev/572853263): Coordinate `El2CpuState` with `HotplugLock` / secondary-CPU
// bringup when porting `el2_cpu_state.cc` so CPU hotplug and suspend/resume are safe while guests
// are active.
pub(super) unsafe fn alloc_vmid() -> Result<u16, Status> {
    let mut vmid = 0;
    // SAFETY: `vmid` is a valid, aligned, writable out-pointer to a `u16` local, and the caller
    // upholds the EL2/VHE, post-SMP-ready/no-hotplug, and normal-thread-context preconditions
    // required by `El2CpuState::Create` and `GuestMutex` in `cpp_alloc_vmid`.
    Status::ok(unsafe { bindings::cpp_alloc_vmid(&mut vmid) })?;
    Ok(vmid)
}

/// Frees a VMID previously allocated by [`alloc_vmid`].
///
/// # Safety
///
/// The caller must ensure:
///
/// - `id` is a currently allocated VMID returned by [`alloc_vmid`] that has not yet been freed
///   and is no longer in use by any `Vcpu` or active `GuestPhysicalAspace`.
/// - This is called in a normal thread context (`!ints_disabled()`, `!blocking_disallowed()`, and
///   no spinlocks held) so `GuestMutex` can be acquired.
pub(super) unsafe fn free_vmid(id: u16) -> Result<(), Status> {
    // SAFETY: The caller upholds that `id` is a currently allocated, unfreed VMID returned by
    // `alloc_vmid` and is no longer in use by any `Vcpu` or active `GuestPhysicalAspace`, and that
    // this runs in a normal thread context. Because `id` is still allocated, `num_guests >= 1` and
    // `el2_cpu_state` is non-null in `el2_cpu_state.cc` until this call decrements `num_guests`.
    Status::ok(unsafe { bindings::cpp_free_vmid(id) })
}
