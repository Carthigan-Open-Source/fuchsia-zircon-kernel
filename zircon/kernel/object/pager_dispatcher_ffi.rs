// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::handle::KernelHandle;
use super::pager_dispatcher::{PagerDispatcher, PagerDispatcherState};
use core::mem::MaybeUninit;
use zx_types::zx_status_t;

// C++ FFI declarations for PagerDispatcher.
unsafe extern "C" {
    pub(crate) fn cpp_pager_dispatcher_create(
        handle_out: *mut MaybeUninit<KernelHandle<PagerDispatcher>>,
    ) -> zx_status_t;
}

// Rust FFI trampolines for C++ calling into Rust PagerDispatcher.

crate::object::dispatcher::impl_dispatcher_state_init!(PagerDispatcher, PagerDispatcherState);

/// Called when all handles to the dispatcher are closed.
#[unsafe(no_mangle)]
pub extern "C" fn rust_pager_dispatcher_on_zero_handles(disp: &PagerDispatcher) {
    disp.on_zero_handles();
}
