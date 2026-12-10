// Copyright 2019 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::clock_dispatcher::{ClockDispatcher, ClockDispatcherState};
use super::handle::KernelHandle;
use crate::vm::vm_object_paged::VmObjectPaged;
use zx_types::{zx_status_t, zx_time_t};

// C++ FFI declarations
unsafe extern "C" {
    /// Allocates and constructs a C++ `ClockDispatcher` facade around a Rust
    /// `ClockDispatcherState`.
    ///
    /// Neither `KernelHandle<ClockDispatcher>` (an opaque C++-backed handle)
    /// nor `VmObjectPaged` (a `#[repr(C)]` Rust mirror of C++ `VmObjectPaged`
    /// containing Rust wrappers such as `KCell` and `RefPtr`) has a layout
    /// Rust considers FFI-safe, so the lint has to be silenced here; only raw
    /// pointers to these objects cross the C ABI boundary.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// - `handle_out` must be a non-null, aligned pointer to writable,
    ///   uninitialized memory for a `KernelHandle<ClockDispatcher>`. On `ZX_OK`,
    ///   `*handle_out` is initialized with a valid handle.
    /// - If `vmo` is non-null, it must meet [`VmObjectPaged::from_raw`]'s
    ///   contract and transfer one reference count. The new dispatcher takes
    ///   that reference if the function returns `ZX_OK`; otherwise it stays with
    ///   the caller. Furthermore, `vmo` must be an `ALWAYS_PINNED` VMO of at least
    ///   `ClockDispatcher::MAPPED_SIZE` bytes with no conflicting writable mappings.
    #[allow(improper_ctypes)]
    pub(crate) fn cpp_clock_dispatcher_create(
        options: u64,
        backstop_time: zx_time_t,
        vmo: *mut VmObjectPaged,
        handle_out: *mut core::mem::MaybeUninit<KernelHandle<ClockDispatcher>>,
    ) -> zx_status_t;
}

// FFI trampolines for C++ calling into Rust ClockDispatcherState

/// Initializes a `ClockDispatcherState` in-place into uninitialized memory.
///
/// # Safety
///
/// - `ptr` must point to uninitialized memory of at least `size_of::<ClockDispatcherState>()`
///   bytes with proper alignment.
/// - If `vmo` is non-null, it must satisfy [`VmObjectPaged::from_raw`]'s safety contract (a
///   properly aligned pointer to a live, fully initialized C++-heap-allocated `VmObjectPaged`
///   with exposed allocation provenance, transferring ownership of one already-adopted reference
///   count), and meet [`ClockDispatcherState::init`]'s `# Safety`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_clock_dispatcher_state_init(
    ptr: *mut ClockDispatcherState,
    dispatcher: &ClockDispatcher,
    options: u64,
    backstop_time: zx_time_t,
    vmo: *mut VmObjectPaged,
) {
    // SAFETY: Forwarded from `# Safety`; `vmo` is either null or satisfies
    // `VmObjectPaged::from_raw`'s contract.
    let vmo_ref = unsafe { VmObjectPaged::from_raw(vmo) };
    // SAFETY: Per `# Safety`, `ptr` is valid uninitialized memory for `ClockDispatcherState`,
    // and a non-null `vmo` meets `ClockDispatcherState::init`'s `# Safety`.
    unsafe {
        let _ = pin_init::PinInit::__pinned_init(
            ClockDispatcherState::init(dispatcher, options, backstop_time, vmo_ref),
            ptr,
        );
    }
}

/// Trampoline callback for `get_name`.
///
/// # Safety
///
/// `out_name` must point to a buffer of at least `ZX_MAX_NAME_LEN` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_clock_dispatcher_get_name(
    disp: &ClockDispatcher,
    out_name: *mut core::ffi::c_char,
) -> zx_status_t {
    // SAFETY: `out_name` points to at least `ZX_MAX_NAME_LEN` bytes per caller contract.
    let name_buf = unsafe { &mut *out_name.cast::<[u8; zx_types::ZX_MAX_NAME_LEN]>() };
    disp.get_name(name_buf).map(|()| zx_types::ZX_OK).unwrap_or_else(|s| s.into_raw())
}

/// Trampoline callback for `set_name`.
///
/// # Safety
///
/// If `len > 0`, `name` must point to at least `len` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_clock_dispatcher_set_name(
    disp: &ClockDispatcher,
    name: *const core::ffi::c_char,
    len: usize,
) -> zx_status_t {
    let slice = if name.is_null() || len == 0 {
        &[]
    } else {
        // SAFETY: `name` is non-null and valid for `len` bytes per caller contract.
        unsafe { core::slice::from_raw_parts(name.cast::<u8>(), len) }
    };
    disp.set_name(slice).map(|()| zx_types::ZX_OK).unwrap_or_else(|s| s.into_raw())
}
