// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use fbl::RefPtr;
use zx_types::{zx_off_t, zx_status_t};

use super::KernelHandle;
use super::stream_dispatcher::{StreamDispatcher, StreamDispatcherState, StreamOptions};
use crate::vm::stream_size_manager::StreamSizeManager;
use crate::vm::vm_object_paged::VmObjectPaged;
use core::mem::MaybeUninit;

// C++ FFI declarations
#[allow(improper_ctypes)]
unsafe extern "C" {
    /// Allocates a C++ `StreamDispatcher` around a Rust `StreamDispatcherState`.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// - `vmo` must be non-null, meet [`VmObjectPaged::from_raw`]'s contract and transfer one
    ///   reference count. The new dispatcher takes that reference if the function returns
    ///   `ZX_OK`; otherwise it stays with the caller.
    /// - `stream_size_manager` must be a non-null pointer exported from a
    ///   `RefPtr<StreamSizeManager>`, whose reference count it transfers to C++ unconditionally.
    /// - `handle_out` must be a non-null, aligned pointer to writable, uninitialized memory for a
    ///   `KernelHandle<StreamDispatcher>`. On `ZX_OK`, `*handle_out` is initialized with a valid
    ///   handle.
    pub(crate) fn cpp_stream_dispatcher_create(
        options: u32,
        vmo: *mut VmObjectPaged,
        stream_size_manager: *mut StreamSizeManager,
        seek: zx_off_t,
        handle_out: *mut MaybeUninit<KernelHandle<StreamDispatcher>>,
    ) -> zx_status_t;
}

// Trampoline callbacks from C++ into Rust StreamDispatcherState

/// Initializes a `StreamDispatcherState` in place.
///
/// # Safety
///
/// - `state` must point to uninitialized memory of at least `StreamDispatcherState` size and align.
/// - `vmo` must be a non-null, properly aligned pointer to a live, fully initialized
///   C++-heap-allocated `VmObjectPaged` whose offset-0 allocation provenance was exposed at
///   construction via `rust_vm_object_expose_provenance` and that is recyclable via
///   `cpp_vm_object_paged_free`, transferring ownership of one already-adopted reference count.
/// - `stream_size_manager` must be a valid non-null `StreamSizeManager` pointer transferring
///   ownership of one `RefPtr` count.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_stream_dispatcher_state_init(
    state: *mut StreamDispatcherState,
    options: u32,
    seek: zx_off_t,
    vmo: *mut VmObjectPaged,
    stream_size_manager: *mut StreamSizeManager,
) {
    // SAFETY: Forwarded from `# Safety`: `state` points to an uninitialized `opaque_storage_`
    // buffer of sufficient size and alignment; `vmo` is a non-null, aligned, live, fully
    // initialized C++-heap-allocated `VmObjectPaged` with exposed allocation provenance and one
    // transferred already-adopted refcount; and `stream_size_manager` is an exported `RefPtr`.
    unsafe {
        let vmo = VmObjectPaged::from_raw(vmo).expect("vmo must not be null");
        let stream_size_manager = RefPtr::try_from_raw(stream_size_manager)
            .expect("stream_size_manager must not be null");
        let _ = pin_init::PinInit::__pinned_init(
            StreamDispatcherState::init(
                StreamOptions::from(options),
                seek,
                vmo,
                stream_size_manager,
            ),
            state,
        );
    }
}
