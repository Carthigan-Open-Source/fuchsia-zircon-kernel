// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::handle::KernelHandle;
use super::vm_object_dispatcher::{InitialMutability, VmObjectDispatcher, VmObjectDispatcherState};
use crate::vm::stream_size_manager::StreamSizeManager;
use crate::vm::vm_object::{VmObject, VmObjectChildObserver};
use core::mem::MaybeUninit;
use fbl::RefPtr;
use zx_types::zx_status_t;

#[allow(improper_ctypes)]
unsafe extern "C" {
    /// Calls into C++ to allocate and initialize a `VmObjectDispatcher`.
    pub(crate) fn cpp_vm_object_dispatcher_create(
        raw_vmo: *mut VmObject,
        raw_ssm: *mut StreamSizeManager,
        initial_mutability: InitialMutability,
        out_handle: *mut MaybeUninit<KernelHandle<VmObjectDispatcher>>,
    ) -> zx_status_t;

    /// Returns the `VmObjectChildObserver` embedded in `disp`, which lives as long as `disp` and
    /// whose `OnZeroChild()` calls [`rust_vm_object_dispatcher_on_zero_child`] on `disp`.
    ///
    /// # Safety
    ///
    /// `disp` must be a valid, non-null pointer to a live `VmObjectDispatcher` with provenance
    /// covering the enclosing C++ allocation.
    pub(crate) fn cpp_vm_object_dispatcher_as_child_observer(
        disp: *mut VmObjectDispatcher,
    ) -> *mut VmObjectChildObserver;
}

/// Initializes a `VmObjectDispatcherState` in place.
///
/// # Safety
///
/// - `state` must be non-null, properly aligned for `VmObjectDispatcherState`, and point to
///   uninitialized memory of at least `size_of::<VmObjectDispatcherState>()` bytes with exclusive
///   write access for the duration of the call, and must remain pinned until destroyed.
/// - `vmo` must be a non-null pointer upholding the [`VmObject::from_raw`] preconditions
///   (transferring ownership of one already-adopted reference count to a live, heap-allocated
///   `VmObjectPaged` or `VmObjectPhysical`).
/// - `stream_size_mgr` must be either null or a valid aligned pointer with ownership of one
///   `RefPtr` count transferred.
#[allow(improper_ctypes_definitions)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_vm_object_dispatcher_state_init(
    state: *mut VmObjectDispatcherState,
    dispatcher: *const VmObjectDispatcher,
    vmo: *mut VmObject,
    stream_size_mgr: *mut StreamSizeManager,
    initial_mutability: InitialMutability,
) {
    // SAFETY: Caller upholds the `# Safety` contract above for `state`, `vmo`, and
    // `stream_size_mgr` (passing an uninitialized `opaque_storage_` buffer of sufficient size and
    // alignment and transferring ownership of the exported `RefPtr` reference counts).
    unsafe {
        let vmo = VmObject::from_raw(VmObject::cast_raw(vmo)).expect("vmo must not be null");
        let stream_size_mgr = RefPtr::try_from_raw(stream_size_mgr);
        let _ = pin_init::PinInit::__pinned_init(
            VmObjectDispatcherState::init(dispatcher, vmo, stream_size_mgr, initial_mutability),
            state,
        );
    }
}

/// Returns a pointer to the `RefPtr<VmObject>` stored in `disp`.
#[unsafe(no_mangle)]
pub extern "C" fn rust_vm_object_dispatcher_get_vmo(
    disp: &VmObjectDispatcher,
) -> *const RefPtr<VmObject> {
    disp.vmo()
}

/// Invokes `on_zero_child` on `disp`.
#[unsafe(no_mangle)]
pub extern "C" fn rust_vm_object_dispatcher_on_zero_child(disp: &VmObjectDispatcher) {
    disp.on_zero_child();
}
