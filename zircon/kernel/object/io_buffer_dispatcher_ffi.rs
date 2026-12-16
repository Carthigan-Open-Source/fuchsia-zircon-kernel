// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use crate::object::handle::KernelHandle;
use crate::object::io_buffer_dispatcher::{IoBufferDispatcher, IoBufferDispatcherState};
use crate::vm::vm_object::VmObjectChildObserver;
use core::mem::MaybeUninit;
use zx_types::zx_status_t;

unsafe extern "C" {
    pub(super) fn cpp_io_buffer_dispatcher_create(
        holder: *mut (),
        endpoint_id: usize,
        shared_state: *mut (),
        handle_out: *mut MaybeUninit<KernelHandle<IoBufferDispatcher>>,
    ) -> zx_status_t;

    /// Returns the `VmObjectChildObserver` embedded in `disp`, which lives as long as `disp` and
    /// whose `OnZeroChild()` calls `rust_io_buffer_dispatcher_on_zero_child` on `disp`.
    ///
    /// # Safety
    ///
    /// `disp` must be a valid, non-null pointer to a live `IoBufferDispatcher` with provenance
    /// covering the enclosing C++ allocation.
    pub(super) fn cpp_io_buffer_dispatcher_as_child_observer(
        disp: *mut IoBufferDispatcher,
    ) -> *mut VmObjectChildObserver;
}

crate::object::dispatcher::impl_peered_dispatcher_state_init!(
    IoBufferDispatcher,
    IoBufferDispatcherState,
    endpoint_id: usize,
    shared_state: *mut (),
);

/// Invokes `on_zero_child` on `disp`.
#[unsafe(no_mangle)]
extern "C" fn rust_io_buffer_dispatcher_on_zero_child(disp: &IoBufferDispatcher) {
    disp.on_zero_child();
}
