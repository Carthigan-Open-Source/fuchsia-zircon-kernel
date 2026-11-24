// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! C FFI entry points for ARM64 hypervisor VM exit handling.

use core::mem::MaybeUninit;

use zx_status::Status;
use zx_types::zx_port_packet_t;

use super::vmexit::{GichState, GuestState, timer_maybe_interrupt, vmexit_handler};
use crate::hypervisor::aspace::GuestPhysicalAspace;
use crate::hypervisor::trap_map::TrapMap;

/// FFI entry point for `timer_maybe_interrupt`.
///
/// # Safety
///
/// The caller must ensure that:
/// - `guest_state` is non-null, `align_of::<GuestState>()`-aligned, points to an initialized
///   `GuestState` (the upper 32 padding bits of `Algn32` need not be initialized per
///   [`super::vmexit::Algn32`]) within a single live allocation of at least
///   `size_of::<GuestState>()` bytes, and has no concurrent writes or `&mut GuestState` aliases for
///   the duration of this call.
/// - `gich_state` is non-null, 8-byte aligned (`align_of::<GichState>()`), points to a live,
///   initialized, pinned C++ `GichState` within a single allocation of at least
///   `size_of::<GichState>()` bytes, with no concurrent `&mut GichState`, move, or destruction for
///   the duration of this call.
// SAFETY: Symbol name is prefixed and unique across the kernel link unit.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_timer_maybe_interrupt(guest_state: &GuestState, gich_state: &GichState) {
    timer_maybe_interrupt(guest_state, gich_state);
}

/// FFI entry point for `vmexit_handler`.
///
/// # Safety
///
/// The caller must ensure that:
/// - `hcr` is non-null, `align_of::<u64>()`-aligned, points to an initialized `u64` within a single
///   live allocation of at least `size_of::<u64>()` bytes, with exclusive access (no concurrent
///   reads or writes) for the duration of this call.
/// - `guest_state` is non-null, `align_of::<GuestState>()`-aligned, points to an initialized
///   `GuestState` (the upper 32 padding bits of `Algn32` need not be initialized per
///   [`super::vmexit::Algn32`]) within a single live allocation of at least
///   `size_of::<GuestState>()` bytes, with exclusive access (no concurrent reads or writes) for the
///   duration of this call.
/// - `gich_state` is non-null, 8-byte aligned (`align_of::<GichState>()`), points to a live,
///   initialized, pinned C++ `GichState` within a single allocation of at least
///   `size_of::<GichState>()` bytes that remains live and pinned with no concurrent
///   `&mut GichState`, move, or destruction for the entire duration of this call (including while
///   blocked), and whose `lr_tracker_` bitmap is not concurrently mutated.
/// - `gpa` is non-null, `align_of::<GuestPhysicalAspace>()`-aligned, points to a live, initialized
///   `GuestPhysicalAspace` within a single allocation of at least
///   `size_of::<GuestPhysicalAspace>()` bytes with no concurrent `&mut GuestPhysicalAspace`,
///   destruction, or non-`UnsafeCell` writes for the entire duration of this call (including while
///   blocked).
/// - `traps` is non-null, `align_of::<TrapMap>()`-aligned, points to a live, initialized `TrapMap`
///   within a single allocation of at least `size_of::<TrapMap>()` bytes with no concurrent
///   `&mut TrapMap`, destruction, or non-`UnsafeCell` writes for the entire duration of this call
///   (including while blocked).
/// - `packet` is non-null, `align_of::<zx_port_packet_t>()`-aligned, and valid for exclusive
///   writes of `size_of::<zx_port_packet_t>()` bytes within a single live allocation for the
///   duration of this call (need not be initialized on entry).
/// - The calling thread is a running thread where blocking is permitted (`!arch_ints_disabled()`,
///   `!arch_blocking_disallowed()`, preemption enabled), with no spinlocks held and no active
///   `ChainLockTransaction`.
///
/// Postconditions on `packet`:
/// - When returning `Err(Status::NEXT)` (from `PSCI64_CPU_ON`, `ICC_SGI1R_EL1`, or
///   `ZX_GUEST_TRAP_MEM`), `packet` is fully initialized with all struct and union padding bytes
///   zeroed.
/// - On `ZX_GUEST_TRAP_BELL` traps, `packet` is also fully initialized (with all padding bytes
///   zeroed) before queuing to the port (including if `!trap.has_port()` returns
///   `Err(Status::BAD_STATE)`).
/// - On all other return paths, `packet` may remain uninitialized.
// SAFETY: Symbol name is prefixed and unique across the kernel link unit.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_vmexit_handler(
    hcr: &mut u64,
    guest_state: &mut GuestState,
    gich_state: &GichState,
    gpa: &GuestPhysicalAspace,
    traps: &TrapMap,
    packet: &mut MaybeUninit<zx_port_packet_t>,
) -> Result<(), Status> {
    // SAFETY: By `# Safety` preconditions on `rust_vmexit_handler`, `gich_state` is a non-null,
    // live, initialized, 8-byte-aligned, pinned `GichState` whose `lr_tracker_` is not concurrently
    // mutated during this call, and the calling thread is a running thread where blocking is
    // permitted (`!arch_ints_disabled()`, `!arch_blocking_disallowed()`, preemption enabled) with
    // no spinlocks held and no active `ChainLockTransaction`.
    unsafe { vmexit_handler(hcr, guest_state, gich_state, gpa, traps, packet) }
}
