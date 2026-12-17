// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::dispatcher::{Dispatcher, DispatcherKind, DispatcherOps};
use core::ptr::NonNull;
use fbl::{HasRefCount, Recyclable, RefPtr};
use pin_init::PinInit;
use zx_types::zx_signals_t;

unsafe extern "C" {
    pub(super) fn cpp_process_dispatcher_delete(disp: *mut Dispatcher);
    pub(super) fn cpp_thread_dispatcher_delete(disp: *mut Dispatcher);
    pub(super) fn cpp_vm_object_dispatcher_delete(disp: *mut Dispatcher);
    pub(super) fn cpp_channel_dispatcher_delete(disp: *mut Dispatcher);
    pub(super) fn cpp_event_dispatcher_delete(disp: *mut Dispatcher);
    pub(super) fn cpp_port_dispatcher_delete(disp: *mut Dispatcher);
    pub(super) fn cpp_interrupt_dispatcher_delete(disp: *mut Dispatcher);
    pub(super) fn cpp_log_dispatcher_delete(disp: *mut Dispatcher);
    pub(super) fn cpp_socket_dispatcher_delete(disp: *mut Dispatcher);
    pub(super) fn cpp_resource_dispatcher_delete(disp: *mut Dispatcher);
    pub(super) fn cpp_event_pair_dispatcher_delete(disp: *mut Dispatcher);
    pub(super) fn cpp_job_dispatcher_delete(disp: *mut Dispatcher);
    pub(super) fn cpp_vm_address_region_dispatcher_delete(disp: *mut Dispatcher);
    pub(super) fn cpp_fifo_dispatcher_delete(disp: *mut Dispatcher);
    pub(super) fn cpp_guest_dispatcher_delete(disp: *mut Dispatcher);
    pub(super) fn cpp_vcpu_dispatcher_delete(disp: *mut Dispatcher);
    pub(super) fn cpp_timer_dispatcher_delete(disp: *mut Dispatcher);
    pub(super) fn cpp_iommu_dispatcher_delete(disp: *mut Dispatcher);
    pub(super) fn cpp_bus_transaction_initiator_dispatcher_delete(disp: *mut Dispatcher);
    pub(super) fn cpp_profile_dispatcher_delete(disp: *mut Dispatcher);
    pub(super) fn cpp_pinned_memory_token_dispatcher_delete(disp: *mut Dispatcher);
    pub(super) fn cpp_suspend_token_dispatcher_delete(disp: *mut Dispatcher);
    pub(super) fn cpp_pager_dispatcher_delete(disp: *mut Dispatcher);
    pub(super) fn cpp_exception_dispatcher_delete(disp: *mut Dispatcher);
    pub(super) fn cpp_clock_dispatcher_delete(disp: *mut Dispatcher);
    pub(super) fn cpp_stream_dispatcher_delete(disp: *mut Dispatcher);
    pub(super) fn cpp_msi_dispatcher_delete(disp: *mut Dispatcher);
    pub(super) fn cpp_io_buffer_dispatcher_delete(disp: *mut Dispatcher);
    pub(super) fn cpp_counter_dispatcher_delete(disp: *mut Dispatcher);
    pub(super) fn cpp_io_buffer_shared_region_dispatcher_delete(disp: *mut Dispatcher);
    pub(super) fn cpp_sampler_dispatcher_delete(disp: *mut Dispatcher);
    pub(super) fn cpp_memory_stall_event_dispatcher_delete(disp: *mut Dispatcher);
}

#[cold]
#[inline(never)]
fn invalid_dispatcher_kind(kind: u8) -> ! {
    panic!("invalid DispatcherKind: {kind:#x}");
}

/// Initializes a [`Dispatcher`] in place inside a concrete C++ dispatcher's offset-0 storage, and
/// exposes the enclosing allocation's provenance so Rust concrete facades (whose references grant
/// access only to the 40-byte `Dispatcher` base) can recover provenance over the full subclass
/// allocation via `core::ptr::with_exposed_provenance`.
///
/// # Panics
///
/// Panics if `kind` is not a valid [`DispatcherKind`] discriminant.
///
/// # Safety
///
/// - `disp` must be non-null, 8-byte aligned, writable for `size_of::<Dispatcher>()` bytes at
///   offset 0 of a concrete C++ dispatcher allocation matching `kind`, and remain pinned in place
///   until [`rust_dispatcher_destroy`] runs.
/// - `kind` must match the enclosing C++ dispatcher class.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_dispatcher_init(disp: *mut Dispatcher, kind: u8, signals: zx_signals_t) {
    let Some(kind) = DispatcherKind::from_raw(kind) else {
        invalid_dispatcher_kind(kind);
    };
    // Expose whole-allocation provenance before initializing the 40-byte base subobject.
    disp.expose_provenance();
    // SAFETY:
    // - `disp.expose_provenance()` above exposed the enclosing C++ dispatcher allocation's
    //   provenance, and the caller guarantees `disp` is at offset 0 of a pinned, live concrete C++
    //   dispatcher allocation matching `kind`, satisfying `Dispatcher::init`.
    // - `__pinned_init` is used directly because `InPlaceWrite::write_pin_init` requires
    //   `&'static mut MaybeUninit<T>`. Caller guarantees `disp` is non-null, 8-byte aligned,
    //   writable for `size_of::<Dispatcher>()` bytes, and remains pinned until
    //   `rust_dispatcher_destroy`.
    let Ok(()) = unsafe { Dispatcher::init(kind, signals).__pinned_init(disp) };
}

