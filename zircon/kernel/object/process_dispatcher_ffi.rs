// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::handle_table::HandleTable;
use super::process_dispatcher::ShareableProcessState;
use crate::vm::vm_aspace::ShareOpt;
use fbl::NameArray;
use zx_types::{ZX_MAX_NAME_LEN, zx_vaddr_t};

unsafe extern "C" {
    /// Allocates a new `ShareableProcessState`, returning an acquired reference or null on OOM.
    pub(super) fn cpp_shareable_process_state_create() -> *mut ShareableProcessState;

    /// Returns the `fbl::RefCounted` subobject of `state`.
    ///
    /// # Safety
    ///
    /// `state` must point to a valid `ShareableProcessState`.
    pub(super) fn cpp_shareable_process_state_get_ref_counted(
        state: *mut ShareableProcessState,
    ) -> *mut ();

    /// Deletes `state` once its last reference is gone.
    ///
    /// # Safety
    ///
    /// `state` must point to a `ShareableProcessState` to which no reference remains.
    pub(super) fn cpp_shareable_process_state_free(state: *mut ShareableProcessState);

    /// Increments the share count of `state`; returns false if it was already destroyed.
    ///
    /// # Safety
    ///
    /// `state` must point to a valid `ShareableProcessState`.
    pub(super) fn cpp_shareable_process_state_increment_share_count(
        state: *mut ShareableProcessState,
    ) -> bool;

    /// Decrements the share count of `state`, cleaning up the shared resources at zero.
    ///
    /// # Safety
    ///
    /// `state` must point to a valid `ShareableProcessState`.
    pub(super) fn cpp_shareable_process_state_decrement_share_count(
        state: *mut ShareableProcessState,
    );

    /// Initializes the shared address space and futex context of `state`.
    ///
    /// # Safety
    ///
    /// `state` must point to a valid, uninitialized `ShareableProcessState` (`share_count > 0`)
    /// to which the caller has exclusive access (no prior or concurrent calls to initialize or
    /// read `futex_context` / `aspace`).
    pub(super) fn cpp_shareable_process_state_initialize(
        state: *mut ShareableProcessState,
        aspace_base: zx_vaddr_t,
        aspace_size: usize,
        aspace_name: &NameArray<ZX_MAX_NAME_LEN>,
        share_opt: ShareOpt,
    ) -> bool;

    /// Returns the number of processes sharing `state`.
    ///
    /// # Safety
    ///
    /// `state` must point to a valid `ShareableProcessState`.
    pub(super) fn cpp_shareable_process_state_share_count(
        state: *const ShareableProcessState,
    ) -> u64;

    /// Returns a pointer to the handle table of `state`.
    ///
    /// # Safety
    ///
    /// `state` must point to a valid `ShareableProcessState`.
    #[allow(improper_ctypes)]
    pub(super) fn cpp_shareable_process_state_handle_table(
        state: *const ShareableProcessState,
    ) -> *const HandleTable;

    /// Returns a pointer to the `FutexContext` storage of `state`.
    ///
    /// # Safety
    ///
    /// `state` must point to a valid `ShareableProcessState` on which
    /// `cpp_shareable_process_state_initialize` has returned `true`.
    pub(super) fn cpp_shareable_process_state_futex_context(
        state: *const ShareableProcessState,
    ) -> *mut core::ffi::c_void;

    /// Returns a pointer to the address space of `state`.
    ///
    /// # Safety
    ///
    /// `state` must point to a valid `ShareableProcessState` on which
    /// `cpp_shareable_process_state_initialize` has returned `true`.
    pub(super) fn cpp_shareable_process_state_aspace(
        state: *const ShareableProcessState,
    ) -> *mut core::ffi::c_void;
}
