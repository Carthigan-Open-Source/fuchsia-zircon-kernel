// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::handle::{Handle, HandleRef, KernelHandle};
use super::port_dispatcher::{
    PortDispatcher, PortDispatcherState, PortObserver, PortPacket, PortSignalObserver,
};
use crate::kernel::owned_wait_queue::OwnedWaitQueue;
use core::mem::MaybeUninit;
use core::ptr::NonNull;
use zx_types::{zx_signals_t, zx_status_t};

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

    /// Initializes a C++ `PortSignalObserver` in place with `options`.
    ///
    /// # Safety
    ///
    /// `observer` must be non-null, properly aligned, and point to writable uninitialized storage
    /// for a `PortSignalObserver`, and `(options & SignalObserver::kTypeMask)` must be zero.
    pub(super) fn cpp_port_signal_observer_init(
        observer: *mut MaybeUninit<PortSignalObserver>,
        options: u32,
    );

    /// Destroys an initialized C++ `PortSignalObserver` in place.
    ///
    /// # Safety
    ///
    /// `observer` must be non-null, properly aligned, and point to an initialized
    /// `PortSignalObserver` that is no longer registered with any `Dispatcher` and will not be
    /// accessed again.
    pub(super) fn cpp_port_signal_observer_destroy(observer: *mut PortSignalObserver);
}

/// Handles zero handles condition for the port dispatcher.
///
/// # Safety
///
/// `disp` must be a valid, initialized `PortDispatcher`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_port_dispatcher_on_zero_handles(disp: &PortDispatcher) {
    disp.on_zero_handles();
}

/// Invoked by C++ `PortSignalObserver::OnMatchImpl` when watched signals match.
///
/// # Safety
///
/// - `observer` must be non-null, properly aligned, and point to the `signal_observer` field at
///   offset 0 of a valid, live `PortObserver` with write provenance over the entire
///   `PortObserver` allocation and no aliasing references, and the watched `Dispatcher`'s lock
///   must be held (with no spinlocks held or active `ChainLockTransaction` on the current CPU).
/// - `queue_to_own` must be either null or a properly aligned pointer to an initialized
///   `OwnedWaitQueue` that remains live and unaliased by any `&mut OwnedWaitQueue` for the
///   duration of the call.
/// - This call may destroy `observer`, so the caller must not access `observer` afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_port_observer_on_match(
    observer: *mut PortSignalObserver,
    options: u32,
    signals: zx_signals_t,
    queue_to_own: *mut OwnedWaitQueue,
) {
    let queue_to_own = {
        // SAFETY: By the caller contract, `queue_to_own` is either null or a properly aligned
        // pointer to an initialized `OwnedWaitQueue` that remains live with no exclusive `&mut`
        // alias for the duration of this call (all `OwnedWaitQueue` bytes are interior-mutable).
        unsafe { queue_to_own.as_ref() }
    };
    // SAFETY: `signal_observer` is at offset 0 of `#[repr(C)]` `PortObserver` (verified by
    // `offset_of!` in `port_dispatcher.rs`), and the caller guarantees `observer` is non-null,
    // aligned, unaliased, points to a live `PortObserver` with write provenance over the whole
    // `PortObserver` allocation, holds the watched `Dispatcher`'s lock (with no spinlocks held or
    // active `ChainLockTransaction`), and does not access `observer` afterwards.
    unsafe {
        PortObserver::on_match(observer.cast::<PortObserver>(), options, signals, queue_to_own);
    }
}

/// Invoked by C++ `PortSignalObserver::OnCancelImpl` when the watched handle is closed.
///
/// # Safety
///
/// - `observer` must be non-null, properly aligned, and point to the `signal_observer` field at
///   offset 0 of a valid, live `PortObserver` with write provenance over the entire
///   `PortObserver` allocation and no aliasing references, and the watched `Dispatcher`'s lock
///   must be held (with no spinlocks held or active `ChainLockTransaction` on the current CPU).
/// - This call may destroy `observer`, so the caller must not access `observer` afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_port_observer_on_cancel(
    observer: *mut PortSignalObserver,
    signals: zx_signals_t,
) {
    // SAFETY: `signal_observer` is at offset 0 of `#[repr(C)]` `PortObserver` (verified by
    // `offset_of!` in `port_dispatcher.rs`), and the caller guarantees `observer` is non-null,
    // aligned, unaliased, points to a live `PortObserver` with write provenance over the whole
    // `PortObserver` allocation, holds the watched `Dispatcher`'s lock (with no spinlocks held or
    // active `ChainLockTransaction`), and does not access `observer` afterwards.
    unsafe {
        PortObserver::on_cancel(observer.cast::<PortObserver>(), signals);
    }
}

/// Invoked by C++ `PortSignalObserver::MatchesKeyImpl` to check whether `observer` matches
/// `(port, key)`.
///
/// # Safety
///
/// `observer` must be non-null, properly aligned, and point to the `signal_observer` field at
/// offset 0 of a valid, live `PortObserver` with provenance over the entire `PortObserver`
/// allocation and no exclusive `&mut PortObserver` alias for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_port_observer_matches_key(
    observer: *const PortSignalObserver,
    port: *const core::ffi::c_void,
    key: u64,
) -> bool {
    // SAFETY: `signal_observer` is at offset 0 of `#[repr(C)]` `PortObserver` (verified by
    // `offset_of!` in `port_dispatcher.rs`), and the caller guarantees `observer` is non-null,
    // aligned, and points to a live `PortObserver` with whole-object provenance and no exclusive
    // `&mut` alias during this call (mutable fields are wrapped in `UnsafeCell`).
    unsafe { (*observer.cast::<PortObserver>()).matches_key(port, key) }
}

/// Creates and initializes a `PortObserver` registered with `disp`, returning its
/// `PortSignalObserver` base pointer through `out_observer`.
///
/// # Safety
///
/// `disp` must be a valid, initialized `PortDispatcher`.
/// `handle` must point to a valid `Handle` and the caller must hold a read lock on the handle
/// table containing it for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_port_dispatcher_make_observer(
    disp: &PortDispatcher,
    options: u32,
    handle: &Handle,
    key: u64,
    signals: zx_signals_t,
    out_observer: &mut *mut PortSignalObserver,
) -> zx_status_t {
    let handle = {
        // SAFETY: `handle` is a live `Handle` and the caller guarantees the handle table lock is
        // held for the duration of this call, which bounds the borrow.
        unsafe { HandleRef::from_raw(NonNull::from(handle)) }
    };
    zx_status::Status::result_into_raw(disp.make_observer(options, handle, key, signals).map(
        |observer| {
            *out_observer = observer.as_ptr().cast::<PortSignalObserver>();
        },
    ))
}

/// Queues a port packet to the port.
///
/// # Safety
///
/// `disp` must be a valid, initialized `PortDispatcher`, and `port_packet` must be null or point
/// to a valid, initialized `PortPacket` that is not in any container.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_port_dispatcher_queue(
    disp: &PortDispatcher,
    port_packet: *mut PortPacket,
) -> zx_status_t {
    let Some(port_packet) = NonNull::new(port_packet) else {
        return zx_status::Status::INVALID_ARGS.into_raw();
    };
    let res = {
        // SAFETY: `disp` is valid and `port_packet` is non-null and valid per the caller contract.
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
