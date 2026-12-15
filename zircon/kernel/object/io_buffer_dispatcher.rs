// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::dispatcher::{
    DispatcherOps, PeerHolder, PeerHolderMuClass, PeeredState,
    impl_peered_dispatcher_facade_with_state,
};
use super::handle::{HandleValue, KernelHandle};
use super::io_buffer_dispatcher_ffi::{
    cpp_io_buffer_dispatcher_as_child_observer, cpp_io_buffer_dispatcher_create,
};
use super::io_buffer_shared_region_dispatcher::IoBufferSharedRegionDispatcher;
use super::process_dispatcher::ProcessDispatcher;
use super::vm_object_dispatcher::VmObjectDispatcher;
use crate::counters::define_kcounter;
use crate::kernel::koid;
use crate::kernel::types::VAddr;
use crate::ksync_kernel::TrackedCriticalMutex;
use crate::user_copy::UserInPtr;
use crate::vm::arch_vm_aspace::{ARCH_MMU_FLAG_PERM_READ, ARCH_MMU_FLAG_PERM_WRITE};
use crate::vm::pinned_vm_object::PinnedVmObject;
use crate::vm::pmm;
use crate::vm::vm_aspace::VmAspace;
use crate::vm::vm_mapping::VmMapping;
use crate::vm::vm_object::{Resizability, VmObject, VmObjectChildObserver, VmObjectInterface};
use crate::vm::vm_object_paged::VmObjectPaged;
use core::convert::Infallible;
use core::mem::MaybeUninit;
use core::pin::Pin;
use core::{hint, ptr, slice};
use fbl::{Canary, NameArray, Recyclable, RefPtr, Vector, pin_make_ref_counted, ref_counted};
use iob::{BlobIdAllocator, Header, ZeroFill};
use kalloc::{AllocError, Box};
use ksync::{KMutex, LockToken, PhantomMutex, guarded};
use object_constants_rs::{
    kIoBufferDispatcherStateAlign, kIoBufferDispatcherStateOffset, kIoBufferDispatcherStateSize,
};
use page;
use pin_init::{PinInit, pin_data, pin_init, pinned_drop};
use zx_status::Status;
use zx_types::{
    ZX_DEFAULT_IOB_RIGHTS, ZX_IOB_ACCESS_EP0_CAN_MAP_READ, ZX_IOB_ACCESS_EP0_CAN_MAP_WRITE,
    ZX_IOB_ACCESS_EP0_CAN_MEDIATED_READ, ZX_IOB_ACCESS_EP0_CAN_MEDIATED_WRITE,
    ZX_IOB_ACCESS_EP1_CAN_MAP_READ, ZX_IOB_ACCESS_EP1_CAN_MAP_WRITE,
    ZX_IOB_ACCESS_EP1_CAN_MEDIATED_READ, ZX_IOB_ACCESS_EP1_CAN_MEDIATED_WRITE,
    ZX_IOB_DISCIPLINE_TYPE_ID_ALLOCATOR, ZX_IOB_DISCIPLINE_TYPE_MEDIATED_WRITE_RING_BUFFER,
    ZX_IOB_DISCIPLINE_TYPE_NONE, ZX_IOB_MAX_REGIONS, ZX_IOB_PEER_CLOSED,
    ZX_IOB_REGION_TYPE_PRIVATE, ZX_IOB_REGION_TYPE_SHARED, ZX_MAX_NAME_LEN, ZX_OBJ_TYPE_IOB,
    ZX_RIGHT_MAP, ZX_RIGHT_NONE, ZX_RIGHT_READ, ZX_RIGHT_WRITE, ZX_USER_SIGNAL_ALL, zx_info_iob_t,
    zx_iob_region_info_t, zx_iob_region_t, zx_iovec_t, zx_koid_t, zx_rights_t, zx_status_t,
};

const ALLOWED_SIGNALS: u32 = ZX_USER_SIGNAL_ALL;

zr::static_assert_size_and_align!(
    IoBufferDispatcherState,
    kIoBufferDispatcherStateSize,
    kIoBufferDispatcherStateAlign,
);

define_kcounter!(DISPATCHER_IOB_CREATE_COUNT, "dispatcher.iob.create", Sum);
define_kcounter!(DISPATCHER_IOB_DESTROY_COUNT, "dispatcher.iob.destroy", Sum);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
enum IobEndpointId {
    Ep0 = 0,
    Ep1 = 1,
}

impl IobEndpointId {
    fn other(self) -> Self {
        match self {
            Self::Ep0 => Self::Ep1,
            Self::Ep1 => Self::Ep0,
        }
    }
}

/// Owns a kernel address space `VmMapping` and destroys it on drop.
struct KernelMapping {
    mapping: RefPtr<VmMapping>,
    base: VAddr,
}

impl Drop for KernelMapping {
    fn drop(&mut self) {
        let _ = self.mapping.destroy();
    }
}

/// Represents an IOBuffer memory region and its endpoint-specific child VMOs and kernel mapping.
struct IobRegion {
    // A child VMO reference for each endpoint so that they can individually be notified of maps
    // and unmaps.
    ep_vmos: [RefPtr<VmObject>; 2],
    // A mapping of the region into kernel space, or None if the region does not permit mediated
    // access.
    mapping: Option<KernelMapping>,
    region: zx_iob_region_t,
    vmo_user_id: zx_koid_t,
}

impl IobRegion {
    fn new(
        ep0_vmo: RefPtr<VmObject>,
        ep1_vmo: RefPtr<VmObject>,
        mapping: Option<KernelMapping>,
        region: &zx_iob_region_t,
        vmo_user_id: zx_koid_t,
    ) -> Self {
        Self { ep_vmos: [ep0_vmo, ep1_vmo], mapping, region: *region, vmo_user_id }
    }

    /// Calculates the map rights for a given endpoint based on region access flags.
    fn get_map_rights(&self, id: IobEndpointId) -> zx_rights_t {
        let (read_flag, write_flag) = match id {
            IobEndpointId::Ep0 => (ZX_IOB_ACCESS_EP0_CAN_MAP_READ, ZX_IOB_ACCESS_EP0_CAN_MAP_WRITE),
            IobEndpointId::Ep1 => (ZX_IOB_ACCESS_EP1_CAN_MAP_READ, ZX_IOB_ACCESS_EP1_CAN_MAP_WRITE),
        };
        let mut rights = 0;
        if (self.region.access & write_flag) != 0 {
            rights |= ZX_RIGHT_WRITE | ZX_RIGHT_MAP;
        }
        if (self.region.access & read_flag) != 0 {
            rights |= ZX_RIGHT_READ | ZX_RIGHT_MAP;
        }
        rights
    }

    /// Calculates the mediated access rights for a given endpoint based on region access flags.
    fn get_mediated_rights(&self, id: IobEndpointId) -> zx_rights_t {
        let (read_flag, write_flag) = match id {
            IobEndpointId::Ep0 => {
                (ZX_IOB_ACCESS_EP0_CAN_MEDIATED_READ, ZX_IOB_ACCESS_EP0_CAN_MEDIATED_WRITE)
            }
            IobEndpointId::Ep1 => {
                (ZX_IOB_ACCESS_EP1_CAN_MEDIATED_READ, ZX_IOB_ACCESS_EP1_CAN_MEDIATED_WRITE)
            }
        };
        let mut rights = 0;
        if (self.region.access & write_flag) != 0 {
            rights |= ZX_RIGHT_WRITE;
        }
        if (self.region.access & read_flag) != 0 {
            rights |= ZX_RIGHT_READ;
        }
        rights
    }

    /// Returns the child VMO reference for the specified endpoint.
    fn get_vmo(&self, id: IobEndpointId) -> &RefPtr<VmObject> {
        &self.ep_vmos[id as usize]
    }

    /// Returns the `zx_iob_region_info_t` for this region, swapping endpoint access flags if
    /// querying from endpoint 1.
    fn get_region_info(&self, swap_endpoints: bool) -> zx_iob_region_info_t {
        let mut info = zx_iob_region_info_t { region: self.region, koid: self.vmo_user_id };
        if swap_endpoints {
            let ep0_access = info.region.access
                & (ZX_IOB_ACCESS_EP0_CAN_MAP_READ
                    | ZX_IOB_ACCESS_EP0_CAN_MAP_WRITE
                    | ZX_IOB_ACCESS_EP0_CAN_MEDIATED_READ
                    | ZX_IOB_ACCESS_EP0_CAN_MEDIATED_WRITE);
            let ep1_access = info.region.access
                & (ZX_IOB_ACCESS_EP1_CAN_MAP_READ
                    | ZX_IOB_ACCESS_EP1_CAN_MAP_WRITE
                    | ZX_IOB_ACCESS_EP1_CAN_MEDIATED_READ
                    | ZX_IOB_ACCESS_EP1_CAN_MEDIATED_WRITE);
            info.region.access = (ep0_access << 4) | (ep1_access >> 4);
        }
        info
    }

    /// Debug asserts that the discipline is of the expected type, intended as a guardrail for use
    /// in discipline-specific subclasses.
    #[inline(always)]
    fn assert_discipline(&self, discipline_type: u64) {
        debug_assert_eq!(self.region.discipline.r#type, discipline_type);
    }
}

/// Represents `ZX_IOB_DISCIPLINE_TYPE_NONE`.
type IobRegionNone = IobRegion;

/// Represents `ZX_IOB_DISCIPLINE_TYPE_ID_ALLOCATOR`.
struct IobRegionIdAllocator {
    // Field order is load-bearing: `region` must drop before `_pin` so the kernel `VmMapping` is
    // destroyed before `PinnedVmObject` unpins the backing pages.
    region: IobRegion,
    _pin: Option<PinnedVmObject>,
}

impl IobRegionIdAllocator {
    /// When mediated access is requested (`kernel_vmo.is_some()`), this pins and maps the region
    /// into the kernel address space and initializes the ID allocator container.
    fn new(
        ep0_vmo: RefPtr<VmObject>,
        ep1_vmo: RefPtr<VmObject>,
        kernel_vmo: Option<RefPtr<VmObject>>,
        region: &zx_iob_region_t,
        vmo_user_id: zx_koid_t,
    ) -> Result<Self, Status> {
        Self::new_with(ep0_vmo, ep1_vmo, kernel_vmo, region, vmo_user_id, |mapping, size| {
            mapping.map_range(0, size, true, false)
        })
    }

    fn new_with(
        ep0_vmo: RefPtr<VmObject>,
        ep1_vmo: RefPtr<VmObject>,
        kernel_vmo: Option<RefPtr<VmObject>>,
        region: &zx_iob_region_t,
        vmo_user_id: zx_koid_t,
        map_range: impl FnOnce(&VmMapping, usize) -> Result<(), Status>,
    ) -> Result<Self, Status> {
        let (mapping, pin) = if let Some(vmo) = kernel_vmo {
            if region.size > u32::MAX as u64 {
                hint::cold_path();
                return Err(Status::OUT_OF_RANGE);
            }
            let size = region.size as usize;
            if size < Header::SIZE || !page::is_aligned(size) {
                hint::cold_path();
                return Err(Status::INVALID_ARGS);
            }

            // Pin before creating the kernel mapping so a failed pin never touches
            // KERNEL_ROOT_VMAR, and declare `pin` before `kernel_mapping` so error-path unwinding
            // always destroys the mapping before unpinning.
            let pin = PinnedVmObject::create(vmo.clone(), 0, region.size, true)?;
            let kernel_vmar = VmAspace::kernel_aspace()
                .root_vmar()
                .expect("kernel aspace root VMAR must be initialized");
            let map_result = kernel_vmar.create_vm_mapping_no_overwrite(
                0,
                size,
                0,
                0,
                vmo,
                0,
                ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_PERM_WRITE,
            )?;
            let kernel_mapping =
                KernelMapping { mapping: map_result.mapping, base: VAddr(map_result.base) };

            map_range(&kernel_mapping.mapping, size)?;

            // A fresh VMO, so already zero-filled.
            // SAFETY: `kernel_mapping.base` is page-aligned (and thus 8-byte aligned), `size` is in
            // `[Header::SIZE, u32::MAX]`, the range is pinned and mapped read-write in the kernel
            // address space, and no other references to the region exist yet.
            let slice = unsafe {
                slice::from_raw_parts_mut(
                    ptr::with_exposed_provenance_mut::<u8>(kernel_mapping.base.0),
                    size,
                )
            };
            BlobIdAllocator::init_from_slice(slice, ZeroFill::No);
            (Some(kernel_mapping), Some(pin))
        } else {
            (None, None)
        };
        let this = Self {
            region: IobRegion::new(ep0_vmo, ep1_vmo, mapping, region, vmo_user_id),
            _pin: pin,
        };
        this.region.assert_discipline(ZX_IOB_DISCIPLINE_TYPE_ID_ALLOCATOR);
        Ok(this)
    }

