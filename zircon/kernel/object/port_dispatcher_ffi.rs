// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::handle::KernelHandle;
use super::port_dispatcher::{PortDispatcher, PortDispatcherState, PortPacket};
use core::mem::MaybeUninit;
use core::ptr::NonNull;
use zx_types::zx_status_t;

crate::object::dispatcher::impl_dispatcher_state_init!(
    PortDispatcher,
    PortDispatcherState,
    options: u32,
);

// C++ FFI declarations
unsafe extern "C" {
    /// Allocates and initializes a new `PortDispatcher` wrapped in `handle_out`.
    ///
    /// # Safety
    ///
    /// `handle_out` must be non-null, properly aligned, and point to writable uninitialized
    /// storage for a `KernelHandle<PortDispatcher>`.
    pub(super) fn cpp_port_dispatcher_create(
        options: u32,
        handle_out: *mut MaybeUninit<KernelHandle<PortDispatcher>>,
    ) -> zx_status_t;
}

/// Queues a port packet to the port.
///
/// # Safety
///
/// `disp` must be a valid, initialized `PortDispatcher`, and `port_packet` must be null or point
/// to a valid, initialized `PortPacket` that satisfies [`PortDispatcher::queue`]'s safety
/// preconditions (not in any container, and allocated from a `PortAllocator` that remains live
/// until `port_packet` is freed via [`PortPacket::free`] or confirmed canceled via
/// [`PortDispatcher::cancel_queued_packet`] returning `true`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_port_dispatcher_queue(
    disp: &PortDispatcher,
    port_packet: *mut PortPacket,
) -> zx_status_t {
    let Some(port_packet) = NonNull::new(port_packet) else {
        return zx_status::Status::INVALID_ARGS.into_raw();
    };
    let res = {
        // SAFETY: `disp` is valid and `port_packet` is non-null and satisfies
        // `PortDispatcher::queue`'s container and allocator-lifetime preconditions per the caller
        // contract.
        unsafe { disp.queue(port_packet) }
    };
    zx_status::Status::result_into_raw(res)
}

/// Cancels a specific queued port packet.
///
/// # Safety
///
/// `disp` must be a valid, initialized `PortDispatcher`, and `port_packet` must point to a valid
/// `PortPacket` that is either not in any container or queued on `disp`, and whose `allocator`
/// (if non-null) points to a live `PortAllocator`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_port_dispatcher_cancel_queued_packet(
    disp: &PortDispatcher,
    port_packet: *mut PortPacket,
) -> bool {
    // SAFETY: Caller guarantees `port_packet` validity.
    unsafe { disp.cancel_queued_packet(port_packet) }
}
