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
use zx_types::{ZX_DEFAULT_IOMMU_RIGHTS, ZX_OBJ_TYPE_IOMMU, zx_rights_t};

use super::KernelHandle;
use super::dispatcher::impl_dispatcher_facade_with_state;
use super::iommu_dispatcher_ffi::cpp_iommu_dispatcher_create;
use crate::iommu::Iommu;

use object_constants_rs as object_constants;

zr::static_assert_size_and_align!(
    IommuDispatcherState,
    object_constants::kIommuDispatcherStateSize,
    object_constants::kIommuDispatcherStateAlign,
);

define_kcounter!(DISPATCHER_IOMMU_CREATE_COUNT, "dispatcher.iommu.create", Sum);
define_kcounter!(DISPATCHER_IOMMU_DESTROY_COUNT, "dispatcher.iommu.destroy", Sum);

/// Internal state storage for `IommuDispatcher`.
#[guarded]
#[pin_data(PinnedDrop)]
#[repr(C)]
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
    pub fn init(
        _dispatcher: *const IommuDispatcher,
        iommu: &Iommu,
    ) -> impl PinInit<Self, core::convert::Infallible> {
        DISPATCHER_IOMMU_CREATE_COUNT.add(1);
        pin_init!(Self {
            canary: Canary::new(),
            iommu: iommu.clone(),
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

impl_dispatcher_facade_with_state!(
    pub struct IommuDispatcher,
    IommuDispatcherState,
    ZX_OBJ_TYPE_IOMMU,
    object_constants::kIommuDispatcherStateOffset
);

impl IommuDispatcher {
    pub(crate) const IS_WAITABLE: bool =
        (zx_types::ZX_DEFAULT_IOMMU_RIGHTS & zx_types::ZX_RIGHT_WAIT) != 0;
}

impl crate::object::DispatcherImpl for IommuDispatcher {
    #[inline]
    fn get_lock(&self) -> &crate::ksync_kernel::TrackedCriticalMutex {
        Self::get_lock(self)
    }

    #[inline]
    fn is_waitable(&self) -> bool {
        Self::IS_WAITABLE
    }
}

impl IommuDispatcher {
    /// Creates a new IommuDispatcher and returns its kernel handle and rights.
    pub fn create(
        type_param: u32,
        desc: Box<[u8]>,
    ) -> Result<(KernelHandle<Self>, zx_rights_t), Status> {
        let iommu = Iommu::create(type_param, &desc)?;
        // SAFETY: `cpp_iommu_dispatcher_create` initializes `handle` on success.
        let handle =
            unsafe { KernelHandle::create(|out| cpp_iommu_dispatcher_create(&iommu, out)) }
                .inspect_err(|_| iommu.abandon_create())?;
        Ok((handle, ZX_DEFAULT_IOMMU_RIGHTS))
    }

    /// Returns a reference to the underlying `Iommu`.
    pub fn iommu(&self) -> &Iommu {
        self.state().canary.assert();
        self.state().iommu()
    }
}