    /// Returns a view into the whole kernel-mapped region.
    fn mediated_bytes(&self) -> &[u8] {
        let Some(mapping) = &self.region.mapping else {
            return &[];
        };
        // SAFETY: The region is mapped and pinned in the kernel address space for the lifetime of
        // `self`, and `mapping.base` is page-aligned with length `self.region.region.size`.
        unsafe {
            slice::from_raw_parts(
                ptr::with_exposed_provenance(mapping.base.0),
                self.region.region.size as usize,
            )
        }
    }

    /// Allocates a blob ID within the ID allocator region.
    fn allocate_id(
        &self,
        id: IobEndpointId,
        blob: UserInPtr<u8>,
        blob_size: usize,
    ) -> Result<u32, Status> {
        self.region.assert_discipline(ZX_IOB_DISCIPLINE_TYPE_ID_ALLOCATOR);
        let mediated_rights = self.region.get_mediated_rights(id);
        if (mediated_rights & ZX_RIGHT_WRITE) == 0 {
            return Err(Status::ACCESS_DENIED);
        }
        let allocator = BlobIdAllocator::from_slice(self.mediated_bytes());
        allocator
            .allocate_with(blob_size, |dest| blob.copy_slice_from_user(dest).map(|_| ()))
            .map_err(Into::into)
    }
}

/// Represents `ZX_IOB_DISCIPLINE_TYPE_MEDIATED_WRITE_RING_BUFFER`.
struct IobRegionMediatedWriteRingBuffer {
    region: IobRegion,
    shared_region: RefPtr<IoBufferSharedRegionDispatcher>,
    tag: u64,
}

impl IobRegionMediatedWriteRingBuffer {
    fn new(
        ep0_vmo: RefPtr<VmObject>,
        ep1_vmo: RefPtr<VmObject>,
        region: &zx_iob_region_t,
        vmo_user_id: zx_koid_t,
        shared_region: RefPtr<IoBufferSharedRegionDispatcher>,
        tag: u64,
    ) -> Self {
        let this = Self {
            region: IobRegion::new(ep0_vmo, ep1_vmo, None, region, vmo_user_id),
            shared_region,
            tag,
        };
        this.region.assert_discipline(ZX_IOB_DISCIPLINE_TYPE_MEDIATED_WRITE_RING_BUFFER);
        this
    }

    /// Performs a mediated write to the shared ring buffer region.
    fn write(
        &self,
        id: IobEndpointId,
        vector: UserInPtr<zx_iovec_t>,
        vector_count: usize,
    ) -> Result<(), Status> {
        self.region.assert_discipline(ZX_IOB_DISCIPLINE_TYPE_MEDIATED_WRITE_RING_BUFFER);
        let mediated_rights = self.region.get_mediated_rights(id);
        if (mediated_rights & ZX_RIGHT_WRITE) == 0 {
            return Err(Status::ACCESS_DENIED);
        }
        self.shared_region.write(self.tag, vector, vector_count)
    }
}

/// Enum representing the supported IOBuffer region disciplines.
enum IobRegionVariant {
    None(IobRegionNone),
    IdAllocator(IobRegionIdAllocator),
    MediatedWriteRingBuffer(IobRegionMediatedWriteRingBuffer),
}

impl IobRegionVariant {
    fn base_region(&self) -> &IobRegion {
        match self {
            Self::None(r) => r,
            Self::IdAllocator(r) => &r.region,
            Self::MediatedWriteRingBuffer(r) => &r.region,
        }
    }

    fn get_map_rights(&self, id: IobEndpointId) -> zx_rights_t {
        self.base_region().get_map_rights(id)
    }

    fn get_vmo(&self, id: IobEndpointId) -> &RefPtr<VmObject> {
        self.base_region().get_vmo(id)
    }

    fn get_region_info(&self, swap_endpoints: bool) -> zx_iob_region_info_t {
        self.base_region().get_region_info(swap_endpoints)
    }

    fn allocate_id(
        &self,
        id: IobEndpointId,
        blob: UserInPtr<u8>,
        blob_size: usize,
    ) -> Result<u32, Status> {
        match self {
            Self::IdAllocator(allocator) => allocator.allocate_id(id, blob, blob_size),
            _ => Err(Status::WRONG_TYPE),
        }
    }

    fn write(
        &self,
        id: IobEndpointId,
        vector: UserInPtr<zx_iovec_t>,
        vector_count: usize,
    ) -> Result<(), Status> {
        match self {
            Self::MediatedWriteRingBuffer(rb) => rb.write(id, vector, vector_count),
            _ => Err(Status::WRONG_TYPE),
        }
    }
}

/// Wrapper struct to allow both peers to hold a reference to the regions.
#[ref_counted]
#[pin_data]
#[derive(Recyclable)]
#[repr(C)]
struct SharedIobState {
    regions: Box<[IobRegionVariant]>,
}

impl SharedIobState {
    fn create(regions: Box<[IobRegionVariant]>) -> Result<RefPtr<Self>, AllocError> {
        pin_make_ref_counted!(Self { regions })
    }

    fn get_region(&self, index: usize) -> Result<&IobRegionVariant, Status> {
        self.regions.get(index).ok_or(Status::OUT_OF_RANGE)
    }
}

#[guarded]
#[pin_data(PinnedDrop)]
#[repr(C)]
pub struct IoBufferDispatcherState {
    canary: Canary<{ fbl::magic(b"IOBD") }>,

    /// Whether this endpoint has closed all of its handles.
    #[guarded_by(mu)]
    zero_handles: bool,
    /// Whether the peer endpoint has closed all of its handles.
    #[guarded_by(mu)]
    peer_zero_handles: bool,

    #[pin]
    pub peered: PeeredState<IoBufferDispatcher>,

    shared_state: RefPtr<SharedIobState>,
    endpoint_id: IobEndpointId,

    /// Number of regions currently mapped by the peer endpoint.
    #[guarded_by(mu)]
    peer_mapped_regions: usize,
    /// Number of in-flight `create_mappable_vmo_for_region` calls on the peer endpoint.
    #[guarded_by(mu)]
    peer_pending_maps: usize,

    /// Phantom mutex representing the shared `PeerHolder` lock guarding the flags and counters
    /// above.
    // Safety invariant: Every `#[guarded_by(mu)]` field in `self` is synchronized by
    // `self.peered.holder.mu` (which is immutable after initialization).
    #[mutex(PeerHolderMuClass<IoBufferDispatcher>)]
    pub mu: KMutex<PhantomMutex>,
}

impl IoBufferDispatcherState {
    #[inline]
    pub fn init(
        holder: RefPtr<PeerHolder<IoBufferDispatcher>>,
        endpoint_id: usize,
        shared_state: *mut (),
    ) -> impl PinInit<Self, Infallible> {
        DISPATCHER_IOB_CREATE_COUNT.add(1);
        let endpoint_id = if endpoint_id == 0 { IobEndpointId::Ep0 } else { IobEndpointId::Ep1 };
        // SAFETY: `shared_state` is a valid `SharedIobState` pointer passed via `RefPtr::into_raw`.
        let shared_state = unsafe { RefPtr::from_raw(shared_state as *mut SharedIobState) };
        pin_init!(Self {
            canary: Canary::new(),
            zero_handles: false.into(),
            peer_zero_handles: false.into(),
            peered <- PeeredState::init(holder),
            shared_state,
            endpoint_id,
            peer_mapped_regions: 0.into(),
            peer_pending_maps: 0.into(),
            mu: KMutex::new(PhantomMutex),
        })
    }

    /// Locks the underlying shared `PeerHolder` mutex (`self.peered.holder.mu`) and returns a
    /// guard for accessing fields protected by `self.mu`.
    #[inline]
    fn lock(
        &self,
    ) -> impl PinInit<IoBufferDispatcherStateMuGuard<'_, TrackedCriticalMutex>, Infallible> {
        // SAFETY: By `self.mu`'s safety invariant, `self.peered.holder.mu` is the immutable
        // `PeerHolder` mutex synchronizing every `#[guarded_by(mu)]` field in `self`.
        unsafe { self.lock_mu(&self.peered.holder.mu) }
    }
}

#[pinned_drop]
impl PinnedDrop for IoBufferDispatcherState {
    fn drop(self: Pin<&mut Self>) {
        DISPATCHER_IOB_DESTROY_COUNT.add(1);
    }
}

// An IOBuffer is a memory container for interacting with drivers and other hardware-adjacent
// software.
//
// IOBuffer memory is divided into one or more regions, each of which represents a single VMO
// that is either private to the IOBuffer or shared with another.
//
// Like channels and sockets, IOBuffers are peered objects; each endpoint represents one side
// of the memory conversation.
impl_peered_dispatcher_facade_with_state!(
    pub struct IoBufferDispatcher,
    IoBufferDispatcherState,
    ZX_OBJ_TYPE_IOB,
    kIoBufferDispatcherStateOffset,
    allowed_signals: ALLOWED_SIGNALS,
    on_zero_handles_unlocked: Self::on_zero_handles_unlocked,
    dispatcher_impl: {
        #[inline]
        fn get_name(&self, out_name: &mut [u8; ZX_MAX_NAME_LEN]) -> Result<(), Status> {
            self.get_name_into_bytes(out_name);
            Ok(())
        }

        #[inline]
        fn set_name(&self, name: &[u8]) -> Result<(), Status> {
            Self::set_name_from_bytes(self, name)
        }
    },
);

impl IoBufferDispatcher {
    pub fn default_rights() -> zx_rights_t {
        ZX_DEFAULT_IOB_RIGHTS
    }

    /// Returns the `VmObjectChildObserver` embedded in `this`, which lives as long as the
    /// dispatcher and whose `OnZeroChild()` calls [`Self::on_zero_child`] on it.
    fn as_child_observer(this: &RefPtr<Self>) -> *mut VmObjectChildObserver {
        // SAFETY: `RefPtr::as_ptr(this)` is a non-null pointer to a live `IoBufferDispatcher`
        // with provenance covering the enclosing C++ allocation.
        unsafe { cpp_io_buffer_dispatcher_as_child_observer(RefPtr::as_ptr(this).cast_mut()) }
    }

    /// Creates an endpoint pair of `IoBufferDispatcher` objects.
    pub fn create(
        options: u64,
        region_configs: &[zx_iob_region_t],
    ) -> Result<(KernelHandle<Self>, KernelHandle<Self>, zx_rights_t), Status> {
        if options != 0 || region_configs.is_empty() || region_configs.len() > ZX_IOB_MAX_REGIONS {
            return Err(Status::INVALID_ARGS);
        }

        let holder0 = PeerHolder::<Self>::create().map_err(|_| Status::NO_MEMORY)?;
        let holder1 = holder0.clone();

        let regions = Self::create_regions(region_configs)?;
        let shared_state = SharedIobState::create(regions).map_err(|_| Status::NO_MEMORY)?;

        let create_single = |holder: RefPtr<PeerHolder<Self>>,
                             endpoint_id: IobEndpointId,
                             shared_state: RefPtr<SharedIobState>|
         -> Result<KernelHandle<Self>, Status> {
            // SAFETY: `cpp_io_buffer_dispatcher_create` initializes `out` and adopts `holder` and
            // `shared_state` when allocating `IoBufferDispatcher` succeeds, and returns
            // `ZX_ERR_NO_MEMORY` before invoking the constructor (leaving both unadopted) on
            // failure.
            unsafe {
                Self::create_single_with(holder, endpoint_id, shared_state, |h, id, s, out| {
                    cpp_io_buffer_dispatcher_create(h, id, s, out)
                })
            }
        };

        let handle0 = create_single(holder0, IobEndpointId::Ep0, shared_state.clone())?;
        let handle1 = create_single(holder1, IobEndpointId::Ep1, shared_state.clone())?;

        // Now each endpoint can observe the mappings created by the other.
        for region in shared_state.regions.iter() {
            // SAFETY: `handle0` and `handle1` hold live dispatchers, and `as_child_observer`
            // returns the `VmObjectChildObserver` embedded in each, which lives as long as its
            // dispatcher. Its `OnZeroChild()` only calls `on_zero_child`, which may run
            // concurrently under `ChildObserverLock` on a live dispatcher. Each dispatcher stays
            // live until its observer is cleared: its `KernelHandle` (and any `HandleOwner` made
            // from it) keeps it alive until `on_zero_handles` runs `on_zero_handles_unlocked`,
            // which clears its observer from every peer region VMO before the dispatcher can be
            // destroyed.
            unsafe {
                region
                    .get_vmo(IobEndpointId::Ep0)
                    .set_child_observer(Self::as_child_observer(handle1.dispatcher()));
                region
                    .get_vmo(IobEndpointId::Ep1)
                    .set_child_observer(Self::as_child_observer(handle0.dispatcher()));
            }
        }

        handle0.dispatcher().init_peer(handle1.dispatcher().clone());
        handle1.dispatcher().init_peer(handle0.dispatcher().clone());

        Ok((handle0, handle1, ZX_DEFAULT_IOB_RIGHTS))
    }

