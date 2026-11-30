// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::handle::KernelHandle;
use super::vm_object_dispatcher::{InitialMutability, VmObjectDispatcher, VmObjectDispatcherState};
use crate::vm::stream_size_manager::StreamSizeManager;
use crate::vm::vm_object::{VmObject, VmObjectChildObserver};
use core::ffi::c_char;
use core::mem::MaybeUninit;
use fbl::RefPtr;
use zx_status::Status;
use zx_types::{ZX_MAX_NAME_LEN, zx_status_t};

#[allow(improper_ctypes)]
unsafe extern "C" {
    /// Calls into C++ to allocate and initialize a `VmObjectDispatcher`.
    pub(crate) fn cpp_vm_object_dispatcher_create(
        raw_vmo: *mut VmObject,
        raw_ssm: *mut StreamSizeManager,
        initial_mutability: InitialMutability,
        out_handle: *mut MaybeUninit<KernelHandle<VmObjectDispatcher>>,
    ) -> zx_status_t;

    /// Performs the C++ multiple-inheritance upcast from `VmObjectDispatcher*` to
    /// `VmObjectChildObserver*`.
    pub(crate) fn cpp_vm_object_dispatcher_as_child_observer(
        disp: &VmObjectDispatcher,
    ) -> *mut VmObjectChildObserver;
}

/// Initializes a `VmObjectDispatcherState` in place.
///
/// # Safety
///
/// - `state` must be non-null, properly aligned for `VmObjectDispatcherState`, and point to
///   uninitialized memory of at least `size_of::<VmObjectDispatcherState>()` bytes with exclusive
///   write access for the duration of the call, and must remain pinned until destroyed.
/// - `vmo` must be a non-null pointer upholding [`VmObject::from_raw`]'s `# Safety` contract
///   (properly aligned for its concrete enclosing subtype, pointing to the offset-0 `VmObject`
///   base subobject of a live heap-allocated `VmObjectPaged` (C++ heap) or `VmObjectPhysical`
///   (Rust heap) whose enclosing allocation provenance was exposed at construction and that is
///   recyclable via [`VmObject::recycle`](crate::vm::vm_object::VmObject), with ownership of one
///   reference count transferred).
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

/// Invokes `on_zero_handles` on `disp`.
#[unsafe(no_mangle)]
pub extern "C" fn rust_vm_object_dispatcher_on_zero_handles(disp: &VmObjectDispatcher) {
    disp.on_zero_handles();
}

/// Gets the name of `disp` from C++.
///
/// # Safety
///
/// `out_name` must point to a valid writable buffer of `ZX_MAX_NAME_LEN` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_vm_object_dispatcher_get_name(
    disp: &VmObjectDispatcher,
    out_name: *mut [u8; ZX_MAX_NAME_LEN],
) -> zx_status_t {
    // SAFETY: Caller guarantees `out_name` points to a valid `[u8; ZX_MAX_NAME_LEN]`.
    let out = unsafe { &mut *out_name };
    Status::result_into_raw(disp.get_name(out))
}

/// Sets the name of `disp` from C++.
///
/// # Safety
///
/// `name` must point to `len` initialized bytes whenever `len > 0`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_vm_object_dispatcher_set_name(
    disp: &VmObjectDispatcher,
    name: *const c_char,
    len: usize,
) -> zx_status_t {
    // SAFETY: Caller guarantees `name` points to `len` initialized bytes whenever `len > 0`.
    let name_bytes = unsafe { zr::slice_from_raw_parts(name.cast(), len) };
    Status::result_into_raw(disp.set_name(name_bytes))
}
