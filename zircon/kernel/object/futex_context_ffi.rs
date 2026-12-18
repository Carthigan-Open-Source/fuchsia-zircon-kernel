// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::futex_context::{FutexContext, ProcessType};
use core::ffi::c_void;
use core::pin::Pin;
use pin_init::PinInit;
use zx_status::Status;
use zx_types::zx_status_t;

/// Initializes a `FutexContext` in-place within `storage`.
///
/// # Safety
///
/// `storage` must point to valid, properly aligned, uninitialized memory of size
/// `kFutexContextStorageSize` that will remain pinned until `rust_futex_context_drop_storage` is
/// called.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_futex_context_init_storage(storage: *mut c_void) {
    let init = FutexContext::new();
    // SAFETY: `storage` is a valid, aligned pointer to uninitialized `FutexContext` storage, and
    // `FutexContext::new()` is infallible.
    unsafe {
        let _ = init.__pinned_init(storage.cast::<FutexContext>());
    }
}

/// Drops a `FutexContext` in-place within `storage`.
///
/// # Safety
///
/// `storage` must point to a valid, initialized `FutexContext` previously initialized by
/// `rust_futex_context_init_storage`, and must not be used after this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_futex_context_drop_storage(storage: *mut c_void) {
    // SAFETY: The caller guarantees `storage` points to a valid, initialized `FutexContext`.
    unsafe {
        core::ptr::drop_in_place(storage.cast::<FutexContext>());
    }
}

/// Initializes the active futex bucket array of `FutexContext` for the given `process_type`.
///
/// # Safety
///
/// `ctx` must reference a valid, initialized, pinned `FutexContext` with exclusive access during
/// process initialization.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_futex_context_init(
    ctx: &mut FutexContext,
    process_type: ProcessType,
) -> zx_status_t {
    // SAFETY: `ctx` is a valid, pinned `FutexContext` embedded in `ShareableProcessState`.
    let ctx = unsafe { Pin::new_unchecked(ctx) };
    Status::result_into_raw(ctx.init(process_type))
}