    /// Creates a single endpoint handle using `create_fn`.
    ///
    /// # Safety
    ///
    /// `create_fn` must either:
    ///
    /// - Return `ZX_OK`, initialize `handle_out` with a valid `KernelHandle<Self>`, and take
    ///   ownership of both the `holder` and `shared_state` raw `RefPtr`s, or
    /// - Return a non-`ZX_OK` status without adopting `holder` or `shared_state`, leaving both raw
    ///   `RefPtr`s owned by this call for reclamation.
    unsafe fn create_single_with(
        holder: RefPtr<PeerHolder<Self>>,
        endpoint_id: IobEndpointId,
        shared_state: RefPtr<SharedIobState>,
        create_fn: impl FnOnce(
            *mut (),
            usize,
            *mut (),
            *mut MaybeUninit<KernelHandle<Self>>,
        ) -> zx_status_t,
    ) -> Result<KernelHandle<Self>, Status> {
        let holder_raw = RefPtr::into_raw(holder);
        let shared_state_raw = RefPtr::into_raw(shared_state);
        // SAFETY: By this function's safety contract, `create_fn` initializes `out` and adopts
        // `holder_raw` and `shared_state_raw` on `ZX_OK`, and leaves both unadopted on error.
        let res = unsafe {
            KernelHandle::create(|out| {
                create_fn(
                    holder_raw.cast_mut().cast(),
                    endpoint_id as usize,
                    shared_state_raw.cast_mut().cast(),
                    out,
                )
            })
        };
        if res.is_err() {
            hint::cold_path();
            // SAFETY: `create_fn` failed without adopting `holder_raw` or `shared_state_raw`, so
            // both raw pointers still represent the refcounts transferred out above.
            unsafe {
                drop(RefPtr::from_raw(holder_raw));
                drop(RefPtr::from_raw(shared_state_raw));
            }
        }
        res
    }

    fn create_regions(
        region_configs: &[zx_iob_region_t],
    ) -> Result<Box<[IobRegionVariant]>, Status> {
        Self::create_regions_with(region_configs.len(), |i| Self::create_region(&region_configs[i]))
    }

    /// Creates `count` regions by calling `create_region` for each index. If any of the calls
    /// fails, then the regions created so far are dropped.
    fn create_regions_with(
        count: usize,
        mut create_region: impl FnMut(usize) -> Result<IobRegionVariant, Status>,
    ) -> Result<Box<[IobRegionVariant]>, Status> {
        // Reserve the exact capacity, so the conversion to a boxed slice below doesn't need to
        // reallocate the buffer.
        let mut regions = Vector::new();
        regions.reserve(count).map_err(|_| Status::NO_MEMORY)?;
        for i in 0..count {
            regions.push_back(create_region(i)?).map_err(|_| Status::NO_MEMORY)?;
        }
        regions.try_into_boxed_slice().map_err(|_| Status::NO_MEMORY)
    }

    fn create_region(config: &zx_iob_region_t) -> Result<IobRegionVariant, Status> {
        let mut region_config = *config;
        let (vmo, vmo_user_id, dispatcher) = match region_config.r#type {
            ZX_IOB_REGION_TYPE_PRIVATE => {
                let options = unsafe { region_config.extension.private_region.options };
                let stats =
                    VmObjectDispatcher::parse_create_syscall_flags(options, region_config.size)?;
                let created_vmo = VmObjectPaged::create(
                    pmm::ALLOC_FLAG_ANY | pmm::ALLOC_FLAG_CAN_WAIT,
                    stats.flags,
                    stats.size,
                )?;
                // parse_create_syscall_flags will round up the size to the nearest page, or set
                // the size to the maximum possible VMO size if ZX_VMO_UNBOUNDED is used. We
                // need to know the actual size of the VMO to later return if asked.
                region_config.size = stats.size;
                let vmo_user_id = koid::generate();
                created_vmo.vmo().set_user_id(vmo_user_id);
                let vmo = VmObjectPaged::into_vm_object(created_vmo);
                (vmo, vmo_user_id, None)
            }
            ZX_IOB_REGION_TYPE_SHARED => {
                // TODO(https://fxbug.dev/319500512): Remove the cast when we move it out of
                // vdso next.
                let shared_region = unsafe { region_config.extension.shared_region };
                if shared_region.options != 0 || region_config.size != 0 {
                    return Err(Status::INVALID_ARGS);
                }
                let sr = ProcessDispatcher::with_current(|up| {
                    up.handle_table().get_dispatcher_with_rights::<IoBufferSharedRegionDispatcher>(
                        up,
                        HandleValue::new(shared_region.shared_region),
                        ZX_RIGHT_NONE,
                    )
                })?;
                let vmo = sr.vmo();
                let paged_vmo =
                    VmObject::downcast_paged(vmo.clone()).ok_or(Status::INVALID_ARGS)?;
                if paged_vmo.size() < (page::SIZE as u64) * 2 {
                    return Err(Status::INVALID_ARGS);
                }
                // For memory attribution to work correctly, we need to use the same KOID for
                // all IOBuffers that use this shared region.
                let vmo_user_id = sr.get_koid();
                (vmo, vmo_user_id, Some(sr))
            }
            _ => return Err(Status::INVALID_ARGS),
        };

        // A note on resource management:
        //
        // Everything we allocate in this loop ultimately gets owned by the SharedIobState and
        // will be cleaned up when both PeeredDispatchers are destroyed and drop their reference
        // to the SharedIobState.
        //
        // However, there is a complication. The VmoChildObservers have a reference to the
        // dispatchers which creates a cycle: IoBufferDispatcher -> SharedIobState -> IobRegion
        // -> VmObject -> VmoChildObserver -> IoBufferDispatcher.
        //
        // Since the VmoChildObservers keep raw pointers to the dispatchers, we need to be sure
        // to reset the corresponding pointers before destroying an IoBufferDispatcher. Otherwise
        // when an IoBufferDispatcher maps a region, it could try to update a destroyed peer.
        //
        // See: IoBufferDispatcher::on_zero_handles_unlocked.

        // We effectively duplicate the logic from sys_vmo_create here, but instead of creating
        // a kernel handle and dispatcher, we keep ownership of it and assign it to a region.

        // In order to track mappings and unmappings separately for each endpoint, we give each
        // endpoint a child reference instead of the created VMO.
        let resizability =
            if vmo.is_resizable() { Resizability::Resizable } else { Resizability::NonResizable };
        let (ep0_reference, _) = vmo.create_child_reference(resizability, 0, 0, true)?;
        let (ep1_reference, _) = vmo.create_child_reference(resizability, 0, 0, true)?;

        ep0_reference.set_user_id(vmo_user_id);
        ep1_reference.set_user_id(vmo_user_id);

