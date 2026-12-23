// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use crate::counters::define_kcounter;
use crate::ksync_kernel::TrackedCriticalMutex;
use fbl::Canary;
use kalloc::Box;
use ksync::{KMutex, guarded};
use pin_init::{PinInit, pin_data, pin_init, pinned_drop};
use zx_status::Status;
use zx_types::{ZX_DEFAULT_IOMMU_RIGHTS, zx_rights_t};

use super::KernelHandle;
use super::dispatcher::{DispatcherKind, DispatcherState, TypedDispatcher};
use crate::iommu::Iommu;

define_kcounter!(DISPATCHER_IOMMU_CREATE_COUNT, "dispatcher.iommu.create", Sum);
define_kcounter!(DISPATCHER_IOMMU_DESTROY_COUNT, "dispatcher.iommu.destroy", Sum);

/// Internal state storage for `IommuDispatcher`.
#[guarded]
#[pin_data(PinnedDrop)]
pub struct IommuDispatcherState {
    /// Magic canary value validating structural integrity.
    canary: Canary<{ fbl::magic(b"IOMM") }>,

    /// Underlying `Iommu` (not protected by lock).
    iommu: Iommu,

    /// Mutex guarding state operations.
    #[mutex]
    lock: KMutex<TrackedCriticalMutex>,
}

impl IommuDispatcherState {
    /// Initializes the `IommuDispatcherState`.
    #[inline]
    fn init(iommu: Iommu) -> impl PinInit<Self, core::convert::Infallible> {
        DISPATCHER_IOMMU_CREATE_COUNT.add(1);
        pin_init!(Self {
            canary: Canary::new(),
            iommu,
            lock <- KMutex::init(),
        })
    }

    /// Returns a reference to the underlying `Iommu`.
    fn iommu(&self) -> &Iommu {
        &self.iommu
    }
}

#[pinned_drop]
impl PinnedDrop for IommuDispatcherState {
    fn drop(self: core::pin::Pin<&mut Self>) {
        DISPATCHER_IOMMU_DESTROY_COUNT.add(1);
        // User mode's hold on the IOMMU ends with the dispatcher it held it through.
        self.iommu.on_dispatcher_destroyed();
    }
}

pub type IommuDispatcher = TypedDispatcher<IommuDispatcherState>;

// SAFETY: `IommuDispatcher` is the unique concrete dispatcher type registered for
// `ZX_OBJ_TYPE_IOMMU` (variant 0) in `define_dispatcher_kinds!`, and `lock(&self)` consistently
// returns `&self.lock`, the single mutex exclusively guarding signal/observer state, without
// acquiring locks or blocking.
unsafe impl DispatcherState for IommuDispatcherState {
    const KIND: DispatcherKind = DispatcherKind::Iommu;
    const IS_WAITABLE: bool = (ZX_DEFAULT_IOMMU_RIGHTS & zx_types::ZX_RIGHT_WAIT) != 0;
    type LockClass = IommuDispatcherStateLockClass;

    #[inline]
    fn lock(&self) -> &KMutex<Self::LockClass, TrackedCriticalMutex> {
        &self.lock
    }
}

impl IommuDispatcher {
    /// Creates a new IommuDispatcher and returns its kernel handle and rights.
    pub fn create(
        type_param: u32,
        desc: Box<[u8]>,
    ) -> Result<(KernelHandle<Self>, zx_rights_t), Status> {
        let iommu = Iommu::create(type_param, &desc)?;
        let disp = Self::alloc_with_state(0, |_, _| IommuDispatcherState::init(iommu.clone()))
            .inspect_err(|_| iommu.abandon_create())?;
        Ok((KernelHandle::new(disp), ZX_DEFAULT_IOMMU_RIGHTS))
    }

    /// Returns a reference to the underlying `Iommu`.
    pub fn iommu(&self) -> &Iommu {
        self.state().canary.assert();
        self.state().iommu()
    }
}
