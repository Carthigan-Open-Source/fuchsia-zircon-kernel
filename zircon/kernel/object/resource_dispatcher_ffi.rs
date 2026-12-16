// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use core::mem::MaybeUninit;
use zx_types::{zx_rsrc_kind_t, zx_status_t};

type Region = region_alloc::Region<crate::ksync_kernel::TrackedMutex>;

use super::handle::KernelHandle;
use super::resource_dispatcher::{ResourceDispatcher, ResourceDispatcherState, ResourceStorage};

// C++ FFI declarations
#[allow(improper_ctypes)]
unsafe extern "C" {
    /// Calls into C++ implementation to allocate and construct a ResourceDispatcher.
    ///
    /// # Safety
    ///
    /// `handle_out` must point to writable, uninitialized memory allocated for
    /// `KernelHandle<ResourceDispatcher>`. If `region` is non-null, it must point to a valid
    /// `Region` allocated for this resource.
    pub(super) fn cpp_resource_dispatcher_create(
        kind: zx_rsrc_kind_t,
        base: u64,
        size: usize,
        flags: u32,
        name: *const core::ffi::c_char,
        name_size: usize,
        storage: *mut ResourceStorage,
        region: *mut Region,
        handle_out: *mut MaybeUninit<KernelHandle<ResourceDispatcher>>,
    ) -> zx_status_t;
}

// FFI trampolines for C++ calling into Rust ResourceDispatcherState

crate::object::dispatcher::impl_dispatcher_state_init!(
    ResourceDispatcher,
    ResourceDispatcherState,
    kind: zx_rsrc_kind_t,
    base: u64,
    size: usize,
    flags: u32,
    name: *const core::ffi::c_char,
    name_size: usize,
    storage: *mut ResourceStorage,
    region: *mut Region,
);

/// Unlinks `resource` from its `ResourceStorage::resource_list`.
///
/// Called by `~ResourceDispatcher()` before `rust_resource_dispatcher_state_destroy`, while the
/// resource is still reachable as a complete shared object from `resource_list`.
///
/// # Safety
///
/// - `resource` must be non-null, properly aligned, and point to a valid, live
///   `ResourceDispatcher` with provenance over the entire C++ `ResourceDispatcher` allocation.
/// - Must only be called once, from `ResourceDispatcher::~ResourceDispatcher()` (`ref_count == 0`)
///   prior to `rust_resource_dispatcher_state_destroy`, with `ResourcesLock` not held by the
///   calling thread.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_resource_dispatcher_unlink(resource: *mut ResourceDispatcher) {
    // SAFETY: Caller upholds all `ResourceDispatcher::unlink` preconditions per this function's
    // `# Safety` contract.
    unsafe { ResourceDispatcher::unlink(resource) };
}