        Self::create_iob_region_variant(
            ep0_reference,
            ep1_reference,
            vmo,
            &region_config,
            vmo_user_id,
            dispatcher,
        )
    }

    fn create_iob_region_variant(
        ep0_vmo: RefPtr<VmObject>,
        ep1_vmo: RefPtr<VmObject>,
        kernel_vmo: RefPtr<VmObject>,
        region: &zx_iob_region_t,
        vmo_user_id: zx_koid_t,
        shared_region: Option<RefPtr<IoBufferSharedRegionDispatcher>>,
    ) -> Result<IobRegionVariant, Status> {
        let mediated0 = region.access
            & (ZX_IOB_ACCESS_EP0_CAN_MEDIATED_READ | ZX_IOB_ACCESS_EP0_CAN_MEDIATED_WRITE);
        let mediated1 = region.access
            & (ZX_IOB_ACCESS_EP1_CAN_MEDIATED_READ | ZX_IOB_ACCESS_EP1_CAN_MEDIATED_WRITE);
        let mediated = mediated0 != 0 || mediated1 != 0;
        let map_writable = (region.access & ZX_IOB_ACCESS_EP0_CAN_MAP_WRITE) != 0
            || (region.access & ZX_IOB_ACCESS_EP1_CAN_MAP_WRITE) != 0;

        // The region memory must be directly accessible by userspace or the kernel.
        if !map_writable && !mediated {
            return Err(Status::INVALID_ARGS);
        }

        match region.discipline.r#type {
            ZX_IOB_DISCIPLINE_TYPE_NONE => {
                // For now, disallow shared regions. This can be relaxed as and when need arises.
                if shared_region.is_some() {
                    return Err(Status::INVALID_ARGS);
                }
                if mediated {
                    // NONE type discipline does not support mediated access.
                    return Err(Status::INVALID_ARGS);
                }
                Ok(IobRegionVariant::None(IobRegion::new(
                    ep0_vmo,
                    ep1_vmo,
                    None,
                    region,
                    vmo_user_id,
                )))
            }
            ZX_IOB_DISCIPLINE_TYPE_ID_ALLOCATOR => {
                // For now, disallow shared regions. This can be relaxed as and when need arises.
                if shared_region.is_some() {
                    return Err(Status::INVALID_ARGS);
                }
                // If an ID allocator endpoint requests mediated access, that access must at
                // least admit mediated writes. Equivalently, no ID allocator endpoint can
                // be read-only in terms of mediated access.
                if mediated0 == ZX_IOB_ACCESS_EP0_CAN_MEDIATED_READ
                    || mediated1 == ZX_IOB_ACCESS_EP1_CAN_MEDIATED_READ
                {
                    return Err(Status::INVALID_ARGS);
                }
                let allocator = IobRegionIdAllocator::new(
                    ep0_vmo,
                    ep1_vmo,
                    mediated.then_some(kernel_vmo),
                    region,
                    vmo_user_id,
                )?;
                Ok(IobRegionVariant::IdAllocator(allocator))
            }
            ZX_IOB_DISCIPLINE_TYPE_MEDIATED_WRITE_RING_BUFFER => {
                // For now, insist upon a shared region. This can be relaxed as and when need
                // arises.
                let shared_region = shared_region.ok_or(Status::INVALID_ARGS)?;
                // TODO(https://fxbug.dev/319500512): Remove the cast when we move it out of vdso
                // next.
                let tag = unsafe { region.discipline.extension.ring_buffer.tag };
                Ok(IobRegionVariant::MediatedWriteRingBuffer(
                    IobRegionMediatedWriteRingBuffer::new(
                        ep0_vmo,
                        ep1_vmo,
                        region,
                        vmo_user_id,
                        shared_region,
                        tag,
                    ),
                ))
            }
            _ => {
                // Unknown discipline.
                Err(Status::INVALID_ARGS)
            }
        }
    }

    /// Returns the number of regions configured in this IOBuffer.
    pub fn region_count(&self) -> usize {
        self.state().canary.assert();
        self.state().shared_state.regions.len()
    }

    /// Returns a `zx_info_iob_t` struct containing information about the IOBuffer.
    pub fn get_info(&self) -> zx_info_iob_t {
        self.state().canary.assert();
        zx_info_iob_t { options: 0, region_count: self.region_count() as u32, ..Default::default() }
    }

    /// Returns a `zx_iob_region_info_t` struct for the region at the given index.
    pub fn get_region_info(&self, index: usize) -> zx_iob_region_info_t {
        self.state().canary.assert();
        debug_assert!(index < self.state().shared_state.regions.len());
        self.state().shared_state.regions[index]
            .get_region_info(self.state().endpoint_id == IobEndpointId::Ep1)
    }

    /// Returns the child VMO reference for the specified region and this endpoint.
    pub fn get_vmo(&self, region_index: usize) -> Result<RefPtr<VmObject>, Status> {
        self.state().canary.assert();
        self.state()
            .shared_state
            .get_region(region_index)
            .map(|r| r.get_vmo(self.state().endpoint_id).clone())
    }

    /// Returns the map rights available for the given region, masked by the caller's IOBuffer
    /// rights.
    pub fn get_map_rights(&self, iob_rights: zx_rights_t, region_index: usize) -> zx_rights_t {
        self.state().canary.assert();
        self.state()
            .shared_state
            .get_region(region_index)
            .map_or(0, |r| iob_rights & r.get_map_rights(self.state().endpoint_id))
    }

    /// Creates a child reference to the region's VMO that can be mapped by userspace.
    ///
    /// Returns `Err(Status::BAD_HANDLE)` if all handles to this endpoint have already closed
    /// concurrently.
    pub fn create_mappable_vmo_for_region(
        &self,
        region_index: usize,
    ) -> Result<RefPtr<VmObject>, Status> {
        self.create_mappable_vmo_for_region_with(region_index, |vmo, resizability| {
            vmo.create_child_reference(resizability, 0, 0, true)
        })
    }

    fn create_mappable_vmo_for_region_with<F>(
        &self,
        region_index: usize,
        create_child: F,
    ) -> Result<RefPtr<VmObject>, Status>
    where
        F: FnOnce(&VmObject, Resizability) -> Result<(RefPtr<VmObject>, bool), Status>,
    {
        self.state().canary.assert();
        let vmo = self.get_vmo(region_index)?;

        // Check handle liveness and reserve an in-flight map on `peer` before calling
        // `create_child_reference` outside `peered.lock()`. Holding `peered.lock()` across child
        // creation would establish `peered.lock -> AllVmosList::lock`, inverting the existing
        // `AllVmosList::lock -> ChildObserverLock -> peered.lock` ordering.
        //
        // Keep the cloned `RefPtr` to `peer` in this outer scope so it is always dropped after
        // `peered.lock()` is released (dropping the last reference to `peer` triggers deferred
        // destruction of the dispatcher and must not happen while holding `peered.lock()`).
        let peer = {
            ksync::lock!(let mut guard = self.state().peered.lock());
            // SAFETY: `guard` exclusively holds `self.state().peered.holder.mu`, which
            // synchronizes `self.state().mu` per its safety invariant, and `guard.token()`
            // borrows `guard` with no overlapping mutable borrows of `self.state()`.
            if *unsafe { self.state().guard_mu(guard.token()) }.zero_handles() {
                hint::cold_path();
                return Err(Status::BAD_HANDLE);
            }
            if let Some(peer) = guard.peer().clone() {
                // SAFETY: `peer` is the paired endpoint sharing `self.state().peered.holder.mu`
                // (which synchronizes `peer.state().mu` per its safety invariant), exclusively
                // held by `guard` for this borrow's duration, and `guard.as_mut().token_mut()`
                // exclusively borrows `guard` with no overlapping borrows of `peer.state()`.
                unsafe {
                    *peer
                        .state()
                        .guard_mu_mut(guard.as_mut().token_mut())
                        .peer_pending_maps_mut() += 1;
                }
                Some(peer)
            } else {
                // The peer already closed all its handles (`peer.zero_handles == true`). This
                // endpoint can still map its own regions; `peer.on_zero_child()` ignores
                // notifications once `peer.zero_handles` is set.
                None
            }
        };

        let resizability =
            if vmo.is_resizable() { Resizability::Resizable } else { Resizability::NonResizable };
        let child_res = create_child(&vmo, resizability);

        if let Some(peer) = &peer {
            ksync::lock!(let mut peer_guard = peer.state().lock());
            let peer_pending_maps = peer_guard.as_mut().peer_pending_maps_mut();
            debug_assert!(*peer_pending_maps > 0);
            *peer_pending_maps -= 1;

            let peer_closed = if *peer_guard.zero_handles() {
                hint::cold_path();
                false
            } else {
                if let Ok((_, true)) = &child_res {
                    // Record the 0->1 transition while holding a `RefPtr` to the child in
                    // `child_res`, guaranteeing `on_zero_child` cannot run for this episode before
                    // this increment completes.
                    *peer_guard.as_mut().peer_mapped_regions_mut() += 1;
                }
                *peer_guard.peer_mapped_regions() == 0
                    && *peer_guard.peer_pending_maps() == 0
                    && *peer_guard.peer_zero_handles()
            };
            debug_assert!(child_res.is_err() || !peer_closed);
            if peer_closed {
                hint::cold_path();
                // SAFETY: `peer_guard` holds `peer`'s shared `PeerHolder` mutex.
                unsafe {
                    peer.update_state_locked(peer_guard.token(), 0, ZX_IOB_PEER_CLOSED);
                }
            }
        }
        drop(peer);

        let (child_reference, _) = child_res?;
        child_reference.set_user_id(vmo.user_id());
        Ok(child_reference)
    }

    /// Attempts to allocate a sequential ID for a blob within an ID allocator region.
    pub fn allocate_id(
        &self,
        region_index: u32,
        blob: UserInPtr<u8>,
        blob_size: usize,
    ) -> Result<u32, Status> {
        self.state().canary.assert();
        self.state().shared_state.get_region(region_index as usize)?.allocate_id(
            self.state().endpoint_id,
            blob,
            blob_size,
        )
    }

    /// Performs a mediated write to the region.
    ///
    /// May block on page requests and must be called without locks held.
    pub fn write(
        &self,
        region_index: u32,
        vector: UserInPtr<zx_iovec_t>,
        vector_count: usize,
    ) -> Result<(), Status> {
        self.state().canary.assert();
        // As we may need to perform fault resolution later, ensure our caller is not holding any
        // locks.
        lockdep::assert_no_locks_held();
        self.state().shared_state.get_region(region_index as usize)?.write(
            self.state().endpoint_id,
            vector,
            vector_count,
        )
    }

    /// Called by `VmObjectChildObserver` when child VMO references drop to zero.
    pub(super) fn on_zero_child(&self) {
        self.state().canary.assert();
        ksync::lock!(let mut guard = self.state().lock());
        if *guard.zero_handles() {
            // This endpoint has no handles left, so no observer can see `ZX_IOB_PEER_CLOSED` on it
            // and `create_mappable_vmo_for_region` stops updating `peer_mapped_regions` once
            // `zero_handles` is set.
            hint::cold_path();
            return;
        }
        let peer_mapped_regions = guard.as_mut().peer_mapped_regions_mut();
        // OnZeroChildren gets called every time the number of children is equal to zero. Due to
        // races, by the time this method is called we could already have children again. This is
        // fine, since all we need to do is ensure that every increment of `peer_mapped_regions` is
        // paired with a decrement.
        debug_assert!(*peer_mapped_regions > 0);
        *peer_mapped_regions -= 1;
        // If there are no more mapped regions, no in-flight map operations, and the peer has
        // closed its handles, then we can set the peer closed signal.
        if *guard.peer_mapped_regions() == 0
            && *guard.peer_pending_maps() == 0
            && *guard.peer_zero_handles()
        {
            // SAFETY: `guard` holds `self`'s shared `PeerHolder` mutex.
            unsafe {
                self.update_state_locked(guard.token(), 0, ZX_IOB_PEER_CLOSED);
            }
        }
    }

    /// Called when the peer endpoint closes its last handle.
    fn on_peer_zero_handles_locked(
        &self,
        token: &mut LockToken<'_, PeerHolderMuClass<IoBufferDispatcher>>,
    ) {
        self.state().canary.assert();
        let peer_closed = {
            // SAFETY: Private hook invoked only from `impl_peered_dispatcher_facade_with_state!`
            // `on_zero_handles()` while holding the shared `PeerHolder` mutex synchronizing
            // `self.state().mu` (per its safety invariant), with no overlapping borrows of
            // `self.state()`'s guarded fields.
            let mut state = unsafe { self.state().guard_mu_mut(token) };
            *state.peer_zero_handles_mut() = true;
            *state.peer_mapped_regions() == 0 && *state.peer_pending_maps() == 0
        };
        // If there are no mapped regions and no in-flight map operations, we are already closed
        // and need to update state; otherwise we wait for `on_zero_child` or the last in-flight
        // map to complete.
        if peer_closed {
            // SAFETY: `token` was obtained by locking `self`'s shared `PeerHolder` mutex.
            unsafe {
                self.update_state_locked(token, 0, ZX_IOB_PEER_CLOSED);
            }
        }
    }

    /// Called when this endpoint closes its last handle.
    fn on_zero_handles_locked(
        &self,
        token: &mut LockToken<'_, PeerHolderMuClass<IoBufferDispatcher>>,
    ) {
        self.state().canary.assert();
        // SAFETY: Private hook invoked only from `impl_peered_dispatcher_facade_with_state!`
        // `on_zero_handles()` while holding `self.state().peered.holder.mu` (which synchronizes
        // `self.state().mu` per its safety invariant), with no overlapping borrows of
        // `self.state()`'s guarded fields.
        let mut state = unsafe { self.state().guard_mu_mut(token) };
        *state.zero_handles_mut() = true;
    }

    /// Unregisters this endpoint's child observers from the peer's region VMOs after the peer
    /// mutex has been released.
    ///
    /// Clearing observers here (rather than in `on_zero_handles_locked`) avoids inverting the
    /// `child_observer_lock -> dispatcher.lock` ordering used by `on_zero_child`, and clearing
    /// them before destruction ensures no concurrent `OnZeroChild()` callback can access `self`
    /// once destruction begins.
    fn on_zero_handles_unlocked(&self) {
        let other_id = self.state().endpoint_id.other();
        for region in self.state().shared_state.regions.iter() {
            let vmo = region.get_vmo(other_id);
            // SAFETY: `vmo` is a valid `RefPtr<VmObject>` owned by `SharedIobState`. Passing
            // `null_mut()` clears the observer under the VMO's `child_observer_lock`, waiting for
            // any in-flight `OnZeroChild()` callback to finish before returning.
            unsafe {
                vmo.set_child_observer(ptr::null_mut());
            }
        }
    }

    /// Returns the name of the first region's VMO.
    #[inline]
    pub fn get_name(&self) -> NameArray<ZX_MAX_NAME_LEN> {
        let mut out = MaybeUninit::uninit();
        *self.get_name_into(&mut out)
    }

    /// Writes the name of the first region's VMO into `out_name` and returns it as initialized.
    #[inline]
    pub(super) fn get_name_into<'a>(
        &self,
        out_name: &'a mut MaybeUninit<NameArray<ZX_MAX_NAME_LEN>>,
    ) -> &'a NameArray<ZX_MAX_NAME_LEN> {
        self.state().canary.assert();
        let region =
            self.state().shared_state.regions.first().expect("IoBuffer has at least one region");
        let vmo = region.get_vmo(IobEndpointId::Ep0);
        vmo.get_name_into(out_name)
    }

    /// Writes the name of the first region's VMO directly into `out_name`.
    #[inline]
    fn get_name_into_bytes(&self, out_name: &mut [u8; ZX_MAX_NAME_LEN]) {
        self.state().canary.assert();
        let region =
            self.state().shared_state.regions.first().expect("IoBuffer has at least one region");
        let vmo = region.get_vmo(IobEndpointId::Ep0);
        vmo.get_name_into_bytes(out_name);
    }

    /// Sets the name on all private region VMOs.
    #[inline(never)]
    pub fn set_name(&self, name: &NameArray<ZX_MAX_NAME_LEN>) -> Result<(), Status> {
        self.state().canary.assert();
        for region in self.state().shared_state.regions.iter() {
            match region {
                IobRegionVariant::None(r)
                | IobRegionVariant::IdAllocator(IobRegionIdAllocator { region: r, .. }) => {
                    if r.region.r#type == ZX_IOB_REGION_TYPE_PRIVATE {
                        r.get_vmo(IobEndpointId::Ep0).set_name(name)?;
                        r.get_vmo(IobEndpointId::Ep1).set_name(name)?;
                    }
                }
                _ => continue,
            }
        }
        Ok(())
    }

    /// Sets the name on all private region VMOs. Characters after the first NUL byte in `name` are
    /// ignored.
    // Not inlined: constructing a `NameArray` and iterating regions would otherwise spill into
    // `Dispatcher::set_name` on every object type.
    #[inline(never)]
    pub fn set_name_from_bytes(&self, name: &[u8]) -> Result<(), Status> {
        self.set_name(&NameArray::from_bytes(name))
    }
}

/// In-tree kernel unit tests for `IoBufferDispatcher`.
#[cfg(ktest)]
#[unittest::suite(name = "io_buffer_dispatcher_rust_tests")]
mod tests {
    use super::{
        IoBufferDispatcher, IoBufferSharedRegionDispatcher, IobEndpointId, IobRegionIdAllocator,
        PeerHolder, SharedIobState, cpp_io_buffer_dispatcher_create,
    };
    use crate::user_copy::UserInPtr;
    use crate::user_memory::UserMemory;
    use crate::vm::pmm::ALLOC_FLAG_ANY;
    use crate::vm::vm_address_region::{VmAddressRegion, VmAspaceGuard, VmEnumerator};
    use crate::vm::vm_aspace::VmAspace;
    use crate::vm::vm_mapping::VmMapping;
    use crate::vm::vm_object::{VmObject, VmObjectInterface};
    use crate::vm::vm_object_paged::VmObjectPaged;
    use core::pin::Pin;
    use core::{mem, ptr, slice};
    use fbl::{HasRefCount, RefPtr};
    use iob::{BlobIdAllocator, Header, Index, ZeroFill};
    use kalloc::Box;
    use page;
    use unittest::{
        expect_eq, expect_err, expect_false, expect_nonnull, expect_ok, expect_true, unwrap_ok,
    };
    use zx_status::Status;
    use zx_types::{
        ZX_IOB_ACCESS_EP0_CAN_MAP_READ, ZX_IOB_ACCESS_EP0_CAN_MAP_WRITE,
        ZX_IOB_ACCESS_EP0_CAN_MEDIATED_READ, ZX_IOB_ACCESS_EP0_CAN_MEDIATED_WRITE,
        ZX_IOB_ACCESS_EP1_CAN_MAP_READ, ZX_IOB_ACCESS_EP1_CAN_MAP_WRITE,
        ZX_IOB_DISCIPLINE_TYPE_ID_ALLOCATOR, ZX_IOB_DISCIPLINE_TYPE_MEDIATED_WRITE_RING_BUFFER,
        ZX_IOB_DISCIPLINE_TYPE_NONE, ZX_IOB_PEER_CLOSED, ZX_IOB_REGION_TYPE_PRIVATE,
        ZX_IOB_REGION_TYPE_SHARED, ZX_RIGHT_MAP, ZX_RIGHT_READ, ZX_RIGHT_WRITE, zx_iob_region_t,
        zx_iovec_t,
    };

