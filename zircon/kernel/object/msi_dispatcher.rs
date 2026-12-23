// Copyright 2020 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use crate::counters::define_kcounter;
use crate::ksync_kernel::TrackedCriticalMutex;
use fbl::{Canary, RefPtr};
use ksync::{KMutex, guarded};
use pin_init::{PinInit, pin_data, pin_init, pinned_drop};
use zx_status::Status;
use zx_types::{ZX_DEFAULT_MSI_RIGHTS, zx_rights_t};

use super::KernelHandle;
use super::dispatcher::{DispatcherKind, DispatcherState, TypedDispatcher};
use super::msi_allocation::MsiAllocation;

define_kcounter!(DISPATCHER_MSI_CREATE_COUNT, "dispatcher.msi.create", Sum);
define_kcounter!(DISPATCHER_MSI_DESTROY_COUNT, "dispatcher.msi.destroy", Sum);

/// Internal state storage for `MsiDispatcher`.
#[guarded]
#[pin_data(PinnedDrop)]
pub struct MsiDispatcherState {
    /// Magic canary value validating structural integrity.
    canary: Canary<{ fbl::magic(b"MSID") }>,

    /// Reference to the underlying `MsiAllocation` object (not protected by lock).
    msi_alloc: RefPtr<MsiAllocation>,

    /// Mutex guarding state operations.
    #[mutex]
    lock: KMutex<TrackedCriticalMutex>,
}

impl MsiDispatcherState {
    /// Initializes the `MsiDispatcherState`.
    #[inline]
    fn init(msi_alloc: RefPtr<MsiAllocation>) -> impl PinInit<Self, core::convert::Infallible> {
        DISPATCHER_MSI_CREATE_COUNT.add(1);
        pin_init!(Self {
            canary: Canary::new(),
            msi_alloc,
            lock <- KMutex::init(),
        })
    }

    /// Returns a reference to the underlying `MsiAllocation` ref pointer.
    pub fn msi_allocation(&self) -> &RefPtr<MsiAllocation> {
        self.canary.assert();
        &self.msi_alloc
    }
}

#[pinned_drop]
impl PinnedDrop for MsiDispatcherState {
    fn drop(self: core::pin::Pin<&mut Self>) {
        DISPATCHER_MSI_DESTROY_COUNT.add(1);
    }
}

/// Message Signaled Interrupts (MSI) allocation wrapper dispatcher.
pub type MsiDispatcher = TypedDispatcher<MsiDispatcherState>;

// SAFETY: `MsiDispatcher` is the unique concrete dispatcher type registered for `ZX_OBJ_TYPE_MSI`
// (variant 0) in `define_dispatcher_kinds!`, and `lock(&self)` consistently returns `&self.lock`,
// the single mutex exclusively guarding signal/observer state, without acquiring locks or
// blocking.
unsafe impl DispatcherState for MsiDispatcherState {
    const KIND: DispatcherKind = DispatcherKind::Msi;
    const IS_WAITABLE: bool = (ZX_DEFAULT_MSI_RIGHTS & zx_types::ZX_RIGHT_WAIT) != 0;
    type LockClass = MsiDispatcherStateLockClass;

    #[inline]
    fn lock(&self) -> &KMutex<Self::LockClass, TrackedCriticalMutex> {
        &self.lock
    }
}

impl MsiDispatcher {
    /// Creates a new MsiDispatcher wrapping an MsiAllocation and returns its handle and rights.
    pub fn create(
        msi_alloc: RefPtr<MsiAllocation>,
    ) -> Result<(KernelHandle<Self>, zx_rights_t), Status> {
        let disp = Self::alloc_with_state(0, |_, _| MsiDispatcherState::init(msi_alloc))?;
        Ok((KernelHandle::new(disp), ZX_DEFAULT_MSI_RIGHTS))
    }

    /// Returns `zx_info_msi_t` for this MSI dispatcher.
    pub fn get_info(&self) -> zx_types::zx_info_msi_t {
        self.msi_allocation().get_info()
    }

    /// Returns a reference to the underlying `MsiAllocation` ref pointer.
    pub fn msi_allocation(&self) -> &RefPtr<MsiAllocation> {
        self.state().msi_allocation()
    }
}
