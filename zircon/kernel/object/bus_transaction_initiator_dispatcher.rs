// Copyright 2026 The Fuchsia Authors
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
use zx_types::{
    ZX_DEFAULT_BTI_RIGHTS, ZX_MAX_NAME_LEN, ZX_OBJ_TYPE_BTI, zx_info_bti_t, zx_rights_t,
};

use super::bus_transaction_initiator_dispatcher_ffi::cpp_bus_transaction_initiator_dispatcher_create;
use super::pinned_memory_token_dispatcher::PinnedMemoryTokenDispatcher;
use super::{IOMMU_FLAG_PERM_WRITE, KernelHandle};
use crate::iommu::{Bti, Iommu};
use crate::vm::pinned_vm_object::PinnedVmObject;
use crate::vm::vm_object::VmObject;

use object_constants_rs as object_constants;

zr::static_assert_size_and_align!(
    BusTransactionInitiatorDispatcherState,
    object_constants::kBusTransactionInitiatorDispatcherStateSize,
    object_constants::kBusTransactionInitiatorDispatcherStateAlign,
);

define_kcounter!(DISPATCHER_BTI_CREATE_COUNT, "dispatcher.bti.create", Sum);
define_kcounter!(DISPATCHER_BTI_DESTROY_COUNT, "dispatcher.bti.destroy", Sum);

/// Internal state storage for `BusTransactionInitiatorDispatcher`.
#[guarded]
#[pin_data(PinnedDrop)]
#[repr(C)]
pub struct BusTransactionInitiatorDispatcherState {
    /// Magic canary value validating structural integrity.
    canary: Canary<{ fbl::magic(b"BTID") }>,

    /// Underlying `Bti` (not protected by lock).
    bti: Bti,

    #[guarded_by(lock)]
    zero_handles: bool,

    /// Mutex guarding state operations.
    #[mutex]
    lock: KMutex<TrackedCriticalMutex>,
}

impl BusTransactionInitiatorDispatcherState {
    /// Initializes the `BusTransactionInitiatorDispatcherState`.
    pub fn init(
        _dispatcher: *const BusTransactionInitiatorDispatcher,
        bti: &Bti,
    ) -> impl PinInit<Self, core::convert::Infallible> {
        DISPATCHER_BTI_CREATE_COUNT.add(1);
        pin_init!(Self {
            canary: Canary::new(),
            bti: bti.clone(),
            zero_handles: false.into(),
            lock <- KMutex::init(),
        })
    }

    /// Returns a reference to the underlying `Bti`.
    fn bti(&self) -> &Bti {
        &self.bti
    }
}

#[pinned_drop]
impl PinnedDrop for BusTransactionInitiatorDispatcherState {
    fn drop(self: core::pin::Pin<&mut Self>) {
        DISPATCHER_BTI_DESTROY_COUNT.add(1);
    }
}

crate::object::dispatcher::impl_dispatcher_facade_with_state!(
    /// Dispatcher for Bus Transaction Initiator (BTI) objects.
    pub struct BusTransactionInitiatorDispatcher,
    BusTransactionInitiatorDispatcherState,
    ZX_OBJ_TYPE_BTI,
    object_constants::kBusTransactionInitiatorDispatcherStateOffset
);

impl BusTransactionInitiatorDispatcher {
    pub(crate) const IS_WAITABLE: bool =
        (zx_types::ZX_DEFAULT_BTI_RIGHTS & zx_types::ZX_RIGHT_WAIT) != 0;
}

impl crate::object::DispatcherImpl for BusTransactionInitiatorDispatcher {
    #[inline]
    fn get_lock(&self) -> &crate::ksync_kernel::TrackedCriticalMutex {
        Self::get_lock(self)
    }

    #[inline]
    fn is_waitable(&self) -> bool {
        Self::IS_WAITABLE
    }
    #[inline]
    fn on_zero_handles(&self) {
        Self::on_zero_handles(self);
    }

    #[inline]
    fn get_name(
        &self,
        out_name: &mut [u8; zx_types::ZX_MAX_NAME_LEN],
    ) -> Result<(), zx_status::Status> {
        Self::get_name(self, out_name)
    }

    #[inline]
    fn set_name(&self, name: &[u8]) -> Result<(), zx_status::Status> {
        Self::set_name(self, name)
    }
}

impl BusTransactionInitiatorDispatcher {
    /// Creates a new BusTransactionInitiatorDispatcher and returns its kernel handle and rights.
    pub fn create(iommu: &Iommu, bti_id: u64) -> Result<(KernelHandle<Self>, zx_rights_t), Status> {
        let bti = iommu.create_bti(bti_id)?;
        // SAFETY: `cpp_bus_transaction_initiator_dispatcher_create` initializes `out` on `ZX_OK`;
        // on any other status, no dispatcher has been constructed, `bti` has not been retained,
        // and `out` is left uninitialized.
        let handle = unsafe {
            KernelHandle::create(|out| cpp_bus_transaction_initiator_dispatcher_create(&bti, out))
        };
        match handle {
            Ok(handle) => Ok((handle, ZX_DEFAULT_BTI_RIGHTS)),
            Err(status) => {
                // The driver's BTI exists but no dispatcher ever will, so nothing retained `bti`
                // or will call `on_zero_handles`. Tell it what the dispatcher would have told it
                // when its last handle closed: otherwise it stays registered with its IOMMU,
                // holding its stream IDs, and every later attempt to create a BTI for them fails.
                bti.on_dispatcher_zero_handles();
                Err(status)
            }
        }
    }