    fn make_user_in(data: &[u8]) -> Option<(UserMemory, UserInPtr<u8>)> {
        let alloc_size = if data.is_empty() { 1 } else { data.len() };
        let mem = UserMemory::create(alloc_size)?;
        mem.commit_and_map(0..alloc_size).ok()?;
        if !data.is_empty() {
            mem.vmo_write(data, 0).ok()?;
        }
        let ptr = UserInPtr::new(mem.base() as *const u8);
        Some((mem, ptr))
    }

    fn make_user_in_iovec(iovecs: &[zx_iovec_t]) -> Option<(UserMemory, UserInPtr<zx_iovec_t>)> {
        let size = mem::size_of_val(iovecs);
        let alloc_size = if size == 0 { 1 } else { size };
        let mem = UserMemory::create(alloc_size)?;
        mem.commit_and_map(0..alloc_size).ok()?;
        if !iovecs.is_empty() {
            let bytes = unsafe { slice::from_raw_parts(iovecs.as_ptr().cast(), size) };
            mem.vmo_write(bytes, 0).ok()?;
        }
        let ptr = UserInPtr::new(mem.base() as *const zx_iovec_t);
        Some((mem, ptr))
    }

    /// Allocate/destroy many iobuffers. Ad hoc resource leak check.
    #[test]
    fn test_create_destroy_many_io_buffers() {
        const MANY: usize = 10_000;

        for region_count in [1, 7, 64] {
            let mut regions = Box::<[zx_iob_region_t]>::try_new_uninit_slice(region_count)
                .expect("allocation failed");
            for uninit_region in regions.iter_mut() {
                let mut region = unsafe { mem::zeroed::<zx_iob_region_t>() };
                region.r#type = ZX_IOB_REGION_TYPE_PRIVATE;
                region.access = ZX_IOB_ACCESS_EP0_CAN_MAP_READ | ZX_IOB_ACCESS_EP0_CAN_MAP_WRITE;
                region.size = page::SIZE as u64;
                region.discipline.r#type = ZX_IOB_DISCIPLINE_TYPE_NONE;
                uninit_region.write(region);
            }
            let regions = unsafe { regions.assume_init() };
            for _ in 0..MANY {
                expect_ok!(IoBufferDispatcher::create(0, &regions).map(|_| ()));
            }
        }
    }

    /// Tests that already created regions are released when creating a later region fails.
    #[test]
    fn test_create_regions_failure_releases_regions() {
        const REGION_COUNT: usize = 4;

        let page_size = page::SIZE as u64;
        let (sr_handle, _) =
            IoBufferSharedRegionDispatcher::create(2 * page_size).expect("create shared region");
        let sr_disp = sr_handle.dispatcher().clone();
        let initial_ref_count = sr_disp.ref_count().ref_count_debug();

        let mut region = unsafe { mem::zeroed::<zx_iob_region_t>() };
        region.r#type = ZX_IOB_REGION_TYPE_SHARED;
        region.access = ZX_IOB_ACCESS_EP0_CAN_MEDIATED_WRITE | ZX_IOB_ACCESS_EP1_CAN_MAP_READ;
        region.discipline.r#type = ZX_IOB_DISCIPLINE_TYPE_MEDIATED_WRITE_RING_BUFFER;

        // Each region holds a reference to the shared region. Creation of the last region fails.
        let result = IoBufferDispatcher::create_regions_with(REGION_COUNT, |i| {
            if i == REGION_COUNT - 1 {
                return Err(Status::INVALID_ARGS);
            }
            let vmo =
                VmObjectPaged::into_vm_object(VmObjectPaged::create(ALLOC_FLAG_ANY, 0, page_size)?);
            IoBufferDispatcher::create_iob_region_variant(
                vmo.clone(),
                vmo.clone(),
                vmo,
                &region,
                sr_disp.get_koid(),
                Some(sr_disp.clone()),
            )
        });
        expect_true!(result.map(|_| ()) == Err(Status::INVALID_ARGS));

        // All references held by the created regions must be released.
        expect_eq!(sr_disp.ref_count().ref_count_debug(), initial_ref_count);
    }

    /// Tests Header and Index conversions and bounds checking.
    #[test]
    fn test_blob_id_allocator_header_and_index() {
        // Test Header conversion
        let hdr = Header { next_id: 42, blob_head: 4096 };
        let raw = hdr.to_u64();
        let decoded = Header::from_u64(raw);
        expect_true!(hdr == decoded);

        // Test index_end
        expect_true!(Header { next_id: 0, blob_head: 4096 }.index_end() == Some(8));
        expect_true!(Header { next_id: 1, blob_head: 4096 }.index_end() == Some(16));
        expect_true!(Header { next_id: 5, blob_head: 4096 }.index_end() == Some(48));

        const MAX_NEXT_ID: u32 = (u32::MAX - 8) / 8;
        expect_true!(
            Header { next_id: MAX_NEXT_ID, blob_head: 4096 }.index_end()
                == Some(8 + MAX_NEXT_ID * 8)
        );
        expect_true!(Header { next_id: MAX_NEXT_ID + 1, blob_head: 4096 }.index_end().is_none());

        // Test remaining_bytes
        expect_true!(
            Header { next_id: 0, blob_head: 1024 }.remaining_bytes(1024) == Some(1024 - 8)
        );
        expect_true!(
            Header { next_id: 1, blob_head: 1000 }.remaining_bytes(1024) == Some(1000 - 16)
        );
        // Boundary where blob_head == index_end (0 remaining bytes)
        expect_true!(Header { next_id: 0, blob_head: 8 }.remaining_bytes(8) == Some(0));
        // Overlapping index and blobs
        expect_true!(Header { next_id: 1, blob_head: 15 }.remaining_bytes(1024).is_none());
        // Blob head past length
        expect_true!(Header { next_id: 0, blob_head: 2000 }.remaining_bytes(1024).is_none());

        // Test Index conversion
        let idx = Index { size: 100, offset: 500 };
        let raw_idx = idx.to_u64();
        expect_eq!(raw_idx, 100 | (500u64 << 32));
    }

    /// Tests BlobIdAllocator allocation sequence and index table layout.
    #[test]
    fn test_blob_id_allocator_allocation_and_index_layout() {
        const BUF_SIZE: usize = 1024;
        let mut buf = Box::<[u64]>::try_new_zeroed_slice(BUF_SIZE / 8).expect("allocation failed");
        let base = buf.as_mut_ptr() as usize;

        let slice = unsafe { slice::from_raw_parts_mut(base as *mut u8, BUF_SIZE) };
        let alloc = BlobIdAllocator::init_from_slice(slice, ZeroFill::Yes);

        let blob0_data = [0xAAu8; 16];
        let (_mem0, ptr0) = make_user_in(&blob0_data).expect("user mem 0");
        let id0 = alloc
            .allocate_with(blob0_data.len(), |dest| ptr0.copy_slice_from_user(dest).map(|_| ()))
            .expect("allocate blob 0");
        expect_eq!(id0, 0);

        let blob1_data = [0xBBu8; 32];
        let (_mem1, ptr1) = make_user_in(&blob1_data).expect("user mem 1");
        let id1 = alloc
            .allocate_with(blob1_data.len(), |dest| ptr1.copy_slice_from_user(dest).map(|_| ()))
            .expect("allocate blob 1");
        expect_eq!(id1, 1);

        // Verify written data in buffer
        let offset0 = BUF_SIZE - 16;
        let offset1 = offset0 - 32;
        unsafe {
            let slice0 = slice::from_raw_parts((base + offset0) as *const u8, 16);
            expect_true!(slice0 == &blob0_data[..]);

            let slice1 = slice::from_raw_parts((base + offset1) as *const u8, 32);
            expect_true!(slice1 == &blob1_data[..]);

            // Verify index entries
            let idx0_raw = ptr::read_volatile((base + 8) as *const u64);
            expect_eq!(idx0_raw, 16u64 | ((offset0 as u64) << 32));

            let idx1_raw = ptr::read_volatile((base + 16) as *const u64);
            expect_eq!(idx1_raw, 32u64 | ((offset1 as u64) << 32));
        }
    }

    /// Tests BlobIdAllocator out of memory conditions.
    #[test]
    fn test_blob_id_allocator_out_of_memory() {
        const BUF_SIZE: usize = 64;
        let mut buf = Box::<[u64]>::try_new_zeroed_slice(BUF_SIZE / 8).expect("allocation failed");
        let base = buf.as_mut_ptr() as usize;

        let slice = unsafe { slice::from_raw_parts_mut(base as *mut u8, BUF_SIZE) };
        let alloc = BlobIdAllocator::init_from_slice(slice, ZeroFill::No);

        // Buffer is 64 bytes. Header is 8 bytes. Index 0 is 8 bytes.
        // That leaves 48 bytes for data.
        let blob_data = [1u8; 48];
        let (_mem, ptr) = make_user_in(&blob_data).expect("user mem");
        let id = alloc
            .allocate_with(48, |dest| ptr.copy_slice_from_user(dest).map(|_| ()))
            .expect("allocate 48 bytes");
        expect_eq!(id, 0);

        // Now buffer has 0 remaining bytes. Allocating 1 byte fails with NO_MEMORY.
        let blob1_data = [2u8; 1];
        let (_mem1, ptr1) = make_user_in(&blob1_data).expect("user mem 1");
        let res: Result<u32, Status> = alloc
            .allocate_with(1, |dest| ptr1.copy_slice_from_user(dest).map(|_| ()))
            .map_err(Into::into);
        expect_true!(res == Err(Status::NO_MEMORY));
    }

    /// Tests BlobIdAllocator data integrity and corruption handling.
    #[test]
    fn test_blob_id_allocator_corruption_detection() {
        const BUF_SIZE: usize = 128;
        let mut buf = Box::<[u64]>::try_new_zeroed_slice(BUF_SIZE / 8).expect("allocation failed");
        let base = buf.as_mut_ptr() as usize;

        let slice = unsafe { slice::from_raw_parts_mut(base as *mut u8, BUF_SIZE) };
        let alloc = BlobIdAllocator::init_from_slice(slice, ZeroFill::No);

        // Corrupt header by setting blob_head < index_end
        let corrupted_hdr = Header { next_id: 1, blob_head: 8 };
        unsafe {
            ptr::write_volatile(base as *mut u64, corrupted_hdr.to_u64());
        }

        let blob_data = [0u8; 4];
        let (_mem, ptr) = make_user_in(&blob_data).expect("user mem");
        let res: Result<u32, Status> = alloc
            .allocate_with(4, |dest| ptr.copy_slice_from_user(dest).map(|_| ()))
            .map_err(Into::into);
        expect_true!(res == Err(Status::IO_DATA_INTEGRITY));

        // Re-initialize and corrupt index slot to cause CAS failure
        let slice = unsafe { slice::from_raw_parts_mut(base as *mut u8, BUF_SIZE) };
        let alloc = BlobIdAllocator::init_from_slice(slice, ZeroFill::No);
        unsafe {
            // Slot for index 0 is at base + 8. Write non-zero value to it.
            ptr::write_volatile((base + 8) as *mut u64, 0x1234);
        }
        let res2: Result<u32, Status> = alloc
            .allocate_with(4, |dest| ptr.copy_slice_from_user(dest).map(|_| ()))
            .map_err(Into::into);
        expect_true!(res2 == Err(Status::IO_DATA_INTEGRITY));
    }

    /// Tests IobEndpointId enum methods.
    #[test]
    fn test_iob_endpoint_id() {
        expect_true!(IobEndpointId::Ep0.other() == IobEndpointId::Ep1);
        expect_true!(IobEndpointId::Ep1.other() == IobEndpointId::Ep0);
    }

