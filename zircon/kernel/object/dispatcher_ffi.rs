// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::dispatcher::{Dispatcher, DispatcherOps};
use super::signal_observer::SignalObserver;
use crate::kernel::deferred_deleter::DeferredDeleteNode;
use core::ptr::NonNull;
use fbl::DoublyLinkedList;
use pin_init::PinInit;

unsafe extern "C" {
    pub(crate) fn cpp_dispatcher_recycle(dispatcher: *mut Dispatcher);
    pub(super) fn cpp_dispatcher_get_delete_node(
        disp: NonNull<Dispatcher>,
    ) -> NonNull<DeferredDeleteNode>;
    pub(super) fn cpp_dispatcher_destroy_deferred(disp: NonNull<Dispatcher>);
}

/// Exposes the provenance of the allocation that holds a freshly constructed C++ `Dispatcher`, so
/// that Rust concrete facades and `<Dispatcher as Recyclable>::recycle` (whose references or
/// `RefPtr::from_ref` pointers grant access only to the 48-byte `Dispatcher` base) can recover
/// provenance over the enclosing C++ subclass allocation via
/// `core::ptr::with_exposed_provenance[_mut]`.
///
/// The C++ `Dispatcher` constructor calls this through the `extern "C"` declaration in
/// `zircon/kernel/object/include/object/dispatcher.h`.
#[unsafe(no_mangle)]
extern "C" fn rust_dispatcher_expose_provenance(dispatcher: *const Dispatcher) {
    let _ = dispatcher.expose_provenance();
}

/// Initializes `Dispatcher::observers` in place for the C++ `Dispatcher` constructor.
///
/// # Safety
///
/// `observers` must be non-null, properly aligned, and point to writable uninitialized storage for
/// a `DoublyLinkedList<*mut SignalObserver>` that stays pinned in place until
/// [`rust_dispatcher_observers_destroy`] runs.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_dispatcher_observers_init(
    observers: *mut DoublyLinkedList<*mut SignalObserver>,
) {
    // SAFETY: `__pinned_init` is used directly because `InPlaceWrite::write_pin_init` requires
    // `&'static mut MaybeUninit<T>`. The caller guarantees `observers` is valid, aligned, writable
    // uninitialized storage that remains pinned until `rust_dispatcher_observers_destroy`.
    let Ok(()) = unsafe { DoublyLinkedList::new().__pinned_init(observers) };
}

/// Destroys `Dispatcher::observers` in place for the C++ `Dispatcher` destructor.
///
/// # Safety
///
/// `observers` must point to a pinned `DoublyLinkedList<*mut SignalObserver>` initialized by
/// [`rust_dispatcher_observers_init`] with exclusive access, and must not be accessed again after
/// this call.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_dispatcher_observers_destroy(
    observers: *mut DoublyLinkedList<*mut SignalObserver>,
) {
    // SAFETY: Caller guarantees exclusive access to an initialized, pinned
    // `DoublyLinkedList<*mut SignalObserver>` that will not be accessed again.
    unsafe {
        core::ptr::drop_in_place(observers);
    }
}

/// Returns the KOID of `dispatcher`, for the C++ `Dispatcher::get_koid()`.
#[unsafe(no_mangle)]
extern "C" fn rust_dispatcher_get_koid(dispatcher: &Dispatcher) -> zx_types::zx_koid_t {
    dispatcher.get_koid()
}

/// Returns the current handle count of `dispatcher`, for the C++
/// `Dispatcher::current_handle_count()`.
#[unsafe(no_mangle)]
extern "C" fn rust_dispatcher_current_handle_count(dispatcher: &Dispatcher) -> u32 {
    dispatcher.current_handle_count()
}

/// Tells `dispatcher` that its last handle has gone away, for the C++
/// `Dispatcher::on_zero_handles()`.
#[unsafe(no_mangle)]
pub(super) extern "C" fn rust_dispatcher_on_zero_handles(dispatcher: &Dispatcher) {
    dispatcher.on_zero_handles();
}