    /// Pins the given VMO range and returns a `PinnedMemoryTokenDispatcher` representing the
    /// pinned range.
    ///
    /// Returns `ZX_ERR_INVALID_ARGS` if `offset` or `size` are not page-aligned or `size == 0`.
    /// Returns `ZX_ERR_INVALID_ARGS` if `perms` is not suitable to pass to the [`Bti::map`]
    /// interface.
    /// Returns `ZX_ERR_BAD_STATE` if this BTI has hit zero handles or if the underlying driver is
    /// in a fault state.
    pub fn pin(
        &self,
        vmo: RefPtr<VmObject>,
        offset: u64,
        size: u64,
        perms: u32,
    ) -> Result<(KernelHandle<PinnedMemoryTokenDispatcher>, zx_rights_t), Status> {
        self.state().canary.assert();
        debug_assert!(page::is_aligned(offset as usize));
        debug_assert!(page::is_aligned(size as usize));

        if size == 0 {
            return Err(Status::INVALID_ARGS);
        }

        let pinned_vmo =
            PinnedVmObject::create(vmo, offset, size, (perms & IOMMU_FLAG_PERM_WRITE) != 0)?;

        ksync::lock!(let guard = self.state().lock_lock());

        // User may not pin new memory if either our BTI has hit zero handles, or if
        // the underlying driver is in a fault state (usually because the BTI has
        // quarantined pages). In the case that the driver-level BTI is in a fault
        // state, user-mode driver code is expected to take the steps to stop their
        // DMA, and then call `zx_bti_release_quarantine` before proceeding to pin new
        // memory.
        if *guard.fields().zero_handles || self.bti().in_fault_state() {
            return Err(Status::BAD_STATE);
        }

        let bti_ref = RefPtr::from_ref(self);
        PinnedMemoryTokenDispatcher::create(bti_ref, pinned_vmo, perms)
    }

    /// Returns a reference to the underlying `Bti`.
    pub fn bti(&self) -> &Bti {
        self.state().canary.assert();
        self.state().bti()
    }

    /// Returns the minimum contiguity guarantee in bytes.
    ///
    /// [`pin`](Self::pin) will always be able to return addresses that are contiguous for at
    /// least this many bytes. E.g. if this returns 1MB, then a call to [`pin`](Self::pin) with a
    /// size of 2MB will return at most two physically-contiguous runs. If the size were 2.5MB, it
    /// will return at most three physically-contiguous runs.
    pub fn minimum_contiguity(&self) -> u64 {
        self.state().canary.assert();
        self.bti().minimum_contiguity()
    }

    /// Returns the total size of the address space in bytes (`u64::MAX` if 2^64).
    pub fn aspace_size(&self) -> u64 {
        self.state().canary.assert();
        self.bti().aspace_size()
    }

    /// Returns the current total count of active and quarantined PMTs.
    pub fn pmo_count(&self) -> u64 {
        self.state().canary.assert();
        self.bti().pmo_count()
    }

    /// Returns the count of quarantined PMTs.
    pub fn quarantine_count(&self) -> u64 {
        self.state().canary.assert();
        self.bti().quarantine_count() as u64
    }

    /// Releases all quarantined PMTs.
    ///
    /// The memory pins are released and the VMO references are dropped, so the underlying VMOs may
    /// be immediately destroyed, and the underlying physical memory may be reallocated.
    pub fn release_quarantine(&self) {
        self.state().canary.assert();
        // `self.state().lock` (`TrackedCriticalMutex`, disables preemption) is held across the
        // driver call to serialize against `on_zero_handles`; lock ordering is strictly
        // `dispatcher -> driver`, and any hardware sync inside is bounded by driver timeouts.
        ksync::lock!(let guard = self.state().lock_lock());
        // If all handles have already closed (`on_zero_handles` won the race),
        // ignore this late call: the driver BTI has already handled zero-handles
        // teardown or orphaning and reported any permanently leaked pages.
        if !*guard.fields().zero_handles {
            self.bti().release_quarantine();
        }
    }

    /// Called when the handle count drops to zero.
    // Not inlined: acquiring the BTI lock would otherwise inline into
    // `Dispatcher::visit<OnZeroHandles>` on every last-handle close.
    #[inline(never)]
    pub fn on_zero_handles(&self) {
        self.state().canary.assert();
        // Held across `on_dispatcher_zero_handles` under the same `dispatcher -> driver` lock
        // order as `release_quarantine` and `pin`.
        ksync::lock!(let mut guard = self.state().lock_lock());
        debug_assert!(!*guard.fields().zero_handles);
        // Prevent new pinning or quarantine releases from happening. The
        // Dispatcher will stick around until all of the PMTs are closed.
        *guard.as_mut().fields_mut().zero_handles = true;
        self.bti().on_dispatcher_zero_handles();
    }

    /// Returns the information for `zx_object_get_info(ZX_INFO_BTI, ...)`.
    pub fn get_info(&self) -> zx_info_bti_t {
        self.state().canary.assert();
        // TODO(johngro): Consider refactoring this so that the GetInfo operation can
        // be made in an atomic fashion.
        zx_info_bti_t {
            minimum_contiguity: self.minimum_contiguity(),
            aspace_size: self.aspace_size(),
            pmo_count: self.pmo_count(),
            quarantine_count: self.quarantine_count(),
        }
    }

    /// Sets the debug name of this BTI.
    pub fn set_name(&self, name: &[u8]) -> Result<(), Status> {
        self.state().canary.assert();
        self.bti().set_name(name);
        Ok(())
    }

    /// Gets the debug name of this BTI.
    // Not inlined: returning the temporary name array takes a local stack buffer, which would
    // otherwise give `Dispatcher::get_name` a SafeStack frame on every object type.
    #[inline(never)]
    pub fn get_name(&self, out_name: &mut [u8; ZX_MAX_NAME_LEN]) -> Result<(), Status> {
        self.state().canary.assert();
        *out_name = self.bti().get_name().into_array();
        Ok(())
    }
}