    /// Tests IoBufferDispatcher::create argument validation.
    #[test]
    fn test_create_validation() {
        let mut region = unsafe { mem::zeroed::<zx_iob_region_t>() };
        region.r#type = ZX_IOB_REGION_TYPE_PRIVATE;
        region.access = ZX_IOB_ACCESS_EP0_CAN_MAP_READ | ZX_IOB_ACCESS_EP0_CAN_MAP_WRITE;
        region.size = page::SIZE as u64;
        region.discipline.r#type = ZX_IOB_DISCIPLINE_TYPE_NONE;

        // Invalid options
        expect_true!(
            IoBufferDispatcher::create(1, &[region]).map(|_| ()) == Err(Status::INVALID_ARGS)
        );

        // Empty regions
        expect_true!(IoBufferDispatcher::create(0, &[]).map(|_| ()) == Err(Status::INVALID_ARGS));

        // No access permissions
        let mut no_access_region = region;
        no_access_region.access = 0;
        expect_true!(
            IoBufferDispatcher::create(0, &[no_access_region]).map(|_| ())
                == Err(Status::INVALID_ARGS)
        );

        // Invalid region type
        let mut invalid_type_region = region;
        invalid_type_region.r#type = 999;
        expect_true!(
            IoBufferDispatcher::create(0, &[invalid_type_region]).map(|_| ())
                == Err(Status::INVALID_ARGS)
        );

        // Invalid discipline: NONE with mediated access
        let mut invalid_disc = region;
        invalid_disc.access |= ZX_IOB_ACCESS_EP0_CAN_MEDIATED_READ;
        expect_true!(
            IoBufferDispatcher::create(0, &[invalid_disc]).map(|_| ()) == Err(Status::INVALID_ARGS)
        );

        // Invalid discipline: ID_ALLOCATOR with mediated read only
        let mut id_alloc_ro = region;
        id_alloc_ro.discipline.r#type = ZX_IOB_DISCIPLINE_TYPE_ID_ALLOCATOR;
        id_alloc_ro.access = ZX_IOB_ACCESS_EP0_CAN_MEDIATED_READ | ZX_IOB_ACCESS_EP1_CAN_MAP_WRITE;
        expect_true!(
            IoBufferDispatcher::create(0, &[id_alloc_ro]).map(|_| ()) == Err(Status::INVALID_ARGS)
        );

        // Unknown discipline type
        let mut unknown_disc = region;
        unknown_disc.discipline.r#type = 999;
        expect_true!(
            IoBufferDispatcher::create(0, &[unknown_disc]).map(|_| ()) == Err(Status::INVALID_ARGS)
        );
    }

    /// Tests dispatcher methods, region info, rights, and child observers.
    #[test]
    fn test_dispatcher_methods_and_region_info() {
        let mut r0 = unsafe { mem::zeroed::<zx_iob_region_t>() };
        r0.r#type = ZX_IOB_REGION_TYPE_PRIVATE;
        r0.access = ZX_IOB_ACCESS_EP0_CAN_MAP_READ
            | ZX_IOB_ACCESS_EP0_CAN_MAP_WRITE
            | ZX_IOB_ACCESS_EP1_CAN_MAP_READ;
        r0.size = page::SIZE as u64;
        r0.discipline.r#type = ZX_IOB_DISCIPLINE_TYPE_NONE;

        let mut r1 = unsafe { mem::zeroed::<zx_iob_region_t>() };
        r1.r#type = ZX_IOB_REGION_TYPE_PRIVATE;
        r1.access = ZX_IOB_ACCESS_EP0_CAN_MAP_READ
            | ZX_IOB_ACCESS_EP1_CAN_MAP_READ
            | ZX_IOB_ACCESS_EP1_CAN_MAP_WRITE;
        r1.size = page::SIZE as u64;
        r1.discipline.r#type = ZX_IOB_DISCIPLINE_TYPE_NONE;

        let (h0, h1, rights) =
            IoBufferDispatcher::create(0, &[r0, r1]).expect("failed to create iob");
        expect_eq!(rights, ZX_DEFAULT_IOB_RIGHTS);
        expect_eq!(IoBufferDispatcher::default_rights(), ZX_DEFAULT_IOB_RIGHTS);

        let d0 = h0.dispatcher();
        let d1 = h1.dispatcher();

        expect_eq!(d0.region_count(), 2);
        expect_eq!(d1.region_count(), 2);

        let info0 = d0.get_info();
        expect_eq!(info0.region_count, 2);
        expect_eq!(info0.options, 0);

        // Query VMOs
        let vmo0 = d0.get_vmo(0).expect("get_vmo 0");
        let vmo1 = d0.get_vmo(1).expect("get_vmo 1");
        expect_true!(vmo0.user_id() != 0);
        expect_true!(vmo1.user_id() != 0);
        expect_true!(d0.get_vmo(2).map(|_| ()) == Err(Status::OUT_OF_RANGE));

        // Map rights
        expect_eq!(
            d0.get_map_rights(ZX_DEFAULT_IOB_RIGHTS, 0),
            ZX_RIGHT_READ | ZX_RIGHT_WRITE | ZX_RIGHT_MAP
        );
        expect_eq!(d1.get_map_rights(ZX_DEFAULT_IOB_RIGHTS, 0), ZX_RIGHT_READ | ZX_RIGHT_MAP);
        expect_eq!(d0.get_map_rights(ZX_DEFAULT_IOB_RIGHTS, 1), ZX_RIGHT_READ | ZX_RIGHT_MAP);
        expect_eq!(
            d1.get_map_rights(ZX_DEFAULT_IOB_RIGHTS, 1),
            ZX_RIGHT_READ | ZX_RIGHT_WRITE | ZX_RIGHT_MAP
        );
        // Masking with limited rights
        expect_eq!(d0.get_map_rights(ZX_RIGHT_READ, 0), ZX_RIGHT_READ);
        expect_eq!(d0.get_map_rights(ZX_DEFAULT_IOB_RIGHTS, 2), 0);

        // Region info swapping
        let rinfo0_ep0 = d0.get_region_info(0);
        let rinfo0_ep1 = d1.get_region_info(0);
        expect_eq!(rinfo0_ep0.region.access, r0.access);
        expect_eq!(
            rinfo0_ep1.region.access,
            ZX_IOB_ACCESS_EP1_CAN_MAP_READ
                | ZX_IOB_ACCESS_EP1_CAN_MAP_WRITE
                | ZX_IOB_ACCESS_EP0_CAN_MAP_READ
        );

        // as_child_observer pointer is non-null
        expect_nonnull!(IoBufferDispatcher::as_child_observer(d0));
        expect_nonnull!(IoBufferDispatcher::as_child_observer(d1));

        // create_mappable_vmo_for_region
        let mappable = d0.create_mappable_vmo_for_region(0).expect("create mappable vmo");
        expect_eq!(mappable.user_id(), vmo0.user_id());
        expect_true!(d0.create_mappable_vmo_for_region(2).map(|_| ()) == Err(Status::OUT_OF_RANGE));

        // set_name_from_bytes and get_name
        expect_ok!(d0.set_name_from_bytes(b"test_iob_name"));
        expect_true!(d0.get_name().as_bytes() == b"test_iob_name");
    }

    /// Tests ID allocator discipline operations and type safety.
    #[test]
    fn test_id_allocator_and_discipline_type_safety() {
        let mut region = unsafe { mem::zeroed::<zx_iob_region_t>() };
        region.r#type = ZX_IOB_REGION_TYPE_PRIVATE;
        region.access = ZX_IOB_ACCESS_EP0_CAN_MEDIATED_WRITE | ZX_IOB_ACCESS_EP1_CAN_MAP_READ;
        region.size = page::SIZE as u64;
        region.discipline.r#type = ZX_IOB_DISCIPLINE_TYPE_ID_ALLOCATOR;

        let (h0, h1, _) =
            IoBufferDispatcher::create(0, &[region]).expect("create id allocator iob");
        let d0 = h0.dispatcher();
        let d1 = h1.dispatcher();

        let blob_data = [42u8; 16];
        let (_mem, ptr) = make_user_in(&blob_data).expect("user mem");

        // EP0 has mediated write rights -> allocate_id succeeds
        let id = d0.allocate_id(0, ptr, blob_data.len()).expect("allocate_id ep0");
        expect_eq!(id, 0);

        // EP1 lacks mediated write rights -> ACCESS_DENIED
        let res_denied = d1.allocate_id(0, ptr, blob_data.len());
        expect_true!(res_denied == Err(Status::ACCESS_DENIED));

        // Out of range region index -> OUT_OF_RANGE
        let res_oor = d0.allocate_id(1, ptr, blob_data.len());
        expect_true!(res_oor == Err(Status::OUT_OF_RANGE));

        // Calling write on ID allocator discipline -> WRONG_TYPE
        let dummy_iovec = UserInPtr::<zx_iovec_t>::new(core::ptr::null());
        let res_wt = d0.write(0, dummy_iovec, 0);
        expect_true!(res_wt == Err(Status::WRONG_TYPE));
    }

    /// Tests ZX_IOB_PEER_CLOSED signal propagation with mapped child VMO lifecycle.
    #[test]
    fn test_peer_closed_signal_with_child_vmo() {
        let mut region = unsafe { mem::zeroed::<zx_iob_region_t>() };
        region.r#type = ZX_IOB_REGION_TYPE_PRIVATE;
        region.access = ZX_IOB_ACCESS_EP0_CAN_MAP_READ
            | ZX_IOB_ACCESS_EP0_CAN_MAP_WRITE
            | ZX_IOB_ACCESS_EP1_CAN_MAP_READ
            | ZX_IOB_ACCESS_EP1_CAN_MAP_WRITE;
        region.size = page::SIZE as u64;
        region.discipline.r#type = ZX_IOB_DISCIPLINE_TYPE_NONE;

        let (h0, h1, _) = IoBufferDispatcher::create(0, &[region]).expect("create iob");
        let d0 = h0.dispatcher();
        let d1 = h1.dispatcher();

        // Create a child VMO on endpoint 1
        let child_vmo = d1.create_mappable_vmo_for_region(0).expect("create child vmo");

        // Drop endpoint 1 handle
        drop(h1);

        // d0 should NOT have PEER_CLOSED yet because child VMO is still alive
        {
            ksync::lock!(let guard = d0.state().peered.lock());
            let sigs = d0.signals_state_locked(guard.token());
            expect_eq!(sigs & ZX_IOB_PEER_CLOSED, 0);
        }

        // Dropping child VMO triggers on_zero_child
        drop(child_vmo);

        // Now d0 should observe PEER_CLOSED
        {
            ksync::lock!(let guard = d0.state().peered.lock());
            let sigs = d0.signals_state_locked(guard.token());
            expect_true!((sigs & ZX_IOB_PEER_CLOSED) != 0);
        }
    }

    /// Tests that closing an endpoint's last handle unregisters its child observers.
    #[test]
    fn test_zero_handles_clears_child_observer() {
        // SAFETY: `zx_iob_region_t` is a C ABI struct of integer/union fields for which all-zeros
        // is a valid bit pattern.
        let mut region = unsafe { mem::zeroed::<zx_iob_region_t>() };
        region.r#type = ZX_IOB_REGION_TYPE_PRIVATE;
        region.access = ZX_IOB_ACCESS_EP0_CAN_MAP_READ
            | ZX_IOB_ACCESS_EP0_CAN_MAP_WRITE
            | ZX_IOB_ACCESS_EP1_CAN_MAP_READ
            | ZX_IOB_ACCESS_EP1_CAN_MAP_WRITE;
        region.size = page::SIZE as u64;
        region.discipline.r#type = ZX_IOB_DISCIPLINE_TYPE_NONE;

        let (h0, h1, _) = unwrap_ok!(IoBufferDispatcher::create(0, &[region]));
        let d0 = h0.dispatcher().clone();
        let child_vmo = unwrap_ok!(h1.dispatcher().create_mappable_vmo_for_region(0));

        // Close endpoint 1 first so d0 has peer_zero_handles == true while child_vmo is alive.
        drop(h1);
        // Close endpoint 0's last handle while keeping d0 alive via its RefPtr. This must clear
        // d0's observer on endpoint 1's region VMO before d0 enters destruction.
        drop(h0);

        // Dropping child_vmo now must not invoke d0's OnZeroChild callback.
        drop(child_vmo);
        {
            ksync::lock!(let guard = d0.state().peered.lock());
            let sigs = d0.signals_state_locked(guard.token());
            expect_eq!(sigs & ZX_IOB_PEER_CLOSED, 0);
        }
    }