/// Destroys a [`Dispatcher`] in place inside a concrete C++ dispatcher's offset-0 storage.
///
/// # Safety
///
/// `disp` must point with exclusive access to a pinned [`Dispatcher`] initialized by
/// [`rust_dispatcher_init`], with no active observers or deletion-list links, and must not be
/// accessed again after this call.
// Not inlined: prevents cross-language ThinLTO from duplicating `Dispatcher::drop` (canary
// check/zeroing, debug drop assertions, and per-CPU kcounter increment) across every inlined
// concrete destructor arm of `Dispatcher::destroy_deferred`.
#[inline(never)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_dispatcher_destroy(disp: *mut Dispatcher) {
    // SAFETY: Caller guarantees exclusive access to an initialized, pinned `Dispatcher` that will
    // not be accessed again.
    unsafe {
        core::ptr::drop_in_place(disp);
    }
}

/// Increments the intrusive reference count of `dispatcher`.
#[unsafe(no_mangle)]
extern "C" fn rust_dispatcher_add_ref(dispatcher: &Dispatcher) {
    RefPtr::add_ref(dispatcher);
}

/// Decrements the intrusive reference count of `dispatcher`, returning `true` if the count
/// reached zero and the caller must recycle `dispatcher` via [`rust_dispatcher_recycle`].
///
/// Takes a raw pointer rather than `&Dispatcher` because once the atomic decrement publishes a
/// non-final release, another thread holding the remaining reference may drop it and free the
/// enclosing dispatcher before this function returns.
///
/// # Safety
///
/// - `dispatcher` must be non-null, properly aligned, and point to a live, initialized
///   [`Dispatcher`] that remains live until the atomic decrement completes.
/// - The caller must own one logical reference to `dispatcher` (transferring it into this call)
///   and must not access `dispatcher` through that reference afterwards unless this call returns
///   `true`, in which case the caller now holds unique ownership and must pass `dispatcher` to
///   [`rust_dispatcher_recycle`].
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_dispatcher_release(dispatcher: *const Dispatcher) -> bool {
    // SAFETY: Caller guarantees `dispatcher` is non-null, properly aligned, and points to a live,
    // initialized `Dispatcher` until the atomic decrement completes, and transfers ownership of
    // one logical reference into this call.
    unsafe { Dispatcher::release_raw(dispatcher) }
}

/// Adopts a freshly constructed `dispatcher` into its first `RefPtr`.
///
/// # Safety
///
/// `dispatcher` must have been freshly initialized by [`rust_dispatcher_init`] and not yet
/// adopted, with no concurrent access to its reference count.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_dispatcher_adopt(dispatcher: &Dispatcher) {
    // SAFETY: Caller guarantees `dispatcher` is unadopted with no concurrent refcount access.
    unsafe {
        dispatcher.ref_count().adopt();
    }
}

/// Recycles `dispatcher` after its reference count reached zero, enqueuing it onto the current
/// thread's deferred deletion queue (or draining iteratively if no scope is active).
///
/// # Safety
///
/// - `dispatcher` must point to a live, uniquely owned (`refcount == 0`) `Dispatcher` at offset 0
///   of its concrete C++ dispatcher allocation (whose provenance was exposed by
///   [`rust_dispatcher_init`]), with an unqueued `delete_node`.
/// - Must be called on an initialized `Thread` in blockable thread context
///   (`!blocking_disallowed()`), without aliasing Rust references to any installed
///   `DeferredDeleteScope`.
/// - If no `DeferredDeleteScope` is active on the calling thread, interrupts must be enabled (once
///   the scheduler is active on the calling CPU) and no spinlocks, `ChainLockTransaction`, or
///   locks conflicting with concrete dispatcher destructors may be held.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_dispatcher_recycle(dispatcher: NonNull<Dispatcher>) {
    // SAFETY: Caller guarantees `dispatcher` is uniquely owned at refcount 0 with an unqueued
    // `delete_node`, on an initialized `Thread` in blockable context with drain-safe
    // interrupts/locks when no `DeferredDeleteScope` is active.
    unsafe {
        <Dispatcher as Recyclable>::recycle(dispatcher);
    }
}

/// Returns the current handle count of `dispatcher`.
#[unsafe(no_mangle)]
extern "C" fn rust_dispatcher_current_handle_count(dispatcher: &Dispatcher) -> u32 {
    dispatcher.current_handle_count()
}

/// Tells `dispatcher` that its last handle has gone away.
#[unsafe(no_mangle)]
pub(super) extern "C" fn rust_dispatcher_on_zero_handles(dispatcher: &Dispatcher) {
    dispatcher.on_zero_handles();
}
