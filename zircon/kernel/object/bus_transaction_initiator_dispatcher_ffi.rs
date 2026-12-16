// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::KernelHandle;
use super::bus_transaction_initiator_dispatcher::{
    BusTransactionInitiatorDispatcher, BusTransactionInitiatorDispatcherState,
};
use super::dispatcher::impl_dispatcher_state_init;
use crate::iommu::Bti;
use core::mem::MaybeUninit;
use zx_types::zx_status_t;

#[allow(improper_ctypes)]
unsafe extern "C" {
    /// Allocates and initializes a new `BusTransactionInitiatorDispatcher` via C++
    /// `KernelHandle`, writing the resulting handle to `handle_out` on `ZX_OK`.
    ///
    /// On any status other than `ZX_OK`, no dispatcher has been constructed, `bti` has not been
    /// retained, and `handle_out` is left uninitialized.
    ///
    /// # Safety
    ///
    /// `bti` must be a valid reference for the duration of the call, and `handle_out` must
    /// point to valid, aligned, writable uninitialized storage.
    pub(crate) fn cpp_bus_transaction_initiator_dispatcher_create(
        bti: &Bti,
        handle_out: *mut MaybeUninit<KernelHandle<BusTransactionInitiatorDispatcher>>,
    ) -> zx_status_t;
}

impl_dispatcher_state_init!(
    BusTransactionInitiatorDispatcher,
    BusTransactionInitiatorDispatcherState,
    bti: &Bti,
);