    /// Tests ID allocator discipline variant and allocator extraction.
    #[test]
    fn test_id_allocator_variant() {
        let page_size = page::SIZE as u64;
        let vmo0 = VmObjectPaged::create(ALLOC_FLAG_ANY, 0, page_size).expect("create vmo0");
        let vmo1 = VmObjectPaged::create(ALLOC_FLAG_ANY, 0, page_size).expect("create vmo1");
        let kernel_vmo =
            VmObjectPaged::create(ALLOC_FLAG_ANY, 0, page_size).expect("create kernel_vmo");
        let vmo0 = VmObjectPaged::into_vm_object(vmo0);
        let vmo1 = VmObjectPaged::into_vm_object(vmo1);
        let kernel_vmo = VmObjectPaged::into_vm_object(kernel_vmo);

        let mut region = unsafe { mem::zeroed::<zx_iob_region_t>() };
        region.r#type = ZX_IOB_REGION_TYPE_PRIVATE;
        region.access = ZX_IOB_ACCESS_EP0_CAN_MEDIATED_WRITE | ZX_IOB_ACCESS_EP1_CAN_MAP_READ;
        region.size = page_size;
        region.discipline.r#type = ZX_IOB_DISCIPLINE_TYPE_ID_ALLOCATOR;

        let variant = IoBufferDispatcher::create_iob_region_variant(
            vmo0.clone(),
            vmo1.clone(),
            kernel_vmo,
            &region,
            vmo0.user_id(),
            None,
        )
        .expect("create id allocator variant");

        // EP0 has mediated write rights -> allocate_id succeeds
        let blob_data = [42u8; 16];
        let (_mem, ptr) = make_user_in(&blob_data).expect("user mem");
        let id =
            variant.allocate_id(IobEndpointId::Ep0, ptr, blob_data.len()).expect("allocate_id ep0");
        expect_eq!(id, 0);

        let id = variant
            .allocate_id(IobEndpointId::Ep0, ptr, blob_data.len())
            .expect("allocate_id ep0 second");
        expect_eq!(id, 1);

        // EP1 lacks mediated write rights -> ACCESS_DENIED
        expect_true!(matches!(
            variant.allocate_id(IobEndpointId::Ep1, ptr, blob_data.len()),
            Err(Status::ACCESS_DENIED)
        ));

        // Calling write on ID allocator discipline -> WRONG_TYPE
        let iovec = zx_iovec_t { buffer: ptr.as_ptr().cast_mut(), capacity: blob_data.len() };
        let (_vec_mem, vec_ptr) = make_user_in_iovec(&[iovec]).expect("user vec mem");
        expect_true!(matches!(
            variant.write(IobEndpointId::Ep0, vec_ptr, 1),
            Err(Status::WRONG_TYPE)
        ));
    }

    /// Tests mediated write ring buffer discipline without lock violation.
    #[test]
    fn test_mediated_write_ring_buffer_variant() {
        let page_size = page::SIZE as u64;
        let (sr_handle, _) =
            IoBufferSharedRegionDispatcher::create(2 * page_size).expect("create shared region");
        let sr_disp = sr_handle.dispatcher().clone();

        let vmo0 = VmObjectPaged::create(ALLOC_FLAG_ANY, 0, page_size).expect("create vmo0");
        let vmo1 = VmObjectPaged::create(ALLOC_FLAG_ANY, 0, page_size).expect("create vmo1");
        let vmo0 = VmObjectPaged::into_vm_object(vmo0);
        let vmo1 = VmObjectPaged::into_vm_object(vmo1);

        let mut region = unsafe { mem::zeroed::<zx_iob_region_t>() };
        region.r#type = ZX_IOB_REGION_TYPE_SHARED;
        region.access = ZX_IOB_ACCESS_EP0_CAN_MEDIATED_WRITE | ZX_IOB_ACCESS_EP1_CAN_MAP_READ;
        region.size = 0;
        region.discipline.r#type = ZX_IOB_DISCIPLINE_TYPE_MEDIATED_WRITE_RING_BUFFER;
        region.discipline.extension.ring_buffer.tag = 0x1234_5678;

        let variant = IoBufferDispatcher::create_iob_region_variant(
            vmo0.clone(),
            vmo1.clone(),
            vmo0.clone(),
            &region,
            sr_disp.get_koid(),
            Some(sr_disp.clone()),
        )
        .expect("create mediated write ring buffer variant");

        // Perform write through variant (assert_no_locks_held runs inside shared_region.write)
        let msg_data = [42u8; 8];
        let (_msg_mem, msg_ptr) = make_user_in(&msg_data).expect("user msg mem");
        let iovec = zx_iovec_t { buffer: msg_ptr.as_ptr().cast_mut(), capacity: msg_data.len() };
        let (_vec_mem, vec_ptr) = make_user_in_iovec(&[iovec]).expect("user vec mem");
        expect_ok!(variant.write(IobEndpointId::Ep0, vec_ptr, 1));

        // EP1 lacks mediated write rights -> ACCESS_DENIED
        expect_true!(matches!(
            variant.write(IobEndpointId::Ep1, vec_ptr, 1),
            Err(Status::ACCESS_DENIED)
        ));

        // Calling allocate_id on mediated write ring buffer discipline -> WRONG_TYPE
        expect_true!(matches!(
            variant.allocate_id(IobEndpointId::Ep0, msg_ptr, msg_data.len()),
            Err(Status::WRONG_TYPE)
        ));
    }

    /// Counts active mappings in `kernel_aspace` backed by `target_vmo`.
    fn count_kernel_mappings_for_vmo(target_vmo: &RefPtr<VmObject>) -> Result<usize, Status> {
        struct VmoMappingCounter {
            target: *const VmObject,
            count: usize,
        }

        impl VmEnumerator for VmoMappingCounter {
            fn on_vm_mapping(
                &mut self,
                map: &VmMapping,
                _vmar: &VmAddressRegion,
                _depth: u32,
                guard: Pin<&mut VmAspaceGuard<'_>>,
            ) -> Status {
                if ptr::eq(RefPtr::as_ptr(map.live_object_locked(guard.token())), self.target) {
                    self.count += 1;
                }
                Status::NEXT
            }
        }

        let kernel_vmar = VmAspace::kernel_aspace().root_vmar().ok_or(Status::BAD_STATE)?;
        let mut counter = VmoMappingCounter { target: &**target_vmo, count: 0 };
        kernel_vmar.enumerate_children(&mut counter)?;
        Ok(counter.count)
    }

    fn zeroed_iob_region() -> zx_iob_region_t {
        // SAFETY: `zx_iob_region_t` is a plain C ABI struct/union whose all-zeroes bit pattern is
        // valid.
        unsafe { mem::zeroed::<zx_iob_region_t>() }
    }

    /// Verifies ID allocator error paths never leak kernel mappings or pins.
    #[test]
    fn test_id_allocator_unmaps_on_error_and_drop() {
        let page_size = page::SIZE as u64;
        let vmo0 = VmObjectPaged::into_vm_object(unwrap_ok!(VmObjectPaged::create(
            ALLOC_FLAG_ANY,
            0,
            page_size
        )));
        let vmo1 = VmObjectPaged::into_vm_object(unwrap_ok!(VmObjectPaged::create(
            ALLOC_FLAG_ANY,
            0,
            page_size
        )));
        let kernel_vmo = VmObjectPaged::into_vm_object(unwrap_ok!(VmObjectPaged::create(
            ALLOC_FLAG_ANY,
            0,
            page_size
        )));
        let initial_refs = kernel_vmo.ref_count().ref_count_debug();
        expect_eq!(unwrap_ok!(count_kernel_mappings_for_vmo(&kernel_vmo)), 0);

        let mut region = zeroed_iob_region();
        region.r#type = ZX_IOB_REGION_TYPE_PRIVATE;
        region.access = ZX_IOB_ACCESS_EP0_CAN_MEDIATED_WRITE | ZX_IOB_ACCESS_EP1_CAN_MAP_READ;
        region.discipline.r#type = ZX_IOB_DISCIPLINE_TYPE_ID_ALLOCATOR;

        // Pin failure (region size exceeds backing VMO size): never maps into kernel_aspace.
        region.size = 2 * page_size;
        expect_err!(
            IoBufferDispatcher::create_iob_region_variant(
                vmo0.clone(),
                vmo1.clone(),
                kernel_vmo.clone(),
                &region,
                vmo0.user_id(),
                None,
            ),
            Status::OUT_OF_RANGE
        );
        expect_eq!(unwrap_ok!(count_kernel_mappings_for_vmo(&kernel_vmo)), 0);
        expect_eq!(kernel_vmo.ref_count().ref_count_debug(), initial_refs);
        expect_false!(kernel_vmo.debug_is_range_pinned(0, page_size));

        // Zero-sized mediated ID allocator region is rejected before pinning or mapping.
        region.size = 0;
        expect_err!(
            IoBufferDispatcher::create_iob_region_variant(
                vmo0.clone(),
                vmo1.clone(),
                kernel_vmo.clone(),
                &region,
                vmo0.user_id(),
                None,
            ),
            Status::INVALID_ARGS
        );
        expect_eq!(unwrap_ok!(count_kernel_mappings_for_vmo(&kernel_vmo)), 0);
        expect_eq!(kernel_vmo.ref_count().ref_count_debug(), initial_refs);

        // Oversized (> u32::MAX) mediated ID allocator region is rejected before pinning/mapping.
        region.size = (u32::MAX as u64) + page_size;
        expect_err!(
            IoBufferDispatcher::create_iob_region_variant(
                vmo0.clone(),
                vmo1.clone(),
                kernel_vmo.clone(),
                &region,
                vmo0.user_id(),
                None,
            ),
            Status::OUT_OF_RANGE
        );
        expect_eq!(unwrap_ok!(count_kernel_mappings_for_vmo(&kernel_vmo)), 0);
        expect_eq!(kernel_vmo.ref_count().ref_count_debug(), initial_refs);

        // `map_range` failure after `create_vm_mapping_no_overwrite`: mapping must be destroyed
        // before unpinning so zero kernel mappings or pins leak.
        region.size = page_size;
        let mut mapping_seen_before_err = Err(Status::INTERNAL);
        let res = IobRegionIdAllocator::new_with(
            vmo0.clone(),
            vmo1.clone(),
            Some(kernel_vmo.clone()),
            &region,
            vmo0.user_id(),
            |_mapping, _size| {
                mapping_seen_before_err = count_kernel_mappings_for_vmo(&kernel_vmo);
                Err(Status::NO_MEMORY)
            },
        );
        expect_err!(res, Status::NO_MEMORY);
        expect_eq!(unwrap_ok!(mapping_seen_before_err), 1);
        expect_eq!(unwrap_ok!(count_kernel_mappings_for_vmo(&kernel_vmo)), 0);
        expect_eq!(kernel_vmo.ref_count().ref_count_debug(), initial_refs);
        expect_false!(kernel_vmo.debug_is_range_pinned(0, page_size));

        // Normal mediated lifecycle: mapped and pinned while live, cleanly unmapped on drop.
        {
            let _variant = unwrap_ok!(IoBufferDispatcher::create_iob_region_variant(
                vmo0.clone(),
                vmo1.clone(),
                kernel_vmo.clone(),
                &region,
                vmo0.user_id(),
                None,
            ));
            expect_eq!(unwrap_ok!(count_kernel_mappings_for_vmo(&kernel_vmo)), 1);
            expect_true!(kernel_vmo.debug_is_range_pinned(0, page_size));
        }
        expect_eq!(unwrap_ok!(count_kernel_mappings_for_vmo(&kernel_vmo)), 0);
        expect_eq!(kernel_vmo.ref_count().ref_count_debug(), initial_refs);
        expect_false!(kernel_vmo.debug_is_range_pinned(0, page_size));

        // Non-mediated ID allocator region does not pin or create a kernel mapping.
        let mut unmediated_region = region;
        unmediated_region.access = ZX_IOB_ACCESS_EP0_CAN_MAP_READ | ZX_IOB_ACCESS_EP0_CAN_MAP_WRITE;
        let unmediated_variant = unwrap_ok!(IoBufferDispatcher::create_iob_region_variant(
            vmo0.clone(),
            vmo1.clone(),
            kernel_vmo.clone(),
            &unmediated_region,
            vmo0.user_id(),
            None,
        ));
        expect_eq!(unwrap_ok!(count_kernel_mappings_for_vmo(&kernel_vmo)), 0);
        expect_eq!(kernel_vmo.ref_count().ref_count_debug(), initial_refs);
        expect_false!(kernel_vmo.debug_is_range_pinned(0, page_size));
        expect_err!(
            unmediated_variant.allocate_id(IobEndpointId::Ep0, UserInPtr::new(ptr::null()), 0),
            Status::ACCESS_DENIED
        );
    }

