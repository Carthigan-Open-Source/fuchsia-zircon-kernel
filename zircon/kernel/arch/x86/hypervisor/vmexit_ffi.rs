// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use zx_status::Status;
use zx_types::{zx_port_packet_t, zx_status_t};

use super::pv::PvClockState;
use super::vcpu::LocalApicState;
use super::vmcs::AutoVmcs;
use super::vmexit::vmexit_handler;
use super::vmx_state::GuestState;
use crate::hypervisor::aspace::GuestPhysicalAspace;
use crate::hypervisor::trap_map::TrapMap;

// TODO(https://fxbug.dev/576430432): Remove once vcpu.cc is ported to Rust.

/// FFI entry point for [`vmexit_handler`].
///
/// # Safety
///
/// - `vmcs`, `guest_state`, `pv_clock`, and `packet` must be non-null, properly aligned, and point
///   to valid, initialized values (including a valid `zx_packet_type_t` discriminant in `packet`)
///   with exclusive access for the duration of the call.
/// - `local_apic_state`, `gpa`, and `traps` must be non-null, properly aligned, and point to
///   valid, initialized values with no concurrent mutable access for the duration of the call.
/// - All safety preconditions of [`vmexit_handler`] must hold.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_vmexit_handler(
    vmcs: &mut AutoVmcs,
    guest_state: &mut GuestState,
    local_apic_state: &LocalApicState,
    pv_clock: &mut PvClockState,
    gpa: &GuestPhysicalAspace,
    traps: &TrapMap,
    packet: &mut zx_port_packet_t,
) -> zx_status_t {
    // SAFETY: The caller upholds the pointer/reference validity, initialization, aliasing, and
    // [`vmexit_handler`] preconditions documented in `# Safety`.
    Status::result_into_raw(unsafe {
        vmexit_handler(vmcs, guest_state, local_apic_state, pv_clock, gpa, traps, packet)
    })
}