    /// Verifies endpoint allocation failure reclaims shared state and unmaps regions.
    #[test]
    fn test_create_single_error_reclaims_shared_state_and_unmaps() {
        let page_size = page::SIZE as u64;
        let vmo0 = VmObjectPaged::into_vm_object(unwrap_ok!(VmObjectPaged::create(
            ALLOC_FLAG_ANY,
            0,
            page_size
        )));
        let vmo1 = VmObjectPaged::into_vm_object(unwrap_ok!(VmObjectPaged::create(
            ALLOC_FLAG_ANY,
            0,
            page_size
        )));
        let kernel_vmo = VmObjectPaged::into_vm_object(unwrap_ok!(VmObjectPaged::create(
            ALLOC_FLAG_ANY,
            0,
            page_size
        )));
        let initial_vmo_refs = kernel_vmo.ref_count().ref_count_debug();

        let mut region = zeroed_iob_region();
        region.r#type = ZX_IOB_REGION_TYPE_PRIVATE;
        region.access = ZX_IOB_ACCESS_EP0_CAN_MEDIATED_WRITE | ZX_IOB_ACCESS_EP1_CAN_MAP_READ;
        region.size = page_size;
        region.discipline.r#type = ZX_IOB_DISCIPLINE_TYPE_ID_ALLOCATOR;

        let regions = unwrap_ok!(IoBufferDispatcher::create_regions_with(1, |_| {
            IoBufferDispatcher::create_iob_region_variant(
                vmo0.clone(),
                vmo1.clone(),
                kernel_vmo.clone(),
                &region,
                vmo0.user_id(),
                None,
            )
        }));
        let shared_state =
            unwrap_ok!(SharedIobState::create(regions).map_err(|_| Status::NO_MEMORY));
        let holder =
            unwrap_ok!(PeerHolder::<IoBufferDispatcher>::create().map_err(|_| Status::NO_MEMORY));
        expect_eq!(unwrap_ok!(count_kernel_mappings_for_vmo(&kernel_vmo)), 1);

        // Failing on the first endpoint reclaims both raw pointers immediately.
        // SAFETY: Closure returns `ZX_ERR_NO_MEMORY` without adopting either raw pointer.
        let fail_ep0 = unsafe {
            IoBufferDispatcher::create_single_with(
                holder.clone(),
                IobEndpointId::Ep0,
                shared_state.clone(),
                |_, _, _, _| Status::NO_MEMORY.into_raw(),
            )
        };
        expect_err!(fail_ep0, Status::NO_MEMORY);
        expect_eq!(holder.ref_count().ref_count_debug(), 1);
        expect_eq!(shared_state.ref_count().ref_count_debug(), 1);

        // Succeeding on ep0 and failing on ep1 reclaims ep1's raw pointers, so dropping `handle0`
        // and `shared_state` tears down the kernel mapping and unpins the VMO.
        // SAFETY: `cpp_io_buffer_dispatcher_create` adopts both pointers on `ZX_OK` and neither
        // on error.
        let handle0 = unwrap_ok!(unsafe {
            IoBufferDispatcher::create_single_with(
                holder.clone(),
                IobEndpointId::Ep0,
                shared_state.clone(),
                |h, id, s, out| cpp_io_buffer_dispatcher_create(h, id, s, out),
            )
        });
        // SAFETY: Closure returns `ZX_ERR_NO_MEMORY` without adopting either raw pointer.
        let fail_ep1 = unsafe {
            IoBufferDispatcher::create_single_with(
                holder.clone(),
                IobEndpointId::Ep1,
                shared_state.clone(),
                |_, _, _, _| Status::NO_MEMORY.into_raw(),
            )
        };
        expect_err!(fail_ep1, Status::NO_MEMORY);
        expect_eq!(holder.ref_count().ref_count_debug(), 2);
        expect_eq!(shared_state.ref_count().ref_count_debug(), 2);

        drop(handle0);
        expect_eq!(holder.ref_count().ref_count_debug(), 1);
        expect_eq!(shared_state.ref_count().ref_count_debug(), 1);
        drop(shared_state);

        expect_eq!(unwrap_ok!(count_kernel_mappings_for_vmo(&kernel_vmo)), 0);
        expect_eq!(kernel_vmo.ref_count().ref_count_debug(), initial_vmo_refs);
        expect_false!(kernel_vmo.debug_is_range_pinned(0, page_size));
    }

    fn has_peer_closed_signal(disp: &IoBufferDispatcher) -> bool {
        ksync::lock!(let guard = disp.state().peered.lock());
        (disp.signals_state_locked(guard.token()) & ZX_IOB_PEER_CLOSED) != 0
    }

    fn peer_map_counts(disp: &IoBufferDispatcher) -> (usize, usize) {
        ksync::lock!(let guard = disp.state().lock());
        (*guard.peer_mapped_regions(), *guard.peer_pending_maps())
    }

    fn rw_map_region() -> zx_iob_region_t {
        let mut region = zeroed_iob_region();
        region.r#type = ZX_IOB_REGION_TYPE_PRIVATE;
        region.access = ZX_IOB_ACCESS_EP0_CAN_MAP_READ
            | ZX_IOB_ACCESS_EP0_CAN_MAP_WRITE
            | ZX_IOB_ACCESS_EP1_CAN_MAP_READ
            | ZX_IOB_ACCESS_EP1_CAN_MAP_WRITE;
        region.size = page::SIZE as u64;
        region.discipline.r#type = ZX_IOB_DISCIPLINE_TYPE_NONE;
        region
    }

    /// Verifies mapping fails with `BAD_HANDLE` once the endpoint has hit zero handles.
    #[test]
    fn test_create_mappable_vmo_after_zero_handles_returns_bad_handle() {
        let region = rw_map_region();
        let (h0, h1, _) = unwrap_ok!(IoBufferDispatcher::create(0, &[region]));
        let d0_ref = h0.dispatcher().clone();
        let d1 = h1.dispatcher();

        drop(h0);
        expect_true!(has_peer_closed_signal(d1));
        expect_err!(d0_ref.create_mappable_vmo_for_region(0), Status::BAD_HANDLE);
        expect_true!(has_peer_closed_signal(d1));
        let (mapped, pending) = peer_map_counts(d1);
        expect_eq!(mapped, 0);
        expect_eq!(pending, 0);
    }

    /// Verifies handle closure mid-map defers `ZX_IOB_PEER_CLOSED` without skipping accounting.
    #[test]
    fn test_create_mappable_vmo_concurrent_self_close() {
        let region = rw_map_region();

        // Case 1: Child creation succeeds while the endpoint closes its last handle mid-call.
        {
            let (h0, h1, _) = unwrap_ok!(IoBufferDispatcher::create(0, &[region]));
            let d0_ref = h0.dispatcher().clone();
            let d1 = h1.dispatcher();
            let mut peer_closed_during_call = true;

            let child =
                unwrap_ok!(d0_ref.create_mappable_vmo_for_region_with(0, |vmo, resizability| {
                    let res = vmo.create_child_reference(resizability, 0, 0, true)?;
                    drop(h0);
                    peer_closed_during_call = has_peer_closed_signal(d1);
                    Ok(res)
                }));
            expect_false!(peer_closed_during_call);
            expect_false!(has_peer_closed_signal(d1));
            let (mapped, pending) = peer_map_counts(d1);
            expect_eq!(mapped, 1);
            expect_eq!(pending, 0);

            // Dropping the child VMO invokes `d1.on_zero_child()` and asserts `ZX_IOB_PEER_CLOSED`.
            drop(child);
            expect_true!(has_peer_closed_signal(d1));
            let (mapped, pending) = peer_map_counts(d1);
            expect_eq!(mapped, 0);
            expect_eq!(pending, 0);
        }

        // Case 2: Child creation fails while the endpoint closes its last handle mid-call.
        {
            let (h0, h1, _) = unwrap_ok!(IoBufferDispatcher::create(0, &[region]));
            let d0_ref = h0.dispatcher().clone();
            let d1 = h1.dispatcher();
            let mut peer_closed_during_call = true;

            let res = d0_ref.create_mappable_vmo_for_region_with(0, |_vmo, _resizability| {
                drop(h0);
                peer_closed_during_call = has_peer_closed_signal(d1);
                Err(Status::NO_MEMORY)
            });
            expect_err!(res, Status::NO_MEMORY);
            expect_false!(peer_closed_during_call);
            expect_true!(has_peer_closed_signal(d1));
            let (mapped, pending) = peer_map_counts(d1);
            expect_eq!(mapped, 0);
            expect_eq!(pending, 0);
        }

        // Case 3: An existing mapping drops and the endpoint closes while a second map fails.
        {
            let (h0, h1, _) = unwrap_ok!(IoBufferDispatcher::create(0, &[region]));
            let d0_ref = h0.dispatcher().clone();
            let d1 = h1.dispatcher();
            let child1 = unwrap_ok!(d0_ref.create_mappable_vmo_for_region(0));
            let mut peer_closed_after_zero_child = true;

            let res = d0_ref.create_mappable_vmo_for_region_with(0, |_vmo, _resizability| {
                drop(h0);
                drop(child1);
                peer_closed_after_zero_child = has_peer_closed_signal(d1);
                Err(Status::NO_MEMORY)
            });
            expect_err!(res, Status::NO_MEMORY);
            expect_false!(peer_closed_after_zero_child);
            expect_true!(has_peer_closed_signal(d1));
            let (mapped, pending) = peer_map_counts(d1);
            expect_eq!(mapped, 0);
            expect_eq!(pending, 0);
        }
    }

    /// Verifies mapping/unmapping after peer close does not panic or underflow counters.
    #[test]
    fn test_create_mappable_vmo_with_peer_zero_handles_and_live_observer() {
        let region = rw_map_region();

        // Case 1: Peer closes handles before mapping while a `RefPtr` keeps it alive.
        {
            let (h0, h1, _) = unwrap_ok!(IoBufferDispatcher::create(0, &[region]));
            let d0 = h0.dispatcher();
            let d1_ref = h1.dispatcher().clone();
            let ep0_vmo = unwrap_ok!(d0.get_vmo(0));
            expect_true!(ep0_vmo.is_child_observer_valid());

            drop(h1);
            expect_true!(has_peer_closed_signal(d0));
            // `on_zero_handles_unlocked` clears the observer before `d1_ref` is dropped.
            expect_false!(ep0_vmo.is_child_observer_valid());

            let child = unwrap_ok!(d0.create_mappable_vmo_for_region(0));
            drop(child);

            // Simulate a late `on_zero_child()` callback racing between `on_zero_handles_locked`
            // and `on_zero_handles_unlocked`: must return early without underflowing even on
            // `lk_debug_level_0` builds.
            d1_ref.on_zero_child();
            let (mapped, pending) = peer_map_counts(&d1_ref);
            expect_eq!(mapped, 0);
            expect_eq!(pending, 0);

            drop(d1_ref);
            let child_after_destroy = unwrap_ok!(d0.create_mappable_vmo_for_region(0));
            drop(child_after_destroy);
        }

        // Case 2: Peer closes handles mid-child creation while a `RefPtr` keeps it alive.
        {
            let (h0, h1, _) = unwrap_ok!(IoBufferDispatcher::create(0, &[region]));
            let d0 = h0.dispatcher();
            let d1_ref = h1.dispatcher().clone();

            let child =
                unwrap_ok!(d0.create_mappable_vmo_for_region_with(0, |vmo, resizability| {
                    let res = vmo.create_child_reference(resizability, 0, 0, true)?;
                    drop(h1);
                    Ok(res)
                }));
            expect_true!(has_peer_closed_signal(d0));
            drop(child);
            d1_ref.on_zero_child();
            let (mapped, pending) = peer_map_counts(&d1_ref);
            expect_eq!(mapped, 0);
            expect_eq!(pending, 0);
            drop(d1_ref);
        }
    }

    /// Verifies dropping the final peer `RefPtr` after a concurrent close happens outside the lock.
    #[test]
    fn test_last_ref_peer_drop_outside_lock() {
        let region = rw_map_region();
        let (h0, h1, _) = unwrap_ok!(IoBufferDispatcher::create(0, &[region]));
        let d0 = h0.dispatcher();
        let ep0_vmo = unwrap_ok!(d0.get_vmo(0));

        // `create_mappable_vmo_for_region_with` holds the final `RefPtr` to `peer` after `h1`
        // closes mid-map, so `drop(peer)` triggers deferred destruction outside `peered.lock()`.
        let child = unwrap_ok!(d0.create_mappable_vmo_for_region_with(0, |vmo, resizability| {
            let res = vmo.create_child_reference(resizability, 0, 0, true)?;
            drop(h1);
            Ok(res)
        }));
        expect_true!(has_peer_closed_signal(d0));
        expect_false!(ep0_vmo.is_child_observer_valid());
        drop(child);
    }
}
