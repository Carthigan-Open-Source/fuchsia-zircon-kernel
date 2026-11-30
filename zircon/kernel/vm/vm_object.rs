// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::arch_vm_aspace::{ArchMmuFlags, ArchVmICacheConsistencyManager};
use super::attribution::AttributionCounts;
use super::page::VmPagePtr;
use super::page_source::MultiPageRequest;
use super::physmap::{is_physmap_phys_addr, paddr_to_physmap_ptr};
use super::stream_size_manager::StreamSizeManager;
use super::vm_mapping::{UnmapOptions, VmMapping};
use super::vm_object_paged::VmObjectPaged;
use super::vm_object_physical::VmObjectPhysical;
use super::vm_page_list::VmPageSpliceList;
use crate::arch_rs::ops as arch_ops;
use crate::kernel::relaxed_atomic::RelaxedAtomicU64;
use crate::kernel::types::PAddr;
use crate::ksync_kernel::{TrackedCriticalMutex, TrackedMutex};
use crate::user_copy::{UserInPtr, UserOutPtr};
use bitflags::bitflags;
use core::convert::Infallible;
use core::ffi::{c_int, c_void};
use core::marker::PhantomData;
use core::mem::{MaybeUninit, align_of, offset_of, size_of};
use core::pin::Pin;
use core::ptr::NonNull;
use debug::ltracef;
use fbl::{
    DoublyLinkedList, DoublyLinkedListContainable, DoublyLinkedListNode, HasRefCount, Recyclable,
    RefPtr,
};
use kalloc::AllocError;
use ksync::{KCell, KMutex, KMutexGuard, LockClass, LockToken};
use lazy_init::{LazyInit, NoCheck};
use page;
use pin_init::{PinInit, pin_data, pin_init, pinned_drop};
use vm_object_bindings as bindings;
use zr::pin_init_ffi;
use zx_status::Status;
use zx_types::{ZX_CACHE_POLICY_MASK, ZX_MAX_NAME_LEN, zx_koid_t, zx_status_t};
pub use zx_types::{zx_pager_vmo_stats_t, zx_vmo_lock_state_t};

const LOCAL_TRACE: u32 = 0;

pub use bindings::{
    Resizability, SnapshotType, VmObject_CacheOpType as CacheOpType,
    VmObject_ChildType as ChildType, VmObject_EvictionHint as EvictionHint,
    VmObject_RangeChangeOp as RangeChangeOp, VmObjectChildObserver,
};

/// Argument that specifies the context in which we are supplying pages.
pub type SupplyOptions = bindings::SupplyOptions;

bitflags! {
    #[repr(transparent)]
    #[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
    pub struct VmObjectReadWriteOptions: u8 {
        const NONE = 0;

        /// If set, attempts to read past the end of a VMO will not cause a failure and only copy
        /// the existing bytes instead (i.e. the requested length will be trimmed to the actual VMO
        /// size).
        const TRIM_LENGTH = (1 << 0);
    }
}

zr::static_assert!(
    VmObjectReadWriteOptions::NONE.bits() == bindings::VmObjectReadWriteOptions_None
);
zr::static_assert!(
    VmObjectReadWriteOptions::TRIM_LENGTH.bits() == bindings::VmObjectReadWriteOptions_TrimLength
);

pub use crate::vm::vm_cow_pages::VmCowPagesLockClass as VmObjectLockClass;

pub type VmObjectMutex = KMutex<VmObjectLockClass, TrackedCriticalMutex>;

/// Restricts [`VmObjectInterface`] implementations to the VM object types in this crate.
pub(super) mod sealed {
    /// Supertrait of [`super::VmObjectInterface`] that is only implemented by [`super::VmObject`],
    /// `VmObjectPaged`, and `VmObjectPhysical`.
    ///
    /// # Safety
    ///
    /// Implementors must uphold every contract documented on [`super::VmObjectInterface`] that
    /// unsafe code may rely on (for example, [`super::VmObjectInterface::set_mapping_cache_policy`]
    /// validation and [`super::VmObjectInterface::size_locked`] accuracy).
    pub unsafe trait Sealed {}
}

/// Common interface implemented by [`VmObject`] and its concrete VM object subtypes
/// (`VmObjectPaged` and `VmObjectPhysical`).
///
/// [`VmObject`] implements this trait directly via `#[inline]` runtime dispatch on
/// [`VmObject::is_paged`], matching C++ de-virtualization without indirect calls or fat pointers
/// in long-lived structures like `VmMapping`. Callers that perform multiple operations on the same
/// `&VmObject` can downcast once via [`VmObject::as_typed`], [`VmObject::as_paged`], or
/// [`VmObject::as_physical`].
///
/// The trait is sealed (`unsafe trait Sealed`), so unsafe code may rely on the documented behavior
/// of its methods: the only implementations are `VmObject`, `VmObjectPaged`, and
/// `VmObjectPhysical`.
pub trait VmObjectInterface: sealed::Sealed {
    /// Returns a reference to the embedded base [`VmObject`].
    fn vmo(&self) -> &VmObject;

    /// Returns a reference to this VMO's mutex.
    fn lock_ref(&self) -> &VmObjectMutex;

    /// Returns the size of the VMO in bytes while holding the VMO lock.
    ///
    /// # Safety
    ///
    /// The caller must ensure `token` witnesses ownership of `self`'s own VMO lock (not another
    /// VMO's).
    unsafe fn size_locked(&self, token: &LockToken<'_, VmObjectLockClass>) -> u64;

    /// Returns the size of the VMO in bytes.
    fn size(&self) -> u64 {
        ksync::lock!(let guard = self.lock_ref().lock());
        // SAFETY: `guard` holds `self`'s own VMO lock.
        unsafe { self.size_locked(guard.token()) }
    }

    /// Returns whether the VMO is resizable.
    fn is_resizable(&self) -> bool {
        false
    }

    /// Returns whether the VMO is discardable.
    fn is_discardable(&self) -> bool {
        false
    }

    /// Returns whether the VMO is contiguous.
    fn is_contiguous(&self) -> bool {
        false
    }

    /// Returns whether the VMO is stream compatible.
    fn is_stream_compatible(&self) -> bool {
        false
    }

    /// Returns whether the VMO is backed by a user pager.
    fn is_user_pager_backed(&self) -> bool {
        false
    }

    /// Returns true if the VMO's pages require dirty bit tracking.
    fn is_dirty_tracked(&self) -> bool {
        false
    }

    /// Resizes the VMO to the given size.
    fn resize(&self, _size: u64) -> Result<(), Status> {
        Err(Status::NOT_SUPPORTED)
    }

    /// Commits the specified range of pages in the VMO, finding physical pages to back it.
    /// May block on user pager requests and must be called without locks held.
    fn commit_range(&self, _offset: u64, _len: u64) -> Result<(), Status> {
        Err(Status::NOT_SUPPORTED)
    }

    /// Commits and pins the specified range of pages in the VMO. `len` must be non-zero. `write`
    /// indicates whether the range is being pinned for a write or a read.
    /// May block on user pager requests and must be called without locks held.
    fn commit_range_pinned(&self, offset: u64, len: u64, write: bool) -> Result<(), Status>;

    /// Fetches content in the given range of the VMO. This should operate logically equivalent to
    /// reading such that future reads are quicker.
    /// May block on user pager requests and must be called without locks held.
    fn prefetch_range(&self, offset: u64, len: u64) -> Result<(), Status>;

    /// Decommits a range of pages from the VMO, freeing it back to the default state.
    fn decommit_range(&self, _offset: u64, _len: u64) -> Result<(), Status> {
        Err(Status::NOT_SUPPORTED)
    }

    /// Zeroes a range of the VMO. May release physical pages in the process.
    /// May block on user pager requests and must be called without locks held.
    fn zero_range(&self, _offset: u64, _len: u64) -> Result<(), Status> {
        Err(Status::NOT_SUPPORTED)
    }

    /// Zeroes a range of the VMO and also untracks it from any kind of dirty tracking. For
    /// committed pages, this means that they are released. And any kind of zero markers or
    /// intervals that are inserted will not subscribe to dirty tracking.
    fn zero_range_untracked(&self, _offset: u64, _len: u64) -> Result<(), Status> {
        Err(Status::NOT_SUPPORTED)
    }

    /// Unpins the specified range of pages in the VMO. This asserts if it tries to unpin a page
    /// that is already not pinned (do not expose this function to usermode).
    fn unpin(&self, offset: u64, len: u64);

    /// Checks if all pages in the provided range are pinned.
    /// This is only intended to be used for debugging checks.
    ///
    /// Must not be called with the VMO lock held.
    fn debug_is_range_pinned(&self, offset: u64, len: u64) -> bool;

    /// Locks a range from being discarded by the kernel. Can fail if the range was already
    /// discarded.
    fn try_lock_range(&self, _offset: u64, _len: u64) -> Result<(), Status> {
        Err(Status::NOT_SUPPORTED)
    }

    /// Locks a range from being discarded by the kernel. Guaranteed to succeed.
    /// `zx_vmo_lock_state_t` is populated with relevant information about the locked and discarded
    /// ranges.
    fn lock_range(&self, _offset: u64, _len: u64) -> Result<zx_vmo_lock_state_t, Status> {
        Err(Status::NOT_SUPPORTED)
    }

    /// Unlocks a range, making it available for the kernel to discard. The range could have been
    /// locked either by `try_lock_range` or `lock_range`.
    fn unlock_range(&self, _offset: u64, _len: u64) -> Result<(), Status> {
        Err(Status::NOT_SUPPORTED)
    }

    /// Read/write operators against kernel pointers only.
    /// May block on user pager requests and must be called without locks held.
    ///
    /// Reads `data.len()` bytes from the VMO at `offset` into `data`.
    /// Returns a slice of initialized bytes on success.
    fn read<'a>(
        &self,
        _offset: u64,
        _data: &'a mut [MaybeUninit<u8>],
    ) -> Result<&'a mut [u8], Status> {
        Err(Status::NOT_SUPPORTED)
    }

    /// Writes data from `data` slice into the VMO at `offset`.
    /// May block on user pager requests and must be called without locks held.
    fn write(&self, _offset: u64, _data: &[u8]) -> Result<(), Status> {
        Err(Status::NOT_SUPPORTED)
    }

    /// Reads `size` bytes from the VMO at `offset` into user memory `buffer`.
    fn read_user_bytes(
        &self,
        _buffer: UserOutPtr<u8>,
        _offset: u64,
        _size: usize,
        _options: VmObjectReadWriteOptions,
    ) -> (Result<(), Status>, usize) {
        (Err(Status::NOT_SUPPORTED), 0)
    }

    /// Writes `size` bytes from user memory `buffer` into the VMO at `offset`.
    fn write_user_bytes(
        &self,
        _buffer: UserInPtr<u8>,
        _offset: u64,
        _size: usize,
        _options: VmObjectReadWriteOptions,
        _on_bytes_transferred: Option<&mut dyn FnMut(u64, usize)>,
    ) -> (Result<(), Status>, usize) {
        (Err(Status::NOT_SUPPORTED), 0)
    }

    /// Executes `lookup_fn` on a given range of physical addresses within the VMO.
    ///
    /// Acquires the VMO lock, so must not be called with it held.
    fn lookup_pages(
        &self,
        _offset: u64,
        _len: u64,
        _lookup_fn: &mut dyn FnMut(u64, PAddr) -> Status,
    ) -> Result<(), Status> {
        Err(Status::NOT_SUPPORTED)
    }

    /// Attempts to lookup the given range in the VMO. If it exists and is physically contiguous
    /// returns the paddr of the start of the range. The offset must be page aligned.
    /// Ranges of length zero are considered invalid and will return `Status::INVALID_ARGS`.
    ///
    /// Acquires the VMO lock, so must not be called with it held.
    fn lookup_contiguous(&self, _offset: u64, _len: u64) -> Result<PAddr, Status> {
        Err(Status::NOT_SUPPORTED)
    }

    /// Takes pages out of this VMO and places them into the splice list.
    /// `pages` must be a valid, initialized and empty splice list. The length of the range
    /// is specified by the length of the splice list.
    /// The caller must guarantee that there are no active writes to the source range, and that
    /// there are no pinned pages in the source range. `offset` and `len` must be page aligned.
    fn take_pages(
        &self,
        _offset: u64,
        _len: u64,
        _pages: Pin<&mut VmPageSpliceList>,
    ) -> Result<(), Status> {
        Err(Status::NOT_SUPPORTED)
    }

    /// Supplies this VMO with pages for the range `[offset, offset + len)`. If this VMO already has
    /// pages in the target range, the `options` field will dictate what happens: if `options` is
    /// `SupplyOptions::TransferData`, the pages in the target range will be overwritten;
    /// otherwise, the corresponding pages in `pages` will be freed.
    /// `offset` and `len` must be page aligned.
    fn supply_pages(
        &self,
        _offset: u64,
        _len: u64,
        _pages: Pin<&mut VmPageSpliceList>,
        _options: SupplyOptions,
    ) -> Result<(), Status> {
        Err(Status::NOT_SUPPORTED)
    }

    /// Indicates that page requests in `[offset, offset + len)` could not be fulfilled.
    /// `error_status` specifies the error encountered. `offset` and `len` must be page aligned.
    fn fail_page_requests(
        &self,
        _offset: u64,
        _len: u64,
        _error_status: Status,
    ) -> Result<(), Status> {
        Err(Status::NOT_SUPPORTED)
    }

    /// Dirties pages in the VMO in `[offset, offset + len)`.
    fn dirty_pages(&self, _offset: u64, _len: u64) -> Result<(), Status> {
        Err(Status::NOT_SUPPORTED)
    }

    /// Enumerates dirty ranges in `[offset, offset + len)` in ascending order.
    ///
    /// `dyn`-compatible form of [`VmObjectInterfaceExt::enumerate_dirty_ranges`], which documents
    /// the callback contract.
    fn enumerate_dirty_ranges_raw(
        &self,
        _offset: u64,
        _len: u64,
        _dirty_range_fn: &mut dyn FnMut(u64, u64, bool) -> Result<(), Status>,
    ) -> Result<(), Status> {
        Err(Status::NOT_SUPPORTED)
    }

    /// Query pager relevant VMO stats, e.g. whether the VMO has been modified. If `reset` is set
    /// to true, the queried stats are reset as well, potentially affecting the queried state
    /// returned by future calls to this function.
    fn query_pager_vmo_stats(&self, _reset: bool) -> Result<zx_pager_vmo_stats_t, Status> {
        Err(Status::NOT_SUPPORTED)
    }

    /// Indicates start of writeback for the range `[offset, offset + len)`. Any `Dirty` pages in
    /// the range are transitioned to `AwaitingClean`, in preparation for transition to `Clean`
    /// when the writeback is done (See `VmCowPages::DirtyState` for details of these states).
    /// `offset` and `len` must be page aligned. `is_zero_range` specifies whether the caller
    /// intends to write back the specified range as zeros.
    fn writeback_begin(&self, _offset: u64, _len: u64, _is_zero_range: bool) -> Result<(), Status> {
        Err(Status::NOT_SUPPORTED)
    }

    /// Indicates end of writeback for the range `[offset, offset + len)`. Any `AwaitingClean`
    /// pages in the range are transitioned to `Clean` (See `VmCowPages::DirtyState` for details of
    /// these states). `offset` and `len` must be page aligned.
    fn writeback_end(&self, _offset: u64, _len: u64) -> Result<(), Status> {
        Err(Status::NOT_SUPPORTED)
    }

    /// Hints how the specified range is intended to be used, so that the hint can be taken into
    /// consideration when reclaiming pages under memory pressure (if applicable).
    /// May block on user pager requests and must be called without locks held.
    fn hint_range(&self, _offset: u64, _len: u64, _hint: EvictionHint) -> Result<(), Status> {
        // Hinting trivially succeeds for unsupported VMO types.
        Ok(())
    }

    /// Performs any page commits necessary for a VMO with high memory priority over the given
    /// range. This method is always safe to call as it will internally check the memory priority
    /// status and skip if necessary, so the caller does not need to worry about races with the VMO
    /// no longer being high priority. As this may need to acquire the lock even to check the memory
    /// priority, if the caller knows they have not caused this VMO to become high priority (i.e.
    /// they have not called `change_high_priority_count_locked` with a positive value), then
    /// calling this should be skipped for performance. This method has no return value as it is
    /// entirely best effort and no part of its operation is needed for correctness.
    fn commit_high_priority_pages(&self, _offset: u64, _len: u64) {
        // This does nothing by default.
    }

    /// Provides the VMO with a user defined queryable byte aligned size. This provided size can
    /// then be referenced in other operations, but otherwise has no effect. The VMO will never
    /// read or act on this value unless instructed by user operations, and it is therefore the
    /// responsibility of the user to ensure any synchronization of the reported value with the
    /// operation being requested.
    fn set_user_stream_size(&self, ssm: Option<RefPtr<StreamSizeManager>>);

    /// Returns the parent's `user_id()` if this VMO has a parent, otherwise returns zero.
    fn parent_user_id(&self) -> u64;

    /// Returns the number of lookup steps that might be done by operations on this VMO. This would
    /// typically be the depth of a parent chain and represent how many parents might need to be
    /// traversed to find a page.
    ///
    /// What this returns is imprecise and not well defined, and so is for debug / diagnostic usage
    /// only.
    fn debug_lookup_depth(&self) -> u32 {
        0
    }

    /// Dumps diagnostic information about the VMO.
    fn dump(&self, depth: u32, verbose: bool);

    /// Performs the specified cache operation on a range of the VMO.
    fn cache_op(&self, _offset: u64, _len: u64, _op: CacheOpType) -> Result<(), Status> {
        Err(Status::NOT_SUPPORTED)
    }

    /// Sets the mapping cache policy of the VMO.
    ///
    /// Implementations validate the request and leave the policy unchanged on failure. Callers
    /// (including unsafe code) may rely on this:
    /// - `Err(Status::INVALID_ARGS)` if `cache_policy` has bits outside `ZX_CACHE_POLICY_MASK`.
    /// - `Err(Status::BAD_STATE)` if the VMO has mappings, children or a parent. Paged VMOs also
    ///   fail if they have pinned pages or references, are a reference, or are pager-backed or
    ///   discardable and `cache_policy` is not cached. Physical VMOs treat a request for their
    ///   current policy as a successful no-op.
    ///
    /// On success, `cache_policy` is used for every subsequent mapping of the VMO.
    ///
    /// # Safety
    ///
    /// The caller must ensure that mapping this VMO's memory with `cache_policy` is sound for all
    /// future mappings of this VMO, i.e. that it does not introduce conflicting memory attributes
    /// for the underlying physical memory (for example, cached mappings of device memory that must
    /// not be cached).
    unsafe fn set_mapping_cache_policy(&self, cache_policy: ArchMmuFlags) -> Result<(), Status>;

    /// Creates a copy-on-write clone VMO at the page-aligned offset and length.
    fn create_clone(
        &self,
        _resizable: Resizability,
        _snapshot_type: SnapshotType,
        _offset: u64,
        _size: u64,
        _copy_name: bool,
    ) -> Result<RefPtr<VmObject>, Status> {
        Err(Status::NOT_SUPPORTED)
    }

    /// Creates a child slice of this VMO.
    fn create_child_slice(
        &self,
        _offset: u64,
        _size: u64,
        _copy_name: bool,
    ) -> Result<RefPtr<VmObject>, Status> {
        Err(Status::NOT_SUPPORTED)
    }

    /// Creates a child reference to this VMO, returning the child and whether it is the first
    /// child.
    fn create_child_reference(
        &self,
        _resizable: Resizability,
        _offset: u64,
        _size: u64,
        _copy_name: bool,
    ) -> Result<(RefPtr<VmObject>, bool), Status> {
        Err(Status::NOT_SUPPORTED)
    }

    /// Returns the child type of the VMO.
    fn child_type(&self) -> ChildType;

    /// Returns the number of bytes allocated in the kernel heap by this VMO.
    fn heap_allocation_bytes(&self) -> usize {
        0
    }

    /// Number of times pages have been evicted over the lifetime of this VMO. Evicted counts for
    /// any decommit style event such as user pager eviction or zero page merging. One eviction
    /// event could count for multiple pages being evicted, if those pages were evicted as a group.
    fn reclamation_event_count(&self) -> u64 {
        0
    }

    /// Gets a pointer to the page structure at the specified offset.
    /// Valid flags are `fault::flag::*`.
    ///
    /// Acquires the VMO lock, so must not be called with it held.
    ///
    /// The returned page is not pinned: callers must only rely on the returned `VmPagePtr` and
    /// `PAddr` while they otherwise guarantee the page remains owned by this VMO (e.g. by having
    /// pinned the range), as the page may otherwise be decommitted, evicted or freed.
    ///
    /// `page_request` must be `Some` if any flags in `fault::flag::FAULT_MASK` are set, unless
    /// the caller knows that the VMO is not paged.
    ///
    /// Returns `Err(Status::SHOULD_WAIT)` if the caller should try again after waiting on the
    /// `MultiPageRequest`.
    ///
    /// Returns `Err(Status::NEXT)` if `page_request` supports batching and the current request
    /// can be batched. The caller should continue to make successive `get_page` requests
    /// until this returns `Err(Status::SHOULD_WAIT)`. If the caller runs out of requests, it
    /// should finalize the request with `PageSource::FinalizeRequest`.
    ///
    /// # Safety
    ///
    /// If any flags in `fault::flag::FAULT_MASK` are set in `pf_flags` and the VMO is paged, the
    /// caller must ensure `page_request` is `Some`, and that it either holds no active request or
    /// holds a request that is being batched by successive `get_page` calls as described above.
    unsafe fn get_page(
        &self,
        offset: u64,
        pf_flags: u32,
        page_request: Option<Pin<&MultiPageRequest>>,
    ) -> Result<(VmPagePtr, PAddr), Status>;

    /// Helper variant of `get_page` that will retry the operation after waiting on a `PageRequest`
    /// if required.
    ///
    /// Must not be called with any locks held.
    fn get_page_blocking(
        &self,
        _offset: u64,
        _pf_flags: u32,
    ) -> Result<(VmPagePtr, PAddr), Status> {
        Err(Status::NOT_SUPPORTED)
    }

    /// Detaches the underlying page source, if any. All future page requests will fail and any
    /// clean pages will be released. Can be called multiple times.
    fn detach_source(&self) {}

    /// If this VMO has a backing page source, and that page source has a koid, then it is
    /// returned. Otherwise returns `None`.
    fn get_page_source_koid(&self) -> Option<zx_koid_t> {
        None
    }

    /// Returns the number of physical bytes currently attributed to `[offset, offset + len)`.
    fn get_attributed_memory_in_range(&self, _offset: u64, _len: u64) -> AttributionCounts {
        AttributionCounts::zero()
    }

    /// Returns the number of physical bytes currently attributed to this VMO's parent when this VMO
    /// is a reference.
    fn get_attributed_memory_in_reference_owner(&self) -> AttributionCounts {
        AttributionCounts::zero()
    }

    /// Returns the number of physical bytes currently attributed to this VMO.
    fn get_attributed_memory(&self) -> AttributionCounts {
        AttributionCounts::zero()
    }
}

/// Generic convenience helpers layered on top of [`VmObjectInterface`].
///
/// These helpers are generic (and so not `dyn`-compatible), so they live in an extension trait
/// that is blanket-implemented for every `VmObjectInterface` implementor, including
/// `dyn VmObjectInterface`.
pub trait VmObjectInterfaceExt: VmObjectInterface {
    /// Acquires this VMO's mutex.
    #[inline]
    fn lock(
        &self,
    ) -> impl PinInit<KMutexGuard<'_, VmObjectLockClass, TrackedCriticalMutex>, Infallible> {
        self.lock_ref().lock()
    }

    /// Executes `lookup_fn` on a given range of physical addresses within the VMO. Only pages that
    /// are present and writable in this VMO will be enumerated. Any copy-on-write pages in our
    /// parent will not be enumerated. The physical addresses given to `lookup_fn` should not be
    /// retained in any way unless the range has also been pinned by the caller. Offsets provided
    /// will be in relation to the object being queried, even if pages are actually from a parent
    /// object where this is a slice.
    ///
    /// Ranges of length zero are considered invalid and will return `Err(Status::INVALID_ARGS)`.
    /// Returning `Status::NEXT` from `lookup_fn` continues enumeration, `Status::STOP` stops
    /// iteration early and returns `Ok(())`, and any other `Status` aborts early with
    /// `Err(status)`.
    fn lookup<T: Sized>(
        &self,
        offset: u64,
        len: u64,
        ctx: &mut T,
        lookup_fn: fn(u64, PAddr, &mut T) -> Status,
    ) -> Result<(), Status> {
        self.lookup_pages(offset, len, &mut |off, pa| lookup_fn(off, pa, ctx))
    }

    /// Enumerates dirty ranges in the range `[offset, offset + len)` in ascending order, updating
    /// any relevant VMO internal state required to perform the enumeration, and calls
    /// `dirty_range_fn` on each dirty range (spanning `[range_offset, range_offset + range_len)`
    /// where `range_is_zero` indicates whether the range is all zeros). `dirty_range_fn` can return
    /// `Err(Status::NEXT)` to continue with the enumeration, `Err(Status::STOP)` to terminate the
    /// enumeration successfully, and any other error code to terminate the enumeration early with
    /// that error code.
    fn enumerate_dirty_ranges<F>(
        &self,
        offset: u64,
        len: u64,
        mut dirty_range_fn: F,
    ) -> Result<(), Status>
    where
        F: FnMut(u64, u64, bool) -> Result<(), Status>,
    {
        self.enumerate_dirty_ranges_raw(offset, len, &mut dirty_range_fn)
    }

    /// Read/write operators against user space pointers only.
    ///
    /// The number of bytes successfully processed is always returned, even upon error. This allows
    /// for callers to still pass on this bytes transferred if a particular error was expected.
    ///
    /// May block on user pager requests and must be called without locks held.
    ///
    /// Bytes are guaranteed to be transferred in order from low to high offset.
    fn read_user<T>(
        &self,
        buffer: UserOutPtr<T>,
        offset: u64,
        size: usize,
        options: VmObjectReadWriteOptions,
    ) -> (Result<(), Status>, usize) {
        self.read_user_bytes(buffer.reinterpret::<u8>(), offset, size, options)
    }

    /// Read/write operators against user space pointers only.
    ///
    /// The number of bytes successfully processed is always returned, even upon error. This allows
    /// for callers to still pass on this bytes transferred if a particular error was expected.
    ///
    /// May block on user pager requests and must be called without locks held.
    ///
    /// Bytes are guaranteed to be transferred in order from low to high offset.
    fn write_user<T>(
        &self,
        buffer: UserInPtr<T>,
        offset: u64,
        size: usize,
        options: VmObjectReadWriteOptions,
    ) -> (Result<(), Status>, usize) {
        self.write_user_bytes(buffer.reinterpret::<u8>(), offset, size, options, None)
    }

    /// Read/write operators against user space pointers only.
    ///
    /// The number of bytes successfully processed is always returned, even upon error. This allows
    /// for callers to still pass on this bytes transferred if a particular error was expected.
    ///
    /// May block on user pager requests and must be called without locks held.
    ///
    /// Bytes are guaranteed to be transferred in order from low to high offset.
    ///
    /// `on_bytes_transferred` is guaranteed to be called after bytes have been successfully
    /// transferred from the user source to the VMO and will be called before the VMO lock is
    /// dropped. As a result, operations performed within the callback should not take any other
    /// locks or be long-running.
    fn write_user_with_progress<T, F>(
        &self,
        buffer: UserInPtr<T>,
        offset: u64,
        size: usize,
        options: VmObjectReadWriteOptions,
        mut on_bytes_transferred: F,
    ) -> (Result<(), Status>, usize)
    where
        F: FnMut(u64, usize),
    {
        self.write_user_bytes(
            buffer.reinterpret::<u8>(),
            offset,
            size,
            options,
            Some(&mut on_bytes_transferred),
        )
    }
}

impl<T: VmObjectInterface + ?Sized> VmObjectInterfaceExt for T {}

/// Canary magic value of a live `VmObject`.
const VMO_MAGIC: u32 = fbl::magic(b"VMO_");

/// Lock class mirroring the C++ `VmObject::ChildListLock` singleton critical mutex.
///
/// Usage of this lock happens on `VmObject` creation/deletion in situations where we are also
/// either manipulating the heap and/or `ALL_VMOS.lock`. As such this lock does not end up
/// receiving any contention, due to both being an infrequent operation and already effectively
/// serialized by the aforementioned other global locks.
///
/// This lock is expected to be acquired after the VMO lock.
///
/// The singleton `Lock<CriticalMutex>` instance itself is owned by C++ and accessed via
/// [`VmObject::child_list_lock`]; `LockdepTracked` reads the C++-initialized `LockClassId`
/// directly from that instance.
#[derive(Debug, Copy, Clone)]
pub(super) struct VmObjectChildListLockClass;

impl LockClass for VmObjectChildListLockClass {
    const ID: *mut c_void = core::ptr::null_mut();
    const FLAGS: ksync::LockFlags =
        TrackedCriticalMutex::LOCK_FLAGS | ksync::LOCK_FLAGS_SINGLETON_LOCK;
}

/// Type alias for the singleton `VmObject::ChildListLock` mutex bridged from C++.
pub(super) type VmObjectChildListMutex = KMutex<VmObjectChildListLockClass, TrackedCriticalMutex>;

// Compile-time layout assertions against C++ `Lock<CriticalMutex>` for
// `cpp_vm_object_child_list_lock`.
zr::static_assert!(size_of::<VmObjectChildListMutex>() == bindings::kVmObjectChildListLockSize);
zr::static_assert!(align_of::<VmObjectChildListMutex>() == bindings::kVmObjectChildListLockAlign);

/// Lock class for the singleton `ALL_VMOS.lock` critical mutex (registered with lockdep as
/// `"VmObject::AllVmosLock"`).
///
/// This lock is expected to be acquired before the VMO lock, `ChildListLock`, and
/// `ChildObserverLock`.
#[derive(Debug, Copy, Clone)]
struct VmObjectAllVmosLockClass;

ksync::declare_interned_string!(ALL_VMOS_LOCK_STRING_REG, "VmObject::AllVmosLock");

// SAFETY: `kernel.ld` places `KEEP(*(rust_lock_classes))` in writable `.data`;
// `LockClassRegistration` matches `RustLockClassRegistrar`'s expected layout and alignment
// (asserted in `lockdep`), with interior-mutable `state_storage` for C++ placement-new during
// `call_constructors()`, and `ALL_VMOS_LOCK_STRING_REG` is a `'static` `InternedString`.
#[unsafe(link_section = "rust_lock_classes")]
#[used]
static ALL_VMOS_LOCK_REGISTRATION: ksync::LockClassRegistration =
    ksync::LockClassRegistration::with_flags(
        ALL_VMOS_LOCK_STRING_REG,
        <VmObjectAllVmosLockClass as LockClass>::FLAGS,
    );

impl LockClass for VmObjectAllVmosLockClass {
    const ID: *mut c_void = ALL_VMOS_LOCK_REGISTRATION.get();
    const FLAGS: ksync::LockFlags =
        TrackedCriticalMutex::LOCK_FLAGS | ksync::LOCK_FLAGS_SINGLETON_LOCK;
}

/// Tag for the global list of all VMOs (`AllVmosList`).
///
/// # Invariants
///
/// Private to this module and used exclusively by the singleton `ALL_VMOS.list` (no other list may
/// use `GlobalListTag`, so `global_list_node.in_container()` under `ALL_VMOS.lock` proves
/// membership in `ALL_VMOS.list`).
struct GlobalListTag;

/// Unmanaged, shared-only pointer wrapper for entries in VMO intrusive lists
/// (`AllVmosList::list`, `VmObject::children_list`, and `VmObjectPaged::reference_list`).
///
/// Intentionally does not implement `fbl::MutPtr`, so intrusive lists cannot expose mutable
/// element accessors (`front_mut`, `iter_mut`, etc.) that would alias concurrent `&T` or
/// `RefPtr<T>` handles.
// Safety invariant: `self.0` points to a live, pinned, fully initialized heap-allocated `T`
// (either an offset-0 `VmObject` base subobject of a `VmObjectPaged` / `VmObjectPhysical`, or a
// `VmObjectPaged`) carrying full enclosing allocation provenance (exposed via
// `rust_vm_object_expose_provenance` or `allocate_exposed`), with no conflicting mutable borrows
// while the enclosing list's guarding lock (`ALL_VMOS.lock`, `VmObject::ChildListLock`, or the
// shared `VmCowPages` lock) is held.
#[repr(transparent)]
pub(super) struct UnmanagedVmoPtr<T = VmObject>(NonNull<T>);

impl UnmanagedVmoPtr<VmObject> {
    /// Wraps `vmo` in an [`UnmanagedVmoPtr`] carrying the full enclosing `VmObjectPaged` /
    /// `VmObjectPhysical` allocation provenance exposed at construction.
    #[inline]
    fn from_exposed(vmo: &VmObject) -> Self {
        Self(NonNull::<VmObject>::with_exposed_provenance(NonNull::from(vmo).addr()))
    }
}

// SAFETY: `UnmanagedVmoPtr<T>` is a transparent wrapper around `NonNull<T>` with identity
// `into_raw`/`from_raw` conversions, no lifecycle management (`IS_MANAGED = false`), and
// shared-only `get_ref`.
unsafe impl<T> fbl::PtrTraits for UnmanagedVmoPtr<T> {
    type Target = T;
    const IS_MANAGED: bool = false;
    #[inline]
    fn into_raw(self) -> *mut T {
        self.0.as_ptr()
    }
    /// Reconstructs an [`UnmanagedVmoPtr`] from a raw pointer previously returned by
    /// [`Self::into_raw`] or inserted into the list by C++.
    ///
    /// # Safety
    ///
    /// The caller must ensure `raw` is non-null and either was returned by [`Self::into_raw`] or
    /// was inserted into the enclosing intrusive list by C++ with exposed full enclosing
    /// allocation provenance upholding `UnmanagedVmoPtr`'s safety invariant.
    #[inline]
    unsafe fn from_raw(raw: *mut T) -> Self {
        // SAFETY: Per `# Safety`, `raw` is non-null and upholds `UnmanagedVmoPtr`'s safety
        // invariant.
        Self(unsafe { NonNull::new_unchecked(raw) })
    }
    #[inline]
    fn get_ref(&self) -> &T {
        // SAFETY: `UnmanagedVmoPtr`'s safety invariant (upheld by `AllVmosList::list`,
        // `VmObject::children_list`, and `VmObjectPaged::reference_list`) guarantees `self.0`
        // points to a live, initialized `T` with no conflicting mutable borrows while the
        // enclosing list's guarding lock is held.
        unsafe { self.0.as_ref() }
    }
}

/// Singleton container holding the global list of all VMOs and its guarding lock.
///
/// # Invariants
///
/// Only ever instantiated once in the singleton `ALL_VMOS` static; no other `AllVmosList` or
/// `KMutex<VmObjectAllVmosLockClass, _>` instance may be created.
#[ksync::guarded]
struct AllVmosList {
    #[mutex(VmObjectAllVmosLockClass)]
    lock: KMutex<TrackedCriticalMutex>,

    /// All live VMOs in creation order (oldest to newest).
    // Safety invariant: Every entry points to the offset-0 `VmObject` base subobject of a live,
    // pinned, fully initialized heap-allocated `VmObjectPaged` (C++ heap) or `VmObjectPhysical`
    // (Rust heap) carrying full enclosing allocation provenance (exposed via
    // `rust_vm_object_expose_provenance` or `allocate_exposed`), and is removed from this list
    // before any of its fields or storage are destroyed. `UnmanagedVmoPtr` does not implement
    // `fbl::MutPtr`, so no mutable element references are ever handed out.
    #[pin]
    #[guarded_by(lock)]
    list: DoublyLinkedList<UnmanagedVmoPtr, GlobalListTag>,
}

// Compile-time check that every non-list field of `AllVmosList` is `Sync`.
const _: fn(&AllVmosList) = |a| {
    fn assert_sync<T: Sync>(_: &T) {}
    let AllVmosList { lock, list: _ } = a;
    assert_sync(lock);
};

// SAFETY: `AllVmosList` is private to this module and only constructed once in `ALL_VMOS`. Its
// `lock` field is `Sync` (asserted above), and all accesses to `list` (and to each linked
// `VmObject`'s `global_list_node`) are serialized by acquiring `lock`. Every `UnmanagedVmoPtr`
// stored in `list` points to a live, pinned `VmObject` whose live-mutated fields, along with those
// of its enclosing concrete subtype (`VmObjectPaged` / `VmObjectPhysical`), are internally
// synchronized through locks or atomics.
unsafe impl Sync for AllVmosList {}

/// Singleton list of all VMOs in the system.
///
/// # Invariants
///
/// Initialized at `LK_INIT_LEVEL_EARLIEST` by `vm_all_vmos_list_init`, before SMP bringup or any
/// `VmObject` creation or enumeration.
static ALL_VMOS: LazyInit<AllVmosList, NoCheck> = LazyInit::uninit();

impl AllVmosList {
    /// Returns a shared reference to the initialized global VMO list singleton.
    ///
    /// # Safety
    ///
    /// `ALL_VMOS` must have been initialized (i.e. this call runs after `LK_INIT_LEVEL_EARLIEST`
    /// completes).
    #[inline]
    unsafe fn get() -> &'static Self {
        // SAFETY: Per `# Safety`, `ALL_VMOS` has already been initialized at
        // `LK_INIT_LEVEL_EARLIEST` by `vm_all_vmos_list_init`.
        unsafe { ALL_VMOS.get_unchecked() }
    }
}

const _: () = {
    fn initialize_all_vmos_list(_level: init::LkInitLevel) {
        let init = pin_init!(AllVmosList {
            lock <- KMutex::init(),
            list <- KCell::pin_init(DoublyLinkedList::new()),
        });
        // SAFETY: `vm_all_vmos_list_init` is unreachable outside this anonymous const block and
        // runs once on the boot CPU with interrupts disabled at `LK_INIT_LEVEL_EARLIEST` (after
        // `call_constructors()` registers `rust_lock_classes` and before SMP bringup or any
        // `VmObject` creation or enumeration), so initialization is strictly serialized against
        // all other accesses.
        let Ok(()) = unsafe { Pin::static_ref(&ALL_VMOS).init_pin(init) };
    }

    init::lk_init_hook!(
        vm_all_vmos_list_init,
        initialize_all_vmos_list,
        init::LK_INIT_LEVEL_EARLIEST
    );
};

/// Lock class for the singleton `VmObject::ChildObserverLock` mutex.
///
/// Usage of this lock happens on `VmObject` creation/deletion in situations where we are also
/// either manipulating the heap and/or `ALL_VMOS.lock`. As such this lock does not end up
/// receiving any contention, due to both being an infrequent operation and already effectively
/// serialized by the aforementioned other global locks.
///
/// This lock is expected to be acquired before the VMO lock.
#[derive(Debug, Copy, Clone)]
struct VmObjectChildObserverLockClass;

ksync::declare_interned_string!(CHILD_OBSERVER_LOCK_STRING_REG, "VmObject::ChildObserverLock");

// SAFETY: `kernel.ld` places `KEEP(*(rust_lock_classes))` in writable `.data`;
// `LockClassRegistration` matches `RustLockClassRegistrar`'s expected layout and alignment
// (asserted in `lockdep`), with interior-mutable `state_storage` for C++ placement-new during
// `call_constructors()`, and `CHILD_OBSERVER_LOCK_STRING_REG` is a `'static` `InternedString`.
#[unsafe(link_section = "rust_lock_classes")]
#[used]
static CHILD_OBSERVER_LOCK_REGISTRATION: ksync::LockClassRegistration =
    ksync::LockClassRegistration::with_flags(
        CHILD_OBSERVER_LOCK_STRING_REG,
        <VmObjectChildObserverLockClass as LockClass>::FLAGS,
    );

impl LockClass for VmObjectChildObserverLockClass {
    const ID: *mut c_void = CHILD_OBSERVER_LOCK_REGISTRATION.get();
    const FLAGS: ksync::LockFlags = TrackedMutex::LOCK_FLAGS | ksync::LOCK_FLAGS_SINGLETON_LOCK;
}

/// Singleton mutex guarding `VmObject::child_observer`.
///
/// # Invariants
///
/// Initialized at `LK_INIT_LEVEL_EARLIEST` by `vm_child_observer_lock_init`, before SMP bringup or
/// any `VmObject` creation or child-observer access.
static CHILD_OBSERVER_LOCK: LazyInit<
    KMutex<VmObjectChildObserverLockClass, TrackedMutex>,
    NoCheck,
> = LazyInit::uninit();

const _: () = {
    fn initialize_child_observer_lock(_level: init::LkInitLevel) {
        // SAFETY: `vm_child_observer_lock_init` is unreachable outside this anonymous const block
        // and runs once on the boot CPU with interrupts disabled at `LK_INIT_LEVEL_EARLIEST`
        // (after `call_constructors()` registers `rust_lock_classes` and before SMP bringup or any
        // `VmObject` creation or child-observer access), so initialization is strictly serialized
        // against all other accesses.
        let Ok(()) = unsafe { Pin::static_ref(&CHILD_OBSERVER_LOCK).init_pin(KMutex::init()) };
    }

    init::lk_init_hook!(
        vm_child_observer_lock_init,
        initialize_child_observer_lock,
        init::LK_INIT_LEVEL_EARLIEST
    );
};

/// Tag for a parent VMO's intrusive child list (`VmObject::children_list`), binary-compatible with
/// C++ `fbl::TaggedDoublyLinkedList<VmObject*, internal::ChildListTag>`.
// Safety invariant: Private to this module; each `VmObject::child_list_node` is linked in at most
// one parent `VmObject`'s `children_list` under `VmObject::ChildListLock`.
struct ChildListTag;

/// Opaque byte storage with the exact size and alignment of C++ `VmObjectMappingTreeCursor`
/// (`VmObject::MappingTree::const_iterator`).
///
/// Using `MaybeUninit<u8>` preserves any internal C++ padding bytes and guarantees exact layout
/// parity independently of bindgen's handling of dependent template member aliases.
#[repr(C, align(8))]
#[derive(Copy, Clone)]
struct MappingTreeCursorStorage([MaybeUninit<u8>; bindings::kVmObjectMappingTreeCursorSize]);

zr::static_assert!(
    size_of::<MappingTreeCursorStorage>() == bindings::kVmObjectMappingTreeCursorSize
);
zr::static_assert!(
    align_of::<MappingTreeCursorStorage>() == bindings::kVmObjectMappingTreeCursorAlign
);

impl MappingTreeCursorStorage {
    #[inline]
    fn as_ffi_ptr(&self) -> *const bindings::VmObjectMappingTreeCursor {
        core::ptr::from_ref(self).cast()
    }

    #[inline]
    fn as_ffi_mut_ptr(&mut self) -> *mut bindings::VmObjectMappingTreeCursor {
        core::ptr::from_mut(self).cast()
    }
}

/// Non-owning cursor into a [`MappingTree`], mirroring `VmObject::MappingTree::const_iterator`.
///
/// Copyable and trivially destructible (statically asserted in `vm_object_ffi.cc`).
#[repr(transparent)]
#[derive(Copy, Clone)]
struct MappingTreeCursor<'a> {
    raw: MappingTreeCursorStorage,
    _tree: PhantomData<&'a MappingTree>,
}

impl<'a> MappingTreeCursor<'a> {
    /// Returns true if this cursor points to a valid entry in its [`MappingTree`].
    #[inline]
    fn is_valid(&self) -> bool {
        // SAFETY: `self.raw` holds a valid `VmObjectMappingTreeCursor` initialized by a
        // `cpp_vm_object_mapping_tree_*` helper and its owning tree is immutably borrowed for `'a`.
        unsafe { bindings::cpp_vm_object_mapping_tree_cursor_is_valid(self.raw.as_ffi_ptr()) }
    }

    /// Returns a reference to the [`VmMapping`] at this cursor without checking `is_valid()`.
    ///
    /// # Safety
    ///
    /// `self.is_valid()` must be true.
    #[inline]
    unsafe fn get_unchecked(&self) -> &'a VmMapping {
        debug_assert!(self.is_valid());
        // SAFETY: Per `# Safety`, `self.raw` points to a valid entry in its live, unmodified
        // `MappingTree`.
        let ptr = unsafe { bindings::cpp_vm_object_mapping_tree_cursor_get(self.raw.as_ffi_ptr()) }
            .cast::<VmMapping>();
        // SAFETY: `MappingTree`'s safety invariant guarantees every entry pointer is non-null,
        // aligned for `VmMapping`, and points to a live, pinned, initialized `VmMapping` valid for
        // `'a` with no conflicting mutable borrows.
        unsafe { ptr.as_ref_unchecked() }
    }

    /// Returns the [`VmMapping`] at this cursor, or `None` if the cursor is past the end.
    #[inline]
    fn get(&self) -> Option<&'a VmMapping> {
        if self.is_valid() {
            // SAFETY: `self.is_valid()` was just checked.
            Some(unsafe { self.get_unchecked() })
        } else {
            None
        }
    }

    /// Advances this cursor to the next entry in the tree.
    #[inline]
    fn next(&mut self) {
        // SAFETY: `self.raw` is a valid cursor into a live, unmodified `MappingTree`.
        unsafe {
            bindings::cpp_vm_object_mapping_tree_cursor_next(self.raw.as_ffi_mut_ptr());
        }
    }
}

impl PartialEq for MappingTreeCursor<'_> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        // SAFETY: Both `self.raw` and `other.raw` are valid cursors into live `MappingTree`s.
        unsafe {
            bindings::cpp_vm_object_mapping_tree_cursor_eq(
                self.raw.as_ffi_ptr(),
                other.raw.as_ffi_ptr(),
            )
        }
    }
}

impl Eq for MappingTreeCursor<'_> {}

/// Forward iterator over all [`VmMapping`] entries in a [`MappingTree`].
struct MappingTreeIter<'a> {
    cursor: MappingTreeCursor<'a>,
}

impl<'a> Iterator for MappingTreeIter<'a> {
    type Item = &'a VmMapping;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        let mapping = self.cursor.get()?;
        self.cursor.next();
        Some(mapping)
    }
}

// SAFETY: The declaration matches `cpp_vm_object_mapping_tree_walk` in `vm_object_ffi.h`,
// using references (which have pointer ABI) to `VmMappingObserverState` and to
// `MappingTreeCursor` (which is `#[repr(transparent)]` over `MappingTreeCursorStorage`,
// statically asserted to match `VmObjectMappingTreeCursor`'s size and alignment), and non-null
// function pointers for `subtree` and `leaf`.
unsafe extern "C" {
    fn cpp_vm_object_mapping_tree_walk<'a>(
        tree: *const bindings::VmObjectMappingTree,
        subtree: unsafe extern "C" fn(
            &bindings::VmMappingObserverState,
            *mut c_void,
        ) -> zx_status_t,
        leaf: unsafe extern "C" fn(
            &bindings::VmMappingObserverState,
            &MappingTreeCursor<'a>,
            &MappingTreeCursor<'a>,
            *mut c_void,
        ) -> zx_status_t,
        ctx: *mut c_void,
    ) -> zx_status_t;
}

/// Rust wrapper around the C++ `VmObject::MappingTree` (`btree::BTree`) embedded in [`VmObject`].
///
/// Constructed and destroyed by C++ `VmObject::VmObject` / `VmObject::~VmObject` for
/// `VmObjectPaged`, and by [`MappingTree::new`] / `PinnedDrop` for Rust-allocated
/// `VmObjectPhysical`.
// Safety invariant: Every entry stored in `raw` is a non-null, aligned pointer to a live, pinned,
// initialized `VmMapping` whose `object_offset` does not change while linked, and which is erased
// via `remove_mapping_locked` before being destroyed.
#[pin_data(PinnedDrop)]
#[repr(transparent)]
struct MappingTree {
    #[pin]
    raw: zr::Opaque<bindings::VmObjectMappingTree>,
}

#[pinned_drop]
impl PinnedDrop for MappingTree {
    fn drop(self: Pin<&mut Self>) {
        // SAFETY: `self.raw.get()` is non-null, properly aligned for `VmObjectMappingTree`, points
        // to an initialized `VmObjectMappingTree` exclusively owned for teardown (via
        // `Pin<&mut Self>`), and `cpp_vm_object_mapping_tree_destroy` runs `ktl::destroy_at` in
        // place without moving it or dereferencing any stored `VmMapping*` (the tree is empty at
        // drop).
        unsafe {
            bindings::cpp_vm_object_mapping_tree_destroy(self.raw.get());
        }
    }
}

impl MappingTree {
    /// Initializes an empty [`MappingTree`] in place.
    #[inline]
    fn new() -> impl PinInit<Self> {
        // SAFETY: `MappingTree` is `#[repr(transparent)]` over
        // `zr::Opaque<bindings::VmObjectMappingTree>`, `ffi::Uninitialized<VmObjectMappingTree>`
        // matches `VmObjectMappingTree`'s size and alignment (asserted in `vm_object_ffi.cc`), and
        // `cpp_vm_object_mapping_tree_construct` infallibly default-initializes an empty tree in
        // place without moving it.
        pin_init_ffi!(bindings::cpp_vm_object_mapping_tree_construct)
    }

    /// Returns `true` if the mapping tree has no entries.
    #[inline]
    fn is_empty(&self) -> bool {
        !self.begin().is_valid()
    }

    /// Inserts `mapping` into the tree. Returns `false` if node allocation fails (OOM).
    ///
    /// # Safety
    ///
    /// - `mapping` must not already be present in `self` (the C++ `btree::BTree` requires unique
    ///   `(object_offset, mapping)` keys).
    /// - `mapping` must remain pinned and live at its current address (with an unchanged
    ///   `object_offset`) until erased from this tree if this call returns `true`.
    #[inline]
    unsafe fn insert(self: Pin<&mut Self>, mapping: &VmMapping) -> bool {
        // SAFETY: `self.raw.get()` is a valid `VmObjectMappingTree` exclusively borrowed via
        // `Pin<&mut Self>`, and the caller guarantees `mapping` is not already in `self` and
        // remains pinned and live with stable `object_offset` until removed. `MappingTree` and
        // `VmMappingObserver` only ever read `mapping`'s immutable `object_offset` and `size`
        // fields (and `MappingTreeCursor::get` only hands back `&VmMapping`), never mutating
        // through the stored pointer, so `from_ref(mapping).cast_mut()` preserves valid provenance
        // for all tree accesses.
        unsafe {
            bindings::cpp_vm_object_mapping_tree_insert(
                self.raw.get(),
                mapping.object_offset(),
                core::ptr::from_ref(mapping).cast_mut().cast(),
            )
        }
    }

    /// Looks up `mapping` by `(mapping.object_offset(), mapping)` and erases it if present.
    /// Returns `true` if `mapping` was found and erased, or `false` otherwise.
    #[inline]
    fn erase(self: Pin<&mut Self>, mapping: &VmMapping) -> bool {
        // SAFETY: `self.raw.get()` is a valid `VmObjectMappingTree` exclusively borrowed via
        // `Pin<&mut Self>`, and `mapping` is passed as `const VmMapping*` used only as an address
        // tiebreaker for key comparison without being dereferenced.
        unsafe {
            bindings::cpp_vm_object_mapping_tree_erase(
                self.raw.get(),
                mapping.object_offset(),
                core::ptr::from_ref(mapping).cast(),
            )
        }
    }

    /// Returns a cursor to the first mapping in the tree (or an invalid cursor if empty).
    #[inline]
    fn begin(&self) -> MappingTreeCursor<'_> {
        let mut cursor = MaybeUninit::<MappingTreeCursorStorage>::uninit();
        // SAFETY: `self.raw.get()` is a valid `VmObjectMappingTree` and `cursor` points to valid
        // writable storage for `ffi::Uninitialized<VmObjectMappingTreeCursor>`.
        unsafe {
            bindings::cpp_vm_object_mapping_tree_begin(self.raw.get(), cursor.as_mut_ptr().cast());
        }
        // SAFETY: `cpp_vm_object_mapping_tree_begin` initialized `cursor`.
        let raw = unsafe { cursor.assume_init() };
        MappingTreeCursor { raw, _tree: PhantomData }
    }

    /// Returns a forward iterator over all mappings in the tree.
    #[inline]
    fn iter(&self) -> MappingTreeIter<'_> {
        MappingTreeIter { cursor: self.begin() }
    }

    /// Walks the augmented mapping tree, invoking `subtree` on internal nodes and `leaf` on leaf
    /// nodes (with inclusive `[first, last]` cursors).
    ///
    /// # Safety-usable invariant
    ///
    /// Every `leaf` invocation receives a non-empty inclusive cursor range `[first, last]` into
    /// `self` such that `first` and every cursor produced by advancing `first` up to and including
    /// `last` is valid (`is_valid() == true`), and advancing past `last` produces the cursor
    /// immediately following `last` (valid or end), terminating `while first != last_plus_one`.
    #[inline]
    fn walk<'a, Subtree, Leaf>(&'a self, subtree: Subtree, leaf: Leaf) -> Result<(), Status>
    where
        Subtree: FnMut(&bindings::VmMappingObserverState) -> Result<(), Status>,
        Leaf: FnMut(
            &bindings::VmMappingObserverState,
            MappingTreeCursor<'a>,
            MappingTreeCursor<'a>,
        ) -> Result<(), Status>,
    {
        struct WalkCtx<'a, S, L> {
            subtree: S,
            leaf: L,
            _marker: PhantomData<&'a ()>,
        }

        /// # Safety
        ///
        /// `ctx` must be the pointer passed to `cpp_vm_object_mapping_tree_walk`, pointing to a
        /// live `WalkCtx<'a, Subtree, Leaf>` with no overlapping borrows.
        #[inline(always)]
        unsafe extern "C" fn call_subtree<'a, S, L>(
            state: &bindings::VmMappingObserverState,
            ctx: *mut c_void,
        ) -> zx_status_t
        where
            S: FnMut(&bindings::VmMappingObserverState) -> Result<(), Status>,
            L: FnMut(
                &bindings::VmMappingObserverState,
                MappingTreeCursor<'a>,
                MappingTreeCursor<'a>,
            ) -> Result<(), Status>,
        {
            // SAFETY: Per `# Safety`, `ctx` points to the live `WalkCtx` for this synchronous walk
            // and is exclusively accessed inside this callback.
            let ctx = unsafe { &mut *ctx.cast::<WalkCtx<'a, S, L>>() };
            Status::result_into_raw((ctx.subtree)(state))
        }

        /// # Safety
        ///
        /// - `ctx` must be the pointer passed to `cpp_vm_object_mapping_tree_walk`, pointing to a
        ///   live `WalkCtx<'a, S, L>` with no overlapping borrows.
        /// - `first` and `last` must be valid cursors into the walked `MappingTree` (which remains
        ///   borrowed and unmodified for `'a`) delimiting a non-empty inclusive leaf entry range
        ///   `[first, last]` in which every cursor is valid (`is_valid() == true`).
        #[inline(always)]
        unsafe extern "C" fn call_leaf<'a, S, L>(
            state: &bindings::VmMappingObserverState,
            first: &MappingTreeCursor<'a>,
            last: &MappingTreeCursor<'a>,
            ctx: *mut c_void,
        ) -> zx_status_t
        where
            S: FnMut(&bindings::VmMappingObserverState) -> Result<(), Status>,
            L: FnMut(
                &bindings::VmMappingObserverState,
                MappingTreeCursor<'a>,
                MappingTreeCursor<'a>,
            ) -> Result<(), Status>,
        {
            // SAFETY: Per `# Safety`, `ctx` points to the live `WalkCtx` for this synchronous walk
            // and is exclusively accessed inside this callback, and `first`/`last` delimit a
            // non-empty valid inclusive leaf cursor range into the walked tree.
            let ctx = unsafe { &mut *ctx.cast::<WalkCtx<'a, S, L>>() };
            Status::result_into_raw((ctx.leaf)(state, *first, *last))
        }

        let mut ctx = WalkCtx { subtree, leaf, _marker: PhantomData };
        // SAFETY: `self.raw.get()` is a live, unmodified `VmObjectMappingTree` for `'a`.
        // `cpp_vm_object_mapping_tree_walk` invokes `call_subtree` and `call_leaf` synchronously
        // with valid observer state references, non-empty valid inclusive `[first, last]` leaf
        // cursors into `self` (from `btree::BTree::walk`), and `ctx` unchanged, while `ctx` is
        // exclusively borrowed for the duration of the walk.
        Status::ok(unsafe {
            cpp_vm_object_mapping_tree_walk(
                self.raw.get(),
                call_subtree::<Subtree, Leaf>,
                call_leaf::<Subtree, Leaf>,
                core::ptr::from_mut(&mut ctx).cast(),
            )
        })
    }
}

/// The base vm object state embedded at offset 0 by concrete VM object subtypes (`VmObjectPaged`
/// via C++ private inheritance and `VmObjectPhysical` via a Rust field).
///
/// Can be created without mapping and used as a container of data, or mappable
/// into an address space via `VmAddressRegion::create_vm_mapping`.
///
/// Same layout as the C++ `VmObject` (asserted against `bindings::VmObject` and `VmObjectLayout`
/// below). `VmObjectPaged` instances are allocated and destroyed by C++, which delegates
/// `deferred_deleter` and `global_list_node` initialization and destruction to Rust via FFI while
/// managing the remaining base fields in C++; `VmObjectPhysical` instances are allocated and
/// destroyed entirely in Rust via [`VmObject::init`] and `PinnedDrop`. Every field mutated while
/// the object is live uses interior mutability (`KCell`, intrusive list nodes' internal
/// `UnsafeCell`s, or atomics). `canary`, `options`, and struct padding are immutable while live;
/// `VmObject::recycle` and `VmObject::into_raw` recover exposed allocation provenance after all
/// `&VmObject` borrows end so concrete-subtype teardown (`VmObjectPaged::recycle` /
/// `VmObjectPhysical::recycle`, including `Canary` zeroing and deallocation) cannot conflict with
/// narrowed `&VmObject`-derived references.
///
/// None of the locks guarding `VmObject` state are stored in it: the VMO lock is owned by the
/// enclosing subtype (see `VmObjectInterface::lock_ref`) and the rest are singletons. Each guarded
/// field is therefore wrapped in a `KCell<_, LockClass>` (or, for `child_list_node`,
/// `deferred_deleter`, and `global_list_node`, private intrusive list nodes accessed only under
/// `VmObjectChildListLockClass`, `DeferredDeleteLockClass`, and `VmObjectAllVmosLockClass`,
/// respectively) so that the Rust type system mirrors the C++ `TA_GUARDED` annotations while
/// keeping `VmObject` FFI-safe.
///
/// # Invariants
///
/// Every `VmObject` is the offset-0 private non-virtual base subobject of a live,
/// C++-heap-allocated `VmObjectPaged` if `is_paged()`, and the offset-0 embedded base subobject of
/// a live, Rust-heap-allocated `VmObjectPhysical` otherwise. `options` is immutable, so this holds
/// for the whole lifetime of the object. C++ enforces this by making `VmObject::VmObject` and
/// `VmObject::~VmObject` private (only `VmObjectPaged` is a friend in C++), and in Rust
/// [`VmObject::init`] is `pub(super) unsafe` (called only by `VmObjectPhysical`) while
/// `<VmObject as Recyclable>::allocate` fails, so every `&VmObject` points into such an object.
///
/// `VmObjectPaged::VmObjectPaged` exposes its full enclosing allocation provenance via
/// `rust_vm_object_expose_provenance`, and `VmObjectPhysical` exposes its full enclosing
/// allocation provenance via `allocate_exposed`, before the object is published. Every field of
/// `VmObject` mutated while live resides inside `UnsafeCell` (`KCell`, `SinglyLinkedListNode`,
/// `DoublyLinkedListNode`, or atomics), while `canary`, `options`, and struct padding bytes are
/// immutable for the lifetime of the object, so recovering full enclosing allocation provenance
/// via `core::ptr::with_exposed_provenance` does not conflict with active shared references.
// LINT.IfChange(VmObjectLayout)
#[derive(DoublyLinkedListContainable)]
#[pin_data(PinnedDrop)]
#[repr(C)]
pub struct VmObject {
    /// Node for the parent's `children_list` (`fbl::ContainableBaseClasses<>`), guarded by
    /// `VmObject::ChildListLock`.
    // Safety invariant: All reads and writes to `child_list_node` (including `in_container()`)
    // must occur while holding `VmObject::ChildListLock`, except initialization
    // (`VmObject::VmObject` / `VmObject::init`) and destruction (`VmObject::~VmObject` / `VmObject`
    // drop) when exclusively owned and unlinked.
    #[pin]
    #[dll_node(tag = ChildListTag)]
    child_list_node: DoublyLinkedListNode<VmObject>,
    /// The `fbl::RefCountedUpgradeable<VmObject>` base.
    ref_count: fbl::RefCounted,
    /// Structure guard (`"VMO_"` while live, zeroed on destruction by `Canary`'s destructor).
    canary: fbl::Canary<VMO_MAGIC>,
    /// Immutable after construction. `VmObject` only defines `PAGED`; the embedding subtype
    /// extends it (see `VmObjectPaged::RESIZABLE` etc.).
    options: u32,
    /// `arch_mmu_flags_t` cache policy to use for mappings.
    // Safety invariant: only ever contains bits within `ZX_CACHE_POLICY_MASK`, and any stored
    // policy is authorized for this VMO's backing memory (either the default unmapped policy set
    // at construction or a policy validated via `set_mapping_cache_policy`).
    cache_policy: KCell<ArchMmuFlags, VmObjectLockClass>,
    /// `btree::BTree` of every mapping.
    #[pin]
    mapping_list: KCell<MappingTree, VmObjectLockClass>,
    /// `fbl::TaggedDoublyLinkedList` of every child.
    // Safety invariant: Every entry points to the offset-0 `VmObject` base subobject of a live,
    // pinned, fully initialized heap-allocated `VmObjectPaged` (C++ heap) or `VmObjectPhysical`
    // (Rust heap) of the same concrete subtype as `self`, carrying full enclosing allocation
    // provenance (exposed via `rust_vm_object_expose_provenance` or `allocate_exposed`), and is
    // removed from this list before either the child or `self` is destroyed. `UnmanagedVmoPtr`
    // does not implement `fbl::MutPtr`, so no mutable element references are ever handed out.
    #[pin]
    children_list:
        KCell<DoublyLinkedList<UnmanagedVmoPtr, ChildListTag>, VmObjectChildListLockClass>,
    /// Semi-const user ID (see `set_user_id`): set once, before the VMO becomes publicly visible,
    /// by the dispatcher layer. While the dispatcher setting the ID and querying it is trivially
    /// synchronized by the dispatcher, other parts of the VMO code (mostly debug related) may
    /// racily inspect this ID before it gets set, so a relaxed atomic is used to avoid undefined
    /// behavior.
    user_id: RelaxedAtomicU64,
    /// Number of entries in `mapping_list`.
    mapping_list_len: KCell<u32, VmObjectLockClass>,
    /// Number of entries in `children_list`.
    children_list_len: KCell<u32, VmObjectChildListLockClass>,
    /// The user-friendly VMO name (null-terminated, zero-padded). For debug purposes only; there
    /// is no mechanism to get access to a VMO via this name.
    // Safety invariant: Always NUL-terminated and zero-padded (`name[ZX_MAX_NAME_LEN - 1] == 0`,
    // and every byte after the first `0` is `0`).
    name: KCell<[u8; ZX_MAX_NAME_LEN], VmObjectLockClass>,
    /// This member, if not null, is used to signal the user-facing dispatcher.
    // Safety invariant: Either null or a valid pointer to a live `VmObjectChildObserver` safe for
    // `OnZeroChild()` invocations while `CHILD_OBSERVER_LOCK` is held until cleared via
    // `set_child_observer(null_mut())` or until `self` is destroyed.
    child_observer: KCell<*mut VmObjectChildObserver, VmObjectChildObserverLockClass>,
    /// Deferred deletion state, guarded internally by `DeferredDeleteLockClass`.
    #[pin]
    deferred_deleter: VmDeferredDeleter,
    /// Node for the global VMO list (`AllVmosList`), guarded by `VmObjectAllVmosLockClass`.
    // Safety invariant: All reads and writes to `global_list_node` (including `in_container()`)
    // must occur while holding `VmObjectAllVmosLockClass`, except initialization
    // (`rust_vm_object_global_list_node_init` / `VmObject::init`) and destruction
    // (`rust_vm_object_global_list_node_destroy` / `VmObject` drop) when exclusively owned and
    // unlinked.
    #[pin]
    #[dll_node(tag = GlobalListTag)]
    global_list_node: DoublyLinkedListNode<VmObject>,
}
// LINT.ThenChange(
//   //zircon/kernel/vm/include/vm/vm_object.h:VmObjectLayout,
//   //zircon/kernel/vm/include/vm/vm_object_layout.h:VmObjectLayout,
// )

/// Compile-time helper returning the size of a struct field's exact declared type.
pub(super) const fn field_size<S, T>(_: fn(&S) -> &T) -> usize {
    size_of::<T>()
}

/// Compile-time helper returning the alignment of a struct field's exact declared type.
pub(super) const fn field_align<S, T>(_: fn(&S) -> &T) -> usize {
    align_of::<T>()
}

// Compile-time layout assertions against the C++ VmObject type via bindgen of
// <vm/vm_object_layout.h>.
zr::static_assert!(size_of::<VmObject>() == size_of::<bindings::VmObject>());
zr::static_assert!(align_of::<VmObject>() == align_of::<bindings::VmObject>());
zr::static_assert!(size_of::<VmObject>() == bindings::VmObjectLayout_kSize);
zr::static_assert!(align_of::<VmObject>() == bindings::VmObjectLayout_kAlign);
zr::static_assert!(offset_of!(VmObject, child_list_node) == 0);
zr::static_assert!(
    field_size(|v: &VmObject| &v.child_list_node) == bindings::VmObjectLayout_kChildListNodeSize
);
zr::static_assert!(
    field_align(|v: &VmObject| &v.child_list_node) == bindings::VmObjectLayout_kChildListNodeAlign
);
zr::static_assert!(
    offset_of!(VmObject, ref_count) == bindings::VmObjectLayout_kContainableBasesSize
);
zr::static_assert!(
    field_size(|v: &VmObject| &v.ref_count) == bindings::VmObjectLayout_kRefCountedSize
);
zr::static_assert!(
    field_align(|v: &VmObject| &v.ref_count) == bindings::VmObjectLayout_kRefCountedAlign
);
zr::static_assert!(offset_of!(VmObject, canary) == bindings::VmObjectLayout_kCanaryOffset);
zr::static_assert!(field_size(|v: &VmObject| &v.canary) == bindings::VmObjectLayout_kCanarySize);
zr::static_assert!(field_align(|v: &VmObject| &v.canary) == bindings::VmObjectLayout_kCanaryAlign);
zr::static_assert!(offset_of!(VmObject, options) == bindings::VmObjectLayout_kOptionsOffset);
zr::static_assert!(field_size(|v: &VmObject| &v.options) == bindings::VmObjectLayout_kOptionsSize);
zr::static_assert!(
    field_align(|v: &VmObject| &v.options) == bindings::VmObjectLayout_kOptionsAlign
);
zr::static_assert!(
    offset_of!(VmObject, cache_policy) == bindings::VmObjectLayout_kCachePolicyOffset
);
zr::static_assert!(
    field_size(|v: &VmObject| &v.cache_policy) == bindings::VmObjectLayout_kCachePolicySize
);
zr::static_assert!(
    field_align(|v: &VmObject| &v.cache_policy) == bindings::VmObjectLayout_kCachePolicyAlign
);
zr::static_assert!(
    offset_of!(VmObject, mapping_list) == bindings::VmObjectLayout_kMappingListOffset
);
zr::static_assert!(
    field_size(|v: &VmObject| &v.mapping_list) == bindings::VmObjectLayout_kMappingListSize
);
zr::static_assert!(
    field_align(|v: &VmObject| &v.mapping_list) == bindings::VmObjectLayout_kMappingListAlign
);
zr::static_assert!(
    offset_of!(VmObject, children_list) == bindings::VmObjectLayout_kChildrenListOffset
);
zr::static_assert!(
    field_size(|v: &VmObject| &v.children_list) == bindings::VmObjectLayout_kChildrenListSize
);
zr::static_assert!(
    field_align(|v: &VmObject| &v.children_list) == bindings::VmObjectLayout_kChildrenListAlign
);
zr::static_assert!(offset_of!(VmObject, user_id) == bindings::VmObjectLayout_kUserIdOffset);
zr::static_assert!(field_size(|v: &VmObject| &v.user_id) == bindings::VmObjectLayout_kUserIdSize);
zr::static_assert!(field_align(|v: &VmObject| &v.user_id) == bindings::VmObjectLayout_kUserIdAlign);
zr::static_assert!(
    offset_of!(VmObject, mapping_list_len) == bindings::VmObjectLayout_kMappingListLenOffset
);
zr::static_assert!(
    field_size(|v: &VmObject| &v.mapping_list_len) == bindings::VmObjectLayout_kMappingListLenSize
);
zr::static_assert!(
    field_align(|v: &VmObject| &v.mapping_list_len)
        == bindings::VmObjectLayout_kMappingListLenAlign
);
zr::static_assert!(
    offset_of!(VmObject, children_list_len) == bindings::VmObjectLayout_kChildrenListLenOffset
);
zr::static_assert!(
    field_size(|v: &VmObject| &v.children_list_len)
        == bindings::VmObjectLayout_kChildrenListLenSize
);
zr::static_assert!(
    field_align(|v: &VmObject| &v.children_list_len)
        == bindings::VmObjectLayout_kChildrenListLenAlign
);
zr::static_assert!(offset_of!(VmObject, name) == bindings::VmObjectLayout_kNameOffset);
zr::static_assert!(field_size(|v: &VmObject| &v.name) == bindings::VmObjectLayout_kNameSize);
zr::static_assert!(field_align(|v: &VmObject| &v.name) == bindings::VmObjectLayout_kNameAlign);
zr::static_assert!(
    offset_of!(VmObject, child_observer) == bindings::VmObjectLayout_kChildObserverOffset
);
zr::static_assert!(
    field_size(|v: &VmObject| &v.child_observer) == bindings::VmObjectLayout_kChildObserverSize
);
zr::static_assert!(
    field_align(|v: &VmObject| &v.child_observer) == bindings::VmObjectLayout_kChildObserverAlign
);
zr::static_assert!(
    offset_of!(VmObject, deferred_deleter) == bindings::VmObjectLayout_kDeferredDeleterOffset
);
zr::static_assert!(
    field_size(|v: &VmObject| &v.deferred_deleter) == bindings::VmObjectLayout_kDeferredDeleterSize
);
zr::static_assert!(
    field_align(|v: &VmObject| &v.deferred_deleter)
        == bindings::VmObjectLayout_kDeferredDeleterAlign
);
zr::static_assert!(
    offset_of!(VmObject, global_list_node) == bindings::VmObjectLayout_kGlobalListNodeOffset
);
zr::static_assert!(
    field_size(|v: &VmObject| &v.global_list_node) == bindings::VmObjectLayout_kGlobalListNodeSize
);
zr::static_assert!(
    field_align(|v: &VmObject| &v.global_list_node)
        == bindings::VmObjectLayout_kGlobalListNodeAlign
);
zr::static_assert!(VMO_MAGIC == bindings::VmObjectLayout_kMagic);
zr::static_assert!(VmObject::PAGED == bindings::VmObjectLayout_kPaged);
zr::static_assert!(cfg!(debug_assertions) == vm_constants_rs::kRefCountedAdoptionValidator);

zr::static_assert!(size_of::<VmObject>() <= size_of::<VmObjectPaged>());
zr::static_assert!(align_of::<VmObject>() <= align_of::<VmObjectPaged>());
zr::static_assert!(size_of::<VmObject>() <= size_of::<VmObjectPhysical>());
zr::static_assert!(align_of::<VmObject>() <= align_of::<VmObjectPhysical>());

#[pinned_drop]
impl PinnedDrop for VmObject {
    fn drop(self: Pin<&mut Self>) {
        self.assert_canary();
        ltracef!("{:p}\n", self.as_ref().get_ref());

        let this = self.project();
        debug_assert!(this.mapping_list.get_pinned_mut().is_empty());
        debug_assert!(this.children_list.get_pinned_mut().is_empty());
        // `global_list_node` is dropped automatically after this method returns, asserting
        // `!in_container()` via `DoublyLinkedListNode::drop` without re-acquiring
        // `AllVmosList::lock`.
    }
}

/// Exposes the full allocation provenance of a freshly constructed C++ `VmObjectPaged` so Rust can
/// later recover it from a narrowed `&VmObject` or `RefPtr<VmObject>` via
/// `core::ptr::with_exposed_provenance`.
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `zircon/kernel/vm/include/vm/vm_object.h`.
#[unsafe(no_mangle)]
extern "C" fn rust_vm_object_expose_provenance(ptr: *mut c_void) {
    let _ = ptr.expose_provenance();
}

/// Initializes `(*vmo).global_list_node` in place during `VmObject::VmObject`, leaving it
/// initialized and unlinked from the global VMO list.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `vmo` is non-null, properly aligned for `VmObject`, and points to a single live allocation of
///   at least `size_of::<VmObject>()` bytes valid for writes to `(*vmo).global_list_node`.
/// - `(*vmo).global_list_node` is uninitialized and no other thread or reference accesses it for
///   the duration of this call.
/// - The allocation remains pinned at its address (never moved, overwritten, repurposed, or
///   deallocated) until [`rust_vm_object_global_list_node_destroy`] completes.
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `zircon/kernel/vm/vm_object.cc`.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_vm_object_global_list_node_init(vmo: *mut VmObject) {
    // SAFETY: Per `# Safety`, `vmo` is non-null, aligned, and points to a single live allocation
    // of at least `size_of::<VmObject>()` bytes exclusively write-valid for
    // `(*vmo).global_list_node`, which remains pinned until
    // `rust_vm_object_global_list_node_destroy` completes.
    unsafe {
        (&raw mut (*vmo).global_list_node).write(DoublyLinkedListNode::new());
    }
}

/// Destroys `(*vmo).global_list_node` in place during `VmObject::~VmObject`, leaving it dropped
/// and uninitialized.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `vmo` is non-null, properly aligned for `VmObject`, and points to a single live allocation of
///   at least `size_of::<VmObject>()` bytes valid for reads and writes of
///   `(*vmo).global_list_node`, which was initialized by [`rust_vm_object_global_list_node_init`]
///   and has not yet been destroyed.
/// - `vmo` is not in the global VMO list, and the caller has exclusive teardown access to
///   `(*vmo).global_list_node` with no concurrent readers or writers, and does not access or
///   destroy it again after this call returns.
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `zircon/kernel/vm/vm_object.cc`.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_vm_object_global_list_node_destroy(vmo: *mut VmObject) {
    // SAFETY: Per `# Safety`, `vmo` is non-null, aligned, and points to a single live allocation
    // of at least `size_of::<VmObject>()` bytes with an initialized, exclusively-owned,
    // read/write-valid `global_list_node` that is no longer in the global VMO list.
    unsafe {
        core::ptr::drop_in_place(&raw mut (*vmo).global_list_node);
    }
}

/// Adds `vmo` to the global VMO list for C++.
///
/// Must be called in blockable thread context with no spinlocks held, no active
/// `ChainLockTransaction` on the current CPU, and without holding `ALL_VMOS.lock`
/// (`VmObjectAllVmosLockClass`) or any lock ordered after it (`VmObject::lock`,
/// `VmObject::ChildListLock`, or `VmObject::ChildObserverLock`).
///
/// # Safety
///
/// The caller must uphold [`VmObject::add_to_global_list`]'s `# Safety` contract (and `vmo` must
/// satisfy `VmObject`'s `# Invariants`).
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `zircon/kernel/vm/vm_object.cc`.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_vm_object_add_to_global_list(vmo: &VmObject) {
    // SAFETY: Per `# Safety`, `vmo` satisfies `VmObject`'s `# Invariants`, is not already in the
    // global VMO list with no concurrent addition, remains pinned and live until removed during
    // destruction, and is fully initialized with no subsequent unsynchronized mutations.
    unsafe {
        vmo.add_to_global_list();
    }
}

/// Removes `vmo` from the global VMO list for C++.
///
/// Must be called in blockable thread context with no spinlocks held, no active
/// `ChainLockTransaction` on the current CPU, and without holding `ALL_VMOS.lock`
/// (`VmObjectAllVmosLockClass`) or any lock ordered after it.
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `zircon/kernel/vm/vm_object.cc`.
#[unsafe(no_mangle)]
extern "C" fn rust_vm_object_remove_from_global_list(vmo: &VmObject) {
    vmo.remove_from_global_list();
}

/// Callback signature invoked by [`rust_vm_object_for_each`] for each VMO in the global list.
type VmObjectForEachCallback =
    unsafe extern "C" fn(vmo: *mut bindings::VmObject, ctx: *mut c_void) -> zx_types::zx_status_t;

/// Calls `cb(vmo, ctx)` on every VMO in the global list, from oldest to newest, while holding
/// `ALL_VMOS.lock` (`VmObjectAllVmosLockClass`). Stops if `cb` returns a non-`ZX_OK` status,
/// returning that status.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `ALL_VMOS` has been initialized (i.e. this call runs after `LK_INIT_LEVEL_EARLIEST`
///   completes).
/// - This call runs in blockable thread context with no spinlocks held, no active
///   `ChainLockTransaction` on the current CPU, and without holding `ALL_VMOS.lock`
///   (`VmObjectAllVmosLockClass`) or any lock ordered after it.
/// - `cb` is a valid, non-null `extern "C"` function pointer safe to invoke zero or more times
///   with `(vmo, ctx)` while `ALL_VMOS.lock` is held, where `vmo` is a non-null, aligned pointer
///   carrying full enclosing allocation provenance to a live `VmObject` valid for the duration of
///   the `cb` call.
/// - `cb` does not acquire a strong `RefPtr` (`AddRef`) on any yielded VMO (a dying VMO waiting on
///   `ALL_VMOS.lock` may have a zero reference count, where release-build `AddRef` causes
///   double-free or use-after-free), and does not drop any upgraded `RefPtr<VmObject>` before
///   returning (which would deadlock on `ALL_VMOS.lock`).
/// - `cb` does not re-enter any operation that acquires `ALL_VMOS.lock` or mutates `AllVmosList`
///   or any VMO's `global_list_node`.
/// - `cb` does not write to `canary_`, `options_`, or `VmObject` struct padding bytes (even with
///   synchronization, as `&VmObject` is live across `cb`), does not perform any unsynchronized
///   mutation of `vmo` or its enclosing concrete subtype (`VmObjectPaged` / `VmObjectPhysical`),
///   does not retain `vmo` past the return of `cb`, does not destroy `vmo`, and does not unwind
///   across FFI.
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `zircon/kernel/vm/include/vm/vm_object.h`.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_vm_object_for_each(
    cb: VmObjectForEachCallback,
    ctx: *mut c_void,
) -> zx_types::zx_status_t {
    let invoke = |vmo: &VmObject| {
        // SAFETY: Per `# Safety`, `cb` is a valid callback safe to call with
        // `(vmo.as_raw(), ctx)` while `ALL_VMOS.lock` is held, does not call `AddRef` or drop an
        // upgraded `RefPtr<VmObject>`, does not re-enter `ALL_VMOS.lock` or mutate `AllVmosList`
        // or any VMO's `global_list_node`, does not write `canary_`/`options_`/padding or perform
        // unsynchronized mutations on `vmo` or its enclosing subtype, does not retain or destroy
        // `vmo`, and does not unwind across FFI. `vmo.as_raw()` recovers the full enclosing
        // `VmObjectPaged` / `VmObjectPhysical` allocation provenance exposed at construction
        // (needed because C++ callbacks may downcast via `DownCastVmObject` / `FromVmObject`), and
        // `vmo` remains live and pinned with all fields intact for the entire callback invocation
        // because `ALL_VMOS.lock` prevents removal or teardown.
        let status = unsafe { cb(vmo.as_raw(), ctx) };
        Status::ok(status)
    };
    // SAFETY: Per `# Safety`, `ALL_VMOS` has been initialized (after `LK_INIT_LEVEL_EARLIEST`);
    // this call runs in blockable thread context with no spinlocks held, no active
    // `ChainLockTransaction`, and without holding `ALL_VMOS.lock` or any lock ordered after it;
    // and `invoke` delegates solely to `cb`, which does not re-enter `ALL_VMOS.lock`, mutate
    // `AllVmosList` or any `global_list_node`, acquire a strong `RefPtr` (`AddRef`) on a yielded
    // VMO, or drop an upgraded `RefPtr<VmObject>` before returning.
    let res = unsafe { VmObject::for_each(invoke) };
    Status::result_into_raw(res)
}

/// Typed view of a [`VmObject`] after a single [`VmObject::is_paged`] check.
#[derive(Clone, Copy)]
pub enum VmObjectRef<'a> {
    Paged(&'a VmObjectPaged),
    Physical(&'a VmObjectPhysical),
}

impl VmObject {
    pub const MAX_SIZE: u64 = bindings::VmObject_MAX_SIZE;

    /// The only `options` bit defined by `VmObject` itself: the VMO is a `VmObjectPaged`.
    const PAGED: u32 = 1 << 0;

    /// Initializes a [`VmObject`] base subobject in place.
    ///
    /// Leaves `ref_count` unadopted (`fbl::RefCounted::new()`), `cache_policy` set to the given
    /// `cache_policy`, empty `mapping_list` and `children_list`, zero `user_id` and empty `name`,
    /// null `child_observer`, and unlinked `child_list_node`, `deferred_deleter`, and
    /// `global_list_node`.
    ///
    /// # Safety
    ///
    /// The caller must uphold [`VmObject`]'s `# Invariants`:
    ///
    /// - The initialized `VmObject` must be the offset-0 pinned base subobject of a live
    ///   kernel-heap-allocated (post-`LK_INIT_LEVEL_HEAP`) `VmObjectPaged` allocated via C++
    ///   `operator new` (if `options & Self::PAGED != 0`) or `VmObjectPhysical` allocated via
    ///   `allocate_exposed::<VmObjectPhysical>()` / `kalloc::DefaultAllocator` (if
    ///   `options & Self::PAGED == 0`), matching the deallocator invoked by [`VmObject::recycle`],
    ///   with `options` containing only valid bits for that enclosing subtype.
    /// - The full enclosing allocation's provenance must be exposed (via
    ///   `rust_vm_object_expose_provenance` or `allocate_exposed`) before publishing any
    ///   `&VmObject` or `RefPtr<VmObject>`.
    /// - `ref_count` must be adopted (e.g., via `RefPtr::pin_init`) before creating or sharing any
    ///   `RefPtr`.
    /// - `cache_policy` must contain only bits within `ZX_CACHE_POLICY_MASK` and uphold
    ///   `VmObject::cache_policy`'s safety invariant (an authorized policy for this VMO's backing
    ///   memory, such as the default unmapped policy for the concrete subtype).
    /// - Before this `VmObject` is dropped, it must have no active mappings or children, and must
    ///   not be linked in `ALL_VMOS`, any parent's `children_list`, or `DEFERRED_DELETER`.
    pub(super) unsafe fn init(options: u32, cache_policy: ArchMmuFlags) -> impl PinInit<Self> {
        debug_assert!(cache_policy & !(ZX_CACHE_POLICY_MASK as ArchMmuFlags) == 0);
        pin_init!(&this in Self {
            child_list_node: DoublyLinkedListNode::new(),
            ref_count: fbl::RefCounted::new(),
            canary: fbl::Canary::new(),
            options,
            cache_policy: KCell::new(cache_policy),
            mapping_list <- KCell::pin_init(MappingTree::new()),
            children_list <- KCell::pin_init(DoublyLinkedList::new()),
            user_id: RelaxedAtomicU64::new(0),
            mapping_list_len: KCell::new(0),
            children_list_len: KCell::new(0),
            name: KCell::new([0; ZX_MAX_NAME_LEN]),
            child_observer: KCell::new(core::ptr::null_mut()),
            deferred_deleter: VmDeferredDeleter::new(),
            global_list_node: {
                ltracef!("{:p}\n", this.as_ptr());
                DoublyLinkedListNode::new()
            },
        })
    }

    /// Helper to round to the VMO size multiple (which is `page::SIZE`) without overflowing.
    pub fn round_size(size: u64) -> Result<u64, Status> {
        let mask = page::MASK as u64;
        let rounded = size.checked_add(mask).ok_or(Status::OUT_OF_RANGE)? & !mask;
        Ok(rounded)
    }

    /// Domain-specific conversion: returns a raw pointer for `VmObject` carrying the full
    /// enclosing `VmObjectPaged` / `VmObjectPhysical` allocation provenance.
    #[inline]
    pub fn as_raw(&self) -> *mut bindings::VmObject {
        // Recover the full enclosing allocation provenance exposed at `VmObjectPaged` /
        // `VmObjectPhysical` construction. `&VmObject` only has provenance over
        // `size_of::<VmObject>()` bytes, whereas C++ `VmObject` methods (such as
        // `DownCastVmObject`) downcast `this` via `FromVmObject()` and access bytes beyond
        // `size_of::<VmObject>()`.
        core::ptr::with_exposed_provenance_mut(core::ptr::from_ref(self).addr())
    }

    /// Domain-specific conversion: constructs a `RefPtr` from an exported pointer.
    ///
    /// Returns `None` if `ptr` is null, or `Some(RefPtr<VmObject>)` adopting the caller's owned
    /// reference count otherwise.
    ///
    /// # Safety
    ///
    /// If `ptr` is non-null, the caller must ensure that:
    ///
    /// - `ptr` is properly aligned for its concrete enclosing subtype (`VmObjectPaged` when
    ///   `is_paged()`, `VmObjectPhysical` otherwise) and points to the offset-0 `VmObject` base
    ///   subobject of a live, fully initialized heap-allocated instance (`VmObjectPaged` on the
    ///   C++ heap or `VmObjectPhysical` on the Rust heap) satisfying `VmObject`'s `# Invariants`,
    ///   whose enclosing allocation provenance was exposed at construction
    ///   (`rust_vm_object_expose_provenance` or `allocate_exposed`) and that is recyclable via
    ///   [`VmObject::recycle`].
    /// - Ownership of one already-adopted reference count is transferred to the returned `RefPtr`
    ///   (the caller must not release or reuse that reference after calling `from_raw`).
    pub unsafe fn from_raw(ptr: *mut bindings::VmObject) -> Option<RefPtr<Self>> {
        if ptr.is_null() {
            return None;
        }
        // Recover the full enclosing allocation provenance exposed at `VmObjectPaged` /
        // `VmObjectPhysical` construction.
        let ptr = core::ptr::with_exposed_provenance_mut::<Self>(ptr.addr());
        // SAFETY: `VmObject` has the exact layout and alignment of `bindings::VmObject` (checked
        // by compile-time layout assertions above). Forwarded from caller: `ptr` is non-null,
        // aligned for its concrete subtype (and therefore for `VmObject`), and points to the
        // offset-0 `VmObject` base subobject of a live, fully initialized object recyclable via
        // `VmObject::recycle` with exposed enclosing allocation provenance and one transferred,
        // already-adopted reference count.
        Some(unsafe { RefPtr::from_raw(ptr) })
    }

    /// Consumes a `RefPtr<VmObject>` and returns a raw bindings pointer carrying the full
    /// enclosing `VmObjectPaged` / `VmObjectPhysical` allocation provenance, transferring
    /// ownership of one reference count to the caller.
    #[inline]
    pub fn into_raw(this: RefPtr<Self>) -> *mut bindings::VmObject {
        // Recover full enclosing allocation provenance exposed at `VmObjectPaged` /
        // `VmObjectPhysical` construction in case `this` was created via `RefPtr::from_ref(&vmo)`
        // with provenance narrowed to `size_of::<VmObject>()`.
        core::ptr::with_exposed_provenance_mut(RefPtr::into_raw(this).addr())
    }

    /// Pure pointer type cast from `*mut VmObject` to `*mut bindings::VmObject`.
    ///
    /// This does **not** widen provenance. Do not use it to export a `&VmObject` or
    /// `RefPtr<VmObject>` to C++ (use [`VmObject::as_raw`] or [`VmObject::into_raw`] instead).
    /// Only use it on raw pointers that already carry full enclosing allocation provenance or are
    /// immediately passed to [`VmObject::from_raw`].
    #[inline]
    pub fn cast_raw(ptr: *mut VmObject) -> *mut bindings::VmObject {
        ptr.cast()
    }

    /// Returns true if the object is backed by RAM and can be cast to a `VmObjectPaged`; if false,
    /// this is a `VmObjectPhysical`.
    ///
    /// # Safety-usable invariant
    ///
    /// The return value is immutable for the lifetime of `self`. It is `true` if and only if
    /// `self` is the offset-0 private base subobject of a live `VmObjectPaged`, and `false` if and
    /// only if `self` is the offset-0 embedded base subobject of a live `VmObjectPhysical`.
    #[inline]
    pub fn is_paged(&self) -> bool {
        self.options & Self::PAGED != 0
    }

    /// Returns the raw option bitmask stored in `VmObject`.
    #[inline]
    pub(super) fn options(&self) -> u32 {
        self.options
    }

    /// Asserts that the `VmObject` canary is intact, panicking otherwise.
    #[inline]
    pub(super) fn assert_canary(&self) {
        self.canary.assert();
    }

    /// Downcasts a `RefPtr<VmObject>` by value into a `RefPtr<VmObjectPaged>` if it is a paged VMO.
    #[inline]
    pub fn downcast_paged(this: RefPtr<Self>) -> Option<RefPtr<VmObjectPaged>> {
        if !this.is_paged() {
            core::hint::cold_path();
            return None;
        }
        let raw = RefPtr::into_raw(this);
        // Recover full enclosing allocation provenance exposed at `VmObjectPaged` construction, in
        // case `this` was created via `RefPtr::from_ref(&vmo)` with provenance narrowed to
        // `size_of::<VmObject>()`.
        let paged = core::ptr::with_exposed_provenance_mut::<VmObjectPaged>(raw.addr());
        // SAFETY: `is_paged()` is true, so by the `VmObject` invariants `raw` is non-null,
        // properly aligned for `VmObjectPaged`, and points to the offset-0 private base subobject
        // of a live `VmObjectPaged` whose full allocation provenance was exposed at construction.
        // `RefPtr::into_raw` transferred ownership of the shared reference count without dropping
        // it, and `VmObjectPaged::recycle` frees the same allocation as `VmObject::recycle`.
        Some(unsafe { RefPtr::from_raw(paged) })
    }

    /// Downcasts a `&VmObject` into a `&VmObjectPaged` if it is a paged VMO.
    #[inline]
    pub fn as_paged(&self) -> Option<&VmObjectPaged> {
        if self.is_paged() {
            let ptr = core::ptr::with_exposed_provenance::<VmObjectPaged>(
                core::ptr::from_ref(self).addr(),
            );
            // SAFETY: `self.is_paged()` is true, so by the `VmObject` invariants `ptr` is
            // non-null, properly aligned for `VmObjectPaged`, and points to the offset-0 private
            // base subobject of a live `VmObjectPaged` valid for the lifetime of `self`, whose
            // full enclosing allocation provenance was exposed at construction. Every field of
            // `VmObject` and `VmObjectPaged` mutated while live uses interior mutability
            // (`UnsafeCell`), and their remaining fields (including `canary`, `options`,
            // `cow_pages`, `cow_range`, and struct padding) are immutable while live.
            Some(unsafe { ptr.as_ref_unchecked() })
        } else {
            None
        }
    }

    /// Downcasts a `&VmObject` into a `&VmObjectPhysical` without checking `is_paged()`.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `!self.is_paged()` holds (i.e. `self` is the offset-0 base
    /// subobject of a `VmObjectPhysical`).
    #[inline]
    unsafe fn as_physical_unchecked(&self) -> &VmObjectPhysical {
        debug_assert!(!self.is_paged());
        let ptr = core::ptr::with_exposed_provenance::<VmObjectPhysical>(
            core::ptr::from_ref(self).addr(),
        );
        // SAFETY: By `# Safety`, `!self.is_paged()`, so by the `VmObject` invariants `ptr` is
        // non-null, properly aligned for `VmObjectPhysical`, and points to the offset-0 embedded
        // base subobject of a live `VmObjectPhysical` valid for the lifetime of `self`, whose full
        // enclosing allocation provenance was exposed at construction. Every field of `VmObject`
        // and `VmObjectPhysical` mutated while live uses interior mutability (`UnsafeCell`), and
        // their remaining fields (including `canary`, `options`, and struct padding) are immutable
        // while live.
        unsafe { ptr.as_ref_unchecked() }
    }

    /// Downcasts a `&VmObject` into a `&VmObjectPhysical` if it is a physical VMO.
    #[inline]
    pub fn as_physical(&self) -> Option<&VmObjectPhysical> {
        if !self.is_paged() {
            // SAFETY: `!self.is_paged()` was just checked.
            Some(unsafe { self.as_physical_unchecked() })
        } else {
            None
        }
    }

    /// Returns a typed view of this VMO after checking [`Self::is_paged`] once.
    #[inline]
    pub fn as_typed(&self) -> VmObjectRef<'_> {
        if let Some(paged) = self.as_paged() {
            VmObjectRef::Paged(paged)
        } else {
            core::hint::cold_path();
            // SAFETY: `self.as_paged()` returned `None`, so `!self.is_paged()`.
            VmObjectRef::Physical(unsafe { self.as_physical_unchecked() })
        }
    }

    /// Sets the name of the object. May truncate internally.
    ///
    /// Characters after the first NUL byte in `name` are ignored.
    pub fn set_name(&self, name: &[u8]) -> Result<(), Status> {
        self.assert_canary();
        // Ignore characters after the first NUL, scanning at most `ZX_MAX_NAME_LEN - 1` bytes.
        let prefix = &name[..name.len().min(ZX_MAX_NAME_LEN - 1)];
        let len = prefix.iter().position(|&b| b == 0).unwrap_or(prefix.len());
        ksync::lock!(let mut guard = self.lock());
        // SAFETY: `guard` holds `self`'s own object lock guarding `self.name`.
        let stored = unsafe { self.name.get_mut(guard.as_mut().token_mut()) };
        // Zero all 32 bytes first so the compiler emits fixed-width stores instead of a variable
        // tail-zeroing size ladder, then copy the bounded prefix (`len <= ZX_MAX_NAME_LEN - 1`).
        stored.fill(0);
        stored[..len].copy_from_slice(&prefix[..len]);
        Ok(())
    }

    /// Copies `self`'s stored NUL-terminated, zero-padded name into `out_name` (which may be
    /// uninitialized on entry), initializing every byte of `out_name` and leaving at least one
    /// trailing NUL byte when `out_name` is non-empty.
    ///
    /// # Safety
    ///
    /// `token` must witness ownership of `self`'s own object lock (not another VMO's).
    #[inline]
    unsafe fn copy_stored_name_locked(
        &self,
        out_name: &mut [MaybeUninit<u8>],
        token: &LockToken<'_, VmObjectLockClass>,
    ) {
        if out_name.is_empty() {
            core::hint::cold_path();
            return;
        }
        // SAFETY: Per `# Safety`, `token` witnesses ownership of `self`'s own object lock guarding
        // `self.name`.
        let stored = unsafe { self.name.get(token) };
        // `self.name` is always NUL-terminated and zero-padded to `ZX_MAX_NAME_LEN` bytes, so
        // copying `min(out_name.len() - 1, ZX_MAX_NAME_LEN - 1)` bytes directly and zeroing the
        // remaining tail initializes every byte and guarantees trailing NUL termination without a
        // NUL scan or full-buffer double write.
        let copy_len = (out_name.len() - 1).min(ZX_MAX_NAME_LEN - 1);
        out_name[..copy_len].write_copy_of_slice(&stored[..copy_len]);
        out_name[copy_len..].fill(MaybeUninit::new(0));
    }

    /// Returns a null-terminated name, or the empty string if `set_name` has not been called.
    pub fn get_name(&self, out_name: &mut [u8]) {
        self.assert_canary();
        ksync::lock!(let guard = self.lock());
        // SAFETY: `out_name` is valid for reads and writes of `out_name.len()` bytes with
        // exclusive access, `MaybeUninit<u8>` has the same layout as `u8`, and
        // `copy_stored_name_locked` initializes every byte and never writes uninitialized values.
        let uninit = unsafe {
            core::slice::from_raw_parts_mut(out_name.as_mut_ptr().cast(), out_name.len())
        };
        // SAFETY: `guard` holds `self`'s own object lock.
        unsafe {
            self.copy_stored_name_locked(uninit, guard.token());
        }
    }

    /// Returns a null-terminated name while holding `self`'s object lock.
    ///
    /// # Safety
    ///
    /// `token` must witness ownership of `self`'s own object lock (not another VMO's).
    #[inline]
    pub unsafe fn get_name_locked(
        &self,
        out_name: &mut [u8],
        token: &LockToken<'_, VmObjectLockClass>,
    ) {
        self.assert_canary();
        // SAFETY: `out_name` is valid for reads and writes of `out_name.len()` bytes with
        // exclusive access, `MaybeUninit<u8>` has the same layout as `u8`, and
        // `copy_stored_name_locked` initializes every byte and never writes uninitialized values.
        let uninit = unsafe {
            core::slice::from_raw_parts_mut(out_name.as_mut_ptr().cast(), out_name.len())
        };
        // SAFETY: Per `# Safety`, `token` witnesses ownership of `self`'s own object lock.
        unsafe {
            self.copy_stored_name_locked(uninit, token);
        }
    }

    /// Returns a reference to the initialized singleton `VmObject::ChildObserverLock` mutex.
    #[inline]
    fn child_observer_lock(&self) -> &'static KMutex<VmObjectChildObserverLockClass, TrackedMutex> {
        // SAFETY: Every `&VmObject` points to a heap-allocated VMO (see `VmObject`'s
        // `# Invariants`), which can only exist after `LK_INIT_LEVEL_HEAP` >
        // `LK_INIT_LEVEL_EARLIEST`, so `CHILD_OBSERVER_LOCK` is initialized.
        unsafe { CHILD_OBSERVER_LOCK.get_unchecked() }
    }

    /// Returns a reference to the singleton `VmObject::ChildListLock` mutex owned by C++.
    #[inline]
    pub(super) fn child_list_lock(&self) -> &'static VmObjectChildListMutex {
        // SAFETY: Holding `&self` proves at least one live `VmObject` exists on the kernel heap,
        // which strictly happens after `call_constructors()` has initialized the statically
        // allocated `VmObject::ChildListLock` singleton (`'static` storage duration, non-null,
        // aligned). `cpp_vm_object_child_list_lock` upcasts to `Lock<CriticalMutex>*`, whose
        // layout, alignment, and lockdep semantics match `VmObjectChildListMutex` (size and
        // alignment asserted above, and layout verified in `ksync`); its `class_id` field is
        // immutable after static construction and its inner `Mutex` storage is interior-mutable.
        unsafe { &*bindings::cpp_vm_object_child_list_lock().cast::<VmObjectChildListMutex>() }
    }

    /// Returns whether this VMO currently has any children.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `token` witnesses ownership of the singleton
    /// `VmObject::ChildListLock` (obtained from [`VmObject::child_list_lock`], not another
    /// `KMutex<VmObjectChildListLockClass, _>` instance).
    #[inline]
    pub(super) unsafe fn has_children_locked(
        &self,
        token: &LockToken<'_, VmObjectChildListLockClass>,
    ) -> bool {
        // SAFETY: Per `# Safety`, `token` witnesses the singleton `VmObject::ChildListLock`
        // guarding `self.children_list_len`.
        *unsafe { self.children_list_len.get(token) } != 0
    }

    /// Updates `self.cache_policy` while `self`'s object lock is held.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// - `token` witnesses exclusive ownership of `self`'s own object lock (not another VMO's).
    /// - `cache_policy` contains only bits within `ZX_CACHE_POLICY_MASK`.
    /// - Either `cache_policy` matches `self`'s existing cache policy, or `self` currently has no
    ///   active mappings, children, or parent (this helper does not re-check those conditions).
    /// - Mapping `self`'s memory with `cache_policy` satisfies
    ///   [`VmObjectInterface::set_mapping_cache_policy`]'s `# Safety` contract (no conflicting
    ///   memory attributes).
    #[inline]
    pub(super) unsafe fn set_cache_policy_locked(
        &self,
        token: &mut LockToken<'_, VmObjectLockClass>,
        cache_policy: ArchMmuFlags,
    ) {
        debug_assert!(cache_policy & !(ZX_CACHE_POLICY_MASK as ArchMmuFlags) == 0);
        // SAFETY: Per `# Safety`, `token` belongs to `self`'s own object lock guarding
        // `self.cache_policy`.
        *unsafe { self.cache_policy.get_mut(token) } = cache_policy;
    }

    /// Initializes `cache_policy` on a newly constructed, unpublished `VmObject`.
    ///
    /// Takes `*mut Self` rather than `Pin<&mut Self>` so only the `cache_policy` field is mutably
    /// borrowed, avoiding retagging any other fields of `VmObject` (such as `children_list`'s
    /// self-referential sentinel pointer).
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// - `this` is non-null, aligned for `VmObject`, points into a single live allocation covering
    ///   at least `size_of::<VmObject>()` bytes, carries write provenance covering
    ///   `(*this).cache_policy`, and points to an initialized `VmObject` that has not yet been
    ///   published to any other thread, with no active Rust borrows of `(*this).cache_policy`.
    /// - `cache_policy` contains only bits within `ZX_CACHE_POLICY_MASK`.
    /// - `cache_policy` upholds `VmObject::cache_policy`'s invariant (either the default unmapped
    ///   policy for a newly created VMO, or a policy authorized for `this`'s backing memory).
    #[inline]
    pub(super) unsafe fn init_cache_policy(this: *mut Self, cache_policy: ArchMmuFlags) {
        debug_assert!(cache_policy & !(ZX_CACHE_POLICY_MASK as ArchMmuFlags) == 0);
        // SAFETY: Per `# Safety`, `this` is aligned for `VmObject`, in bounds of a single live
        // allocation, and valid for writes to `(*this).cache_policy` with exclusive unpublished
        // access and no overlapping borrows. Field projection `&mut (*this).cache_policy` only
        // borrows the `cache_policy` place without forming `&mut Self`.
        let cell = unsafe { &mut (*this).cache_policy };
        *cell.get_inner_mut() = cache_policy;
    }

    /// Copies `src`'s name into `self` while `src`'s object lock is held.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// - `src_token` witnesses that `src`'s own object lock is currently held by the calling
    ///   thread (with no active Rust `&mut` borrow of `src.name`).
    /// - The calling thread has exclusive access to `self.name` (either by holding `self`'s own
    ///   object lock or because `self` has not yet been published to any other thread), with no
    ///   active Rust `&` or `&mut` borrow of `self.name`.
    #[inline]
    pub(super) unsafe fn copy_name_locked(
        &self,
        src: &VmObject,
        src_token: &LockToken<'_, VmObjectLockClass>,
    ) {
        if core::ptr::eq(self, src) {
            core::hint::cold_path();
            return;
        }
        // SAFETY: Per `# Safety`, `src_token` witnesses ownership of `src`'s own object lock
        // guarding `src.name`.
        let src_name = *unsafe { src.name.get(src_token) };
        // SAFETY: Per `# Safety`, the calling thread has exclusive access to `self.name` (either
        // by holding `self`'s own object lock or because `self` has not yet been published to any
        // other thread) with no overlapping borrows, and `!core::ptr::eq(self, src)`. `KCell`
        // stores its payload inside `UnsafeCell` and uses the token solely as an aliasing/access
        // witness without inspecting runtime lock state.
        let mut dst_token = unsafe { LockToken::<VmObjectLockClass>::new() };
        // SAFETY: `dst_token` witnesses exclusive access to `self.name` as justified above.
        *unsafe { self.name.get_mut(&mut dst_token) } = src_name;
    }

    /// Calls `func` on every VMO in the system, from oldest to newest. Stops if `func` returns an
    /// error, returning the error value.
    ///
    /// Acquires and holds `ALL_VMOS.lock` (`VmObjectAllVmosLockClass`) across all `func`
    /// invocations. Yielded VMOs may concurrently have a reference count of zero while entering
    /// destruction and waiting on `ALL_VMOS.lock` in their destructor (before any fields are torn
    /// down).
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// - `ALL_VMOS` has been initialized (i.e. this call runs after `LK_INIT_LEVEL_EARLIEST`
    ///   completes).
    /// - This call runs in blockable thread context with no spinlocks held, no active
    ///   `ChainLockTransaction` on the current CPU, and without holding `ALL_VMOS.lock`
    ///   (`VmObjectAllVmosLockClass`) or any lock ordered after it.
    /// - `func` does not re-enter any operation that acquires `ALL_VMOS.lock` or mutates
    ///   `AllVmosList` or any VMO's `global_list_node`.
    /// - `func` does not acquire a strong [`RefPtr`] (`RefPtr::from_ref` / `add_ref`) on any
    ///   yielded VMO (a dying VMO waiting on `ALL_VMOS.lock` may have a zero reference count,
    ///   panicking in debug builds or causing double-free/use-after-free in release builds), and
    ///   does not drop any upgraded `RefPtr<VmObject>` before `for_each` returns (which would
    ///   self-deadlock on `ALL_VMOS.lock` if it drops the final reference).
    pub unsafe fn for_each<F>(mut func: F) -> Result<(), Status>
    where
        F: FnMut(&VmObject) -> Result<(), Status>,
    {
        // SAFETY: Per `# Safety`, `ALL_VMOS` has been initialized (after
        // `LK_INIT_LEVEL_EARLIEST`).
        let all_vmos = unsafe { AllVmosList::get() };
        ksync::lock!(let guard = all_vmos.lock_lock());
        for vmo in guard.list().forward_iter() {
            if let Err(err) = func(vmo) {
                core::hint::cold_path();
                return Err(err);
            }
        }
        Ok(())
    }

    /// Adds this VMO to the global VMO list.
    ///
    /// Must be called in blockable thread context with no spinlocks held, no active
    /// `ChainLockTransaction` on the current CPU, and without holding `ALL_VMOS.lock`
    /// (`VmObjectAllVmosLockClass`) or any lock ordered after it (`VmObject::lock`,
    /// `VmObject::ChildListLock`, or `VmObject::ChildObserverLock`).
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// - `self` is not already in the global VMO list, no concurrent call adds `self` to the
    ///   global VMO list, and `self` remains pinned and live at its address until removed via
    ///   [`Self::remove_from_global_list`] during destruction.
    /// - All fields of `self` and its enclosing concrete subtype are fully initialized prior to
    ///   this call, with no subsequent unsynchronized mutations, because concurrent
    ///   [`Self::for_each`] / C++ `ForEach` / `ForEachRef` readers may inspect `self` as soon as
    ///   `ALL_VMOS.lock` is released.
    #[inline]
    pub(super) unsafe fn add_to_global_list(&self) {
        // Recover full enclosing allocation provenance exposed at `VmObjectPaged` /
        // `VmObjectPhysical` construction (per `VmObject`'s `# Invariants`) so the pointer stored
        // in `AllVmosList` carries full read/write provenance over the enclosing object.
        let ptr = UnmanagedVmoPtr::from_exposed(self);
        // SAFETY: Every `&VmObject` points to a heap-allocated VMO (see `VmObject`'s
        // `# Invariants`), which can only exist after `LK_INIT_LEVEL_HEAP` >
        // `LK_INIT_LEVEL_EARLIEST`, so `ALL_VMOS` is initialized.
        let all_vmos = unsafe { AllVmosList::get() };
        ksync::lock!(let mut guard = all_vmos.lock_lock());
        // SAFETY: Per `# Safety` and `VmObject`'s `# Invariants`, `ptr` carries full enclosing
        // allocation provenance for a pinned, fully initialized `VmObject` that is not currently
        // in the global list (the only list `GlobalListTag` is used with) with no concurrent
        // addition, and remains live at this address until removed via `remove_from_global_list`
        // before destruction. `UnmanagedVmoPtr` does not implement `fbl::MutPtr`, so `AllVmosList`
        // never hands out mutable element references. Links `self` at the tail of `ALL_VMOS.list`.
        unsafe {
            guard.as_mut().list_mut().push_back_raw(ptr);
        }
    }

    /// Removes this VMO from the global VMO list.
    ///
    /// Must be called in blockable thread context with no spinlocks held, no active
    /// `ChainLockTransaction` on the current CPU, and without holding `ALL_VMOS.lock`
    /// (`VmObjectAllVmosLockClass`) or any lock ordered after it (`VmObject::lock`,
    /// `VmObject::ChildListLock`, or `VmObject::ChildObserverLock`).
    ///
    /// # Panics
    ///
    /// Panics in debug builds if `self` is not currently in the global VMO list.
    pub(super) fn remove_from_global_list(&self) {
        // SAFETY: Every `&VmObject` points to a heap-allocated VMO (see `VmObject`'s
        // `# Invariants`), which can only exist after `LK_INIT_LEVEL_HEAP` >
        // `LK_INIT_LEVEL_EARLIEST`, so `ALL_VMOS` is initialized.
        let all_vmos = unsafe { AllVmosList::get() };
        ksync::lock!(let mut guard = all_vmos.lock_lock());
        // SAFETY: `guard` holds the singleton `ALL_VMOS.lock`.
        let in_list = unsafe { self.in_global_list_locked(guard.token()) };
        debug_assert!(in_list);
        // Keep a release-build guard for soundness so safe callers cannot call `erase` on an
        // unlinked node.
        if !in_list {
            core::hint::cold_path();
            return;
        }
        // SAFETY: By `in_global_list_locked`'s `# Safety-usable invariant`, `in_list == true`
        // proves `self` is linked in `guard.list()` (`ALL_VMOS.list`). Unlinks `self` (leaving
        // `!global_list_node.in_container()`) and discards the unmanaged `UnmanagedVmoPtr`.
        unsafe {
            guard.as_mut().list_mut().erase(self);
        }
    }

    /// Returns true if this VMO is currently in the global VMO list while `ALL_VMOS.lock` is held.
    ///
    /// # Safety
    ///
    /// `_token` must witness ownership of the singleton `ALL_VMOS.lock` (not another
    /// `KMutex<VmObjectAllVmosLockClass, _>` instance).
    ///
    /// # Safety-usable invariant
    ///
    /// Because `GlobalListTag` is private to this module and used exclusively by `ALL_VMOS.list`,
    /// returning `true` guarantees `self` is currently linked in `ALL_VMOS.list`.
    #[inline]
    unsafe fn in_global_list_locked(
        &self,
        _token: &LockToken<'_, VmObjectAllVmosLockClass>,
    ) -> bool {
        self.global_list_node.in_container()
    }

    /// Returns true if this VMO is currently in the global VMO list.
    ///
    /// Acquires `ALL_VMOS.lock` to avoid data races with concurrent list insertions and removals
    /// updating neighboring node links.
    #[cfg(ktest)]
    fn in_global_list(&self) -> bool {
        // SAFETY: Every `&VmObject` points to a heap-allocated VMO (see `VmObject`'s
        // `# Invariants`), which can only exist after `LK_INIT_LEVEL_HEAP` >
        // `LK_INIT_LEVEL_EARLIEST`, so `ALL_VMOS` is initialized.
        let all_vmos = unsafe { AllVmosList::get() };
        ksync::lock!(let guard = all_vmos.lock_lock());
        // SAFETY: `guard` holds the singleton `ALL_VMOS.lock`.
        unsafe { self.in_global_list_locked(guard.token()) }
    }

    /// Adds `child` to this VMO's child list and returns true if the dispatcher matching `user_id`
    /// should be notified about the first child being added.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// - `token` witnesses exclusive ownership of the singleton `VmObject::ChildListLock`
    ///   (obtained from [`VmObject::child_list_lock`], not another
    ///   `KMutex<VmObjectChildListLockClass, _>` instance).
    /// - `self` and `child` have the same concrete subtype (`self.is_paged() == child.is_paged()`),
    ///   because `VmObjectPaged::RehomeChildrenOnDestroy()` downcasts every entry in
    ///   `children_list_` via `VmObjectPaged::FromVmObject()`.
    /// - `child` is distinct from `self` (`!core::ptr::eq(self, child)`), is not currently in any
    ///   VMO's child list, and remains pinned and live at its address until removed via
    ///   [`Self::remove_child`] / [`Self::drop_child_locked`].
    /// - `child` is removed from `self`'s child list before `self` is destroyed, and `self`
    ///   remains pinned and live at its address until then (the intrusive list stores a sentinel
    ///   derived from `&self.children_list`).
    #[inline]
    pub(super) unsafe fn add_child_locked(
        &self,
        token: &mut LockToken<'_, VmObjectChildListLockClass>,
        child: &VmObject,
    ) -> bool {
        self.assert_canary();
        // Recover full enclosing allocation provenance exposed at `VmObjectPaged` /
        // `VmObjectPhysical` construction (per `VmObject`'s `# Invariants`) so C++
        // `VmObjectPaged::RehomeChildrenOnDestroy` can soundly downcast entries via
        // `VmObjectPaged::FromVmObject`.
        let ptr = UnmanagedVmoPtr::from_exposed(child);
        // SAFETY: Per `# Safety`, `token` witnesses exclusive ownership of the singleton
        // `VmObject::ChildListLock` guarding `self.children_list`, and `self` is pinned in place
        // on the kernel heap (see `VmObject`'s `# Invariants`).
        let list = unsafe { self.children_list.get_pinned_mut_locked(token) };
        // SAFETY: Per `# Safety`, `ptr` points to a distinct, live, pinned `VmObject` of the same
        // concrete subtype that is not currently in any child list and remains live until removed
        // before either object is destroyed. `UnmanagedVmoPtr` does not implement `fbl::MutPtr`.
        unsafe {
            list.push_front_raw(ptr);
        }
        // SAFETY: `token` witnesses exclusive ownership of the singleton `VmObject::ChildListLock`
        // guarding `self.children_list_len`.
        let len = unsafe { self.children_list_len.get_mut(token) };
        *len += 1;
        *len == 1
    }

    /// Unlinks `child` from `self`'s child list under `VmObject::ChildListLock` and returns `true`
    /// if `self` now has zero children.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// - `token` witnesses exclusive ownership of the singleton `VmObject::ChildListLock`
    ///   (obtained from [`VmObject::child_list_lock`], not another
    ///   `KMutex<VmObjectChildListLockClass, _>` instance).
    /// - `child` is currently linked in `self`'s `children_list`.
    #[inline]
    unsafe fn drop_child_and_check_empty_locked(
        &self,
        token: &mut LockToken<'_, VmObjectChildListLockClass>,
        child: &VmObject,
    ) -> bool {
        self.assert_canary();
        // SAFETY: Per `# Safety`, `token` witnesses the singleton `VmObject::ChildListLock`
        // guarding `self.children_list_len`.
        debug_assert!(*unsafe { self.children_list_len.get(token) } > 0);
        // SAFETY: Per `# Safety`, `token` witnesses exclusive ownership of the singleton
        // `VmObject::ChildListLock` guarding `self.children_list`, and `self` is pinned in place
        // on the kernel heap (see `VmObject`'s `# Invariants`).
        let list = unsafe { self.children_list.get_pinned_mut_locked(token) };
        // SAFETY: Per `# Safety`, `child` is currently linked in `self`'s `children_list`.
        let erased = unsafe { list.erase(child) };
        debug_assert!(erased.is_some());
        // SAFETY: `token` witnesses exclusive ownership of the singleton `VmObject::ChildListLock`
        // guarding `self.children_list_len`.
        let len = unsafe { self.children_list_len.get_mut(token) };
        *len -= 1;
        *len == 0
    }

    /// Drops `c` from the child list without going through the full removal process.
    /// [`Self::remove_child`] is probably what you want here.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// - `token` witnesses exclusive ownership of the singleton `VmObject::ChildListLock`
    ///   (obtained from [`VmObject::child_list_lock`], not another
    ///   `KMutex<VmObjectChildListLockClass, _>` instance).
    /// - `c` is currently linked in `self`'s `children_list`.
    pub(super) unsafe fn drop_child_locked(
        &self,
        token: &mut LockToken<'_, VmObjectChildListLockClass>,
        c: &VmObject,
    ) {
        // SAFETY: Forwarded from `# Safety`.
        let _ = unsafe { self.drop_child_and_check_empty_locked(token, c) };
    }

    /// Acquires `CHILD_OBSERVER_LOCK` and notifies `self`'s child observer (if any) that `self`
    /// reached zero children.
    ///
    /// Must be called without holding `VmObject::ChildListLock` or any lock ordered after
    /// `VmObject::ChildObserverLock` (including any VMO object lock).
    fn notify_zero_children(&self) {
        ksync::lock!(let observer_guard = self.child_observer_lock().lock());

        // Signal the dispatcher that there are no more child VMOs.
        // SAFETY: `observer_guard` holds the singleton `CHILD_OBSERVER_LOCK` guarding
        // `self.child_observer`.
        let observer = *unsafe { self.child_observer.get(observer_guard.token()) };
        if !observer.is_null() {
            // SAFETY: By `VmObject::child_observer`'s safety invariant (enforced by
            // `set_child_observer`), any non-null `child_observer` remains valid and safe for
            // `OnZeroChild()` invocations while `CHILD_OBSERVER_LOCK` is held.
            unsafe {
                bindings::cpp_vm_object_child_observer_on_zero_child(observer);
            }
        }
    }

    /// Removes `child` from this VMO and notifies the child observer if the new child count is
    /// zero. `adopt` must hold `VmObject::ChildListLock`.
    ///
    /// Must be called without holding any lock ordered after `VmObject::ChildObserverLock`
    /// (including any VMO object lock), because this method acquires `CHILD_OBSERVER_LOCK` after
    /// releasing `ChildListLock`.
    ///
    /// # Safety
    ///
    /// `child` must currently be linked in `self`'s `children_list`.
    pub(super) unsafe fn remove_child(
        &self,
        child: &VmObject,
        adopt: Pin<&mut ksync::Adoptable<'_, VmObjectChildListLockClass, TrackedCriticalMutex>>,
    ) {
        // The observer may call back into this object so we must release the shared lock to
        // prevent any self-deadlock. We explicitly release the lock prior to acquiring the
        // `ChildObserverLock` as otherwise we have a lock ordering issue, since we already allow
        // the shared lock to be acquired whilst holding the `ChildObserverLock`.
        let zero_children = {
            ksync::lock!(let mut guard = self.child_list_lock().adopt(adopt));
            // SAFETY: `guard` exclusively holds the singleton `VmObject::ChildListLock`, and
            // `child` membership is forwarded from `# Safety`.
            unsafe { self.drop_child_and_check_empty_locked(guard.as_mut().token_mut(), child) }
        };
        if zero_children {
            self.notify_zero_children();
        }
    }

    /// Sets the child observer for the VMO.
    ///
    /// The associated `VmObjectDispatcher` will set an observer to notify user mode.
    ///
    /// # Safety
    ///
    /// `child_observer` must be null or point to a valid `VmObjectChildObserver` that remains live
    /// and safe for concurrent `OnZeroChild()` invocations under `ChildObserverLock` until cleared
    /// via `set_child_observer(core::ptr::null_mut())` or until `self` is destroyed.
    pub unsafe fn set_child_observer(&self, child_observer: *mut VmObjectChildObserver) {
        ksync::lock!(let mut guard = self.child_observer_lock().lock());
        // SAFETY: `guard` holds the singleton `CHILD_OBSERVER_LOCK` guarding
        // `self.child_observer`.
        *unsafe { self.child_observer.get_mut(guard.as_mut().token_mut()) } = child_observer;
    }

    /// Returns true if a child observer is currently registered on this VMO.
    pub fn is_child_observer_valid(&self) -> bool {
        ksync::lock!(let guard = self.child_observer_lock().lock());
        // SAFETY: `guard` holds the singleton `CHILD_OBSERVER_LOCK` guarding
        // `self.child_observer`.
        !(*unsafe { self.child_observer.get(guard.token()) }).is_null()
    }

    /// Returns the mapping cache policy of the VMO.
    pub fn get_mapping_cache_policy(&self) -> ArchMmuFlags {
        ksync::lock!(let guard = self.lock());
        // SAFETY: `guard` holds `self`'s own object lock.
        unsafe { self.get_mapping_cache_policy_locked(guard.token()) }
    }

    /// Returns the mapping cache policy of the VMO while its object lock is held.
    ///
    /// # Safety
    ///
    /// `token` must witness ownership of `self`'s own object lock (not another VMO's).
    ///
    /// # Safety-usable invariant
    ///
    /// The returned value satisfies `VmObject::cache_policy`'s safety invariant: it contains only
    /// bits within `ZX_CACHE_POLICY_MASK` and is authorized for `self`'s backing memory.
    #[inline]
    pub(super) unsafe fn get_mapping_cache_policy_locked(
        &self,
        token: &LockToken<'_, VmObjectLockClass>,
    ) -> ArchMmuFlags {
        // SAFETY: Per `# Safety`, `token` witnesses ownership of `self`'s own object lock guarding
        // `self.cache_policy`.
        *unsafe { self.cache_policy.get(token) }
    }

    /// Attempt to add a new mapping to the mapping list of this object. Can fail with
    /// `Status::NO_MEMORY`.
    ///
    /// # Safety
    ///
    /// - `token` must witness exclusive ownership of `self`'s own object lock (not another VMO's).
    /// - `mapping` must not already be in `self`'s mapping list.
    /// - The mapping tree retains a raw pointer to `mapping` until removed. The caller must ensure
    ///   that `mapping` remains pinned and live at its current address (and that its
    ///   `object_offset` does not change while linked) until removed via
    ///   [`Self::remove_mapping_locked`] if this call returns `Ok(())`.
    pub(super) unsafe fn add_mapping_locked(
        &self,
        token: &mut LockToken<'_, VmObjectLockClass>,
        mapping: &VmMapping,
    ) -> Result<(), Status> {
        self.assert_canary();
        // SAFETY: Per `# Safety`, `token` witnesses exclusive ownership of `self`'s own object lock
        // guarding `self.mapping_list`, and `self` is pinned in place on the kernel heap (see
        // `VmObject`'s `# Invariants`).
        let tree = unsafe { self.mapping_list.get_pinned_mut_locked(token) };
        // SAFETY: Per `# Safety`, `mapping` is not already in `self`'s mapping list and remains
        // pinned and live with stable `object_offset` until removed via `remove_mapping_locked`.
        if !unsafe { tree.insert(mapping) } {
            core::hint::cold_path();
            return Err(Status::NO_MEMORY);
        }
        // SAFETY: `token` witnesses exclusive ownership of `self`'s own object lock guarding
        // `self.mapping_list_len`.
        *unsafe { self.mapping_list_len.get_mut(token) } += 1;
        Ok(())
    }

    /// Removes `mapping` from this VMO's mapping list.
    ///
    /// # Panics
    ///
    /// Panics if `mapping` is not currently present in `self`'s mapping list.
    ///
    /// # Safety
    ///
    /// `token` must witness exclusive ownership of `self`'s own object lock (not another VMO's).
    pub(super) unsafe fn remove_mapping_locked(
        &self,
        token: &mut LockToken<'_, VmObjectLockClass>,
        mapping: &VmMapping,
    ) {
        self.assert_canary();
        // SAFETY: Per `# Safety`, `token` witnesses exclusive ownership of `self`'s own object lock
        // guarding `self.mapping_list`, and `self` is pinned in place on the kernel heap (see
        // `VmObject`'s `# Invariants`).
        let tree = unsafe { self.mapping_list.get_pinned_mut_locked(token) };
        assert!(tree.erase(mapping), "mapping must be in mapping_list");
        // SAFETY: `token` witnesses exclusive ownership of `self`'s own object lock guarding
        // `self.mapping_list_len`.
        let len = unsafe { self.mapping_list_len.get_mut(token) };
        debug_assert!(*len > 0);
        *len -= 1;
    }

    /// Sets the value returned by `user_id()`. May only be called once.
    #[inline]
    pub fn set_user_id(&self, user_id: u64) {
        self.assert_canary();
        debug_assert!(self.user_id.load() == 0);
        self.user_id.store(user_id);
    }

    /// Returns a user ID associated with this VMO, or zero.
    ///
    /// Used to hold a zircon koid for dispatcher-wrapped VMOs.
    #[inline]
    pub fn user_id(&self) -> u64 {
        self.assert_canary();
        self.user_id.load()
    }

    /// Returns the number of children of the VMO.
    pub fn num_children(&self) -> u32 {
        self.assert_canary();
        ksync::lock!(let guard = self.child_list_lock().lock());
        // SAFETY: `guard` holds the singleton `VmObject::ChildListLock` guarding
        // `self.children_list_len`.
        *unsafe { self.children_list_len.get(guard.token()) }
    }

    /// Returns the number of mappings of the VMO.
    pub fn num_mappings(&self) -> u32 {
        self.assert_canary();
        ksync::lock!(let guard = self.lock());
        // SAFETY: `guard` holds `self`'s own object lock.
        unsafe { self.num_mappings_locked(guard.token()) }
    }

    /// Returns the number of mappings of the VMO while holding the VMO lock.
    ///
    /// # Safety
    ///
    /// `token` must witness ownership of `self`'s own object lock (not another VMO's).
    #[inline]
    pub(super) unsafe fn num_mappings_locked(
        &self,
        token: &LockToken<'_, VmObjectLockClass>,
    ) -> u32 {
        // SAFETY: Per `# Safety`, `token` witnesses ownership of `self`'s own object lock guarding
        // `self.mapping_list_len`.
        *unsafe { self.mapping_list_len.get(token) }
    }

    /// Returns true if this VMO is mapped into any `VmAspace` whose `is_user()` returns true.
    pub fn is_mapped_by_user(&self) -> bool {
        self.assert_canary();
        ksync::lock!(let guard = self.lock());
        // SAFETY: `guard` holds `self`'s own object lock guarding `self.mapping_list`.
        let tree = unsafe { self.mapping_list.get(guard.token()) };
        for mapping in tree.iter() {
            if mapping.aspace().is_user() {
                return true;
            }
        }
        false
    }

    /// Returns an estimate of the number of unique `VmAspace`s that this object is mapped into.
    pub fn share_count(&self) -> u32 {
        self.assert_canary();

        ksync::lock!(let guard = self.lock());
        // SAFETY: `guard` holds `self`'s own object lock guarding `self.mapping_list_len`.
        let mapping_list_len = *unsafe { self.mapping_list_len.get(guard.token()) };
        if mapping_list_len < 2 {
            return 1;
        }
        // SAFETY: `guard` holds `self`'s own object lock.
        unsafe { self.share_count_many_locked(guard.token(), mapping_list_len) }
    }

    /// Out-of-line slow path of [`Self::share_count`] for VMOs with `mapping_list_len >= 2`,
    /// keeping the 512-byte bucket buffer off the stack/SafeStack on the common 0/1-mapping path.
    ///
    /// # Safety
    ///
    /// `token` must witness ownership of `self`'s own object lock (not another VMO's).
    #[inline(never)]
    unsafe fn share_count_many_locked(
        &self,
        token: &LockToken<'_, VmObjectLockClass>,
        mapping_list_len: u32,
    ) -> u32 {
        // Find the number of unique VmAspaces that we're mapped into.
        // Use this buffer to hold VmAspace pointers.
        const ASPACE_BUCKETS: usize = 64;
        let mut aspaces = [0usize; ASPACE_BUCKETS];
        let mut num_aspaces: usize = 0; // Unique aspaces we've seen
        // SAFETY: Per `# Safety`, `token` witnesses ownership of `self`'s own object lock guarding
        // `self.mapping_list`.
        let tree = unsafe { self.mapping_list.get(token) };
        // `num_mappings` is the number of mappings we've visited.
        for (num_mappings, m) in (0_u32..).zip(tree.iter()) {
            let aspace = RefPtr::as_ptr(m.aspace()).addr();
            // Simple O(n^2) scan over the seen unique aspaces.
            let mut found = false;
            for &seen in aspaces.iter().take(num_aspaces) {
                if seen == aspace {
                    found = true;
                    break;
                }
            }
            if !found {
                if num_aspaces < ASPACE_BUCKETS {
                    aspaces[num_aspaces] = aspace;
                    num_aspaces += 1;
                } else {
                    core::hint::cold_path();
                    // Maxed out the buffer (`num_aspaces == ASPACE_BUCKETS`, so at least
                    // `ASPACE_BUCKETS` mappings have already been visited). Estimate the remaining
                    // number of aspaces.
                    let visited = num_mappings.max(ASPACE_BUCKETS as u32) as u64;
                    num_aspaces +=
                        // The number of mappings we haven't visited yet
                        (mapping_list_len.saturating_sub(num_mappings) as u64
                            // Scaled down by the ratio of unique aspaces we've seen so far.
                            * (ASPACE_BUCKETS as u64)
                            / visited) as usize;
                    break;
                }
            }
        }
        let num_aspaces = num_aspaces as u32;
        debug_assert!(
            num_aspaces <= mapping_list_len,
            "num_aspaces {} should be <= mapping_list_len {}",
            num_aspaces,
            mapping_list_len,
        );

        // Note: This could be cached while the set of mappings doesn't change, or updated when
        // adding/removing a mapping in an aspace not yet seen.
        num_aspaces
    }

    /// If this VMO has any mappings, returns the maximal `(min_offset, max_offset)` range spanning
    /// all the mappings.
    pub fn get_maximal_mapped_range(&self) -> Option<(u64, u64)> {
        self.assert_canary();

        ksync::lock!(let guard = self.lock());
        // SAFETY: `guard` holds `self`'s own object lock guarding `self.mapping_list_len`.
        if *unsafe { self.mapping_list_len.get(guard.token()) } == 0 {
            core::hint::cold_path();
            return None;
        }

        // SAFETY: `guard` holds `self`'s own object lock guarding `self.mapping_list`.
        let tree = unsafe { self.mapping_list.get(guard.token()) };
        let first_mapping =
            tree.begin().get().expect("non-empty mapping_list must have a first mapping");
        let min_mapped = first_mapping.object_offset();

        let mut subtree_max = None;
        let mut leaf_max = None;
        let _ = tree.walk(
            |state| {
                subtree_max = Some(state.max_offset);
                Err(Status::STOP)
            },
            |state, _first, _last| {
                leaf_max = Some(state.max_offset);
                Err(Status::STOP)
            },
        );

        Some((
            min_mapped,
            subtree_max.or(leaf_max).expect("non-empty mapping_list walk must visit root"),
        ))
    }

    /// Applies the specified operation to all mappings in `[offset, offset + len)`. The provided
    /// `offset` and `len` must both be page aligned and `len` must be non-zero.
    ///
    /// # Safety
    ///
    /// - `token` must witness ownership of `self`'s own object lock (not another VMO's).
    /// - `len != 0`, `offset` and `len` are page aligned, and `offset + len` does not overflow.
    /// - The caller must uphold the `# Safety` contract of the corresponding `VmMapping` operation
    ///   (`aspace_unmap_locked_object` for `Unmap`/`UnmapZeroPage`/`UnmapAndHarvest`, or
    ///   `aspace_remove_write_locked_object` for `RemoveWrite`) for every mapping of `self`
    ///   intersecting `[offset, offset + len)`.
    pub(super) unsafe fn range_change_update_mappings_locked(
        &self,
        token: &LockToken<'_, VmObjectLockClass>,
        offset: u64,
        len: u64,
        op: RangeChangeOp,
    ) {
        self.assert_canary();
        self.lock_ref().raw_mutex().assert_held();
        debug_assert!(len != 0);
        debug_assert!(page::is_page_rounded(offset as usize));
        debug_assert!(page::is_page_rounded(len as usize));

        let last_offset = offset + len;

        // SAFETY: Per `# Safety`, `token` witnesses ownership of `self`'s own object lock guarding
        // `self.mapping_list`.
        let tree = unsafe { self.mapping_list.get(token) };
        let _ = tree.walk(
            |state| {
                // If maximum offset of the subtree is below the start of our range, skip it.
                if state.max_offset <= offset {
                    return Err(Status::NEXT);
                }
                // If the minimum offset of the subtree is above the end of our range then we are
                // done.
                if last_offset <= state.min_offset {
                    return Err(Status::STOP);
                }
                // Otherwise descend into the subtree.
                Ok(())
            },
            |state, mut first, mut last| {
                // Before even iterating this leaf node check if anything is in range.
                if state.max_offset <= offset {
                    return Err(Status::NEXT);
                }
                if last_offset <= state.min_offset {
                    return Err(Status::STOP);
                }
                last.next();
                while first != last {
                    // Node might be a viable candidate, perform the range update. The mapping will
                    // itself check for the precise intersection, if any, first and so it would be
                    // duplicate work to precisely check for overlap here.
                    // SAFETY: By `MappingTree::walk`'s `# Safety-usable invariant`, every cursor
                    // in the inclusive `[first, last]` leaf range is valid (`is_valid() == true`),
                    // and `first != last` (after `last.next()`) ensures `first` has not yet
                    // advanced past the original `last`.
                    let m = unsafe { first.get_unchecked() };
                    match op {
                        RangeChangeOp::Unmap => {
                            // SAFETY: Forwarded from `# Safety`; `m` is in `self`'s mapping list,
                            // `offset` and `len` are page aligned, and `token` witnesses `self`'s
                            // object lock.
                            unsafe {
                                m.aspace_unmap_locked_object(
                                    token,
                                    offset,
                                    len,
                                    UnmapOptions::empty(),
                                );
                            }
                        }
                        RangeChangeOp::UnmapZeroPage => {
                            // SAFETY: Forwarded from `# Safety`; `m` is in `self`'s mapping list,
                            // `offset` and `len` are page aligned, `token` witnesses `self`'s
                            // object lock, and any mappings in the range only map the shared zero
                            // page.
                            unsafe {
                                m.aspace_unmap_locked_object(
                                    token,
                                    offset,
                                    len,
                                    UnmapOptions::ONLY_HAS_ZERO_PAGES,
                                );
                            }
                        }
                        RangeChangeOp::UnmapAndHarvest => {
                            // SAFETY: Forwarded from `# Safety`; `m` is in `self`'s mapping list,
                            // `offset` and `len` are page aligned, `token` witnesses `self`'s
                            // object lock, and any mapped pages in the range are valid PMM-managed
                            // `VmPage`s eligible for `PageQueues::mark_accessed`.
                            unsafe {
                                m.aspace_unmap_locked_object(
                                    token,
                                    offset,
                                    len,
                                    UnmapOptions::HARVEST,
                                );
                            }
                        }
                        RangeChangeOp::RemoveWrite => {
                            // SAFETY: Forwarded from `# Safety`; `m` is in `self`'s mapping list,
                            // `offset` and `len` are page aligned, `token` witnesses `self`'s
                            // object lock, and write permission may be removed from the range.
                            unsafe {
                                m.aspace_remove_write_locked_object(token, offset, len);
                            }
                        }
                        RangeChangeOp::DebugUnpin => {
                            core::hint::cold_path();
                            m.aspace_debug_unpin_locked_object(token, offset, len);
                        }
                    }
                    first.next();
                }
                Err(Status::NEXT)
            },
        );
    }

    /// Performs the requested cache op against a physical address range. The requested physical
    /// range must be accessible via the physmap.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// - Architectural CPU and cache feature initialization has completed (guaranteed for any live
    ///   physmap-backed VMO after early boot).
    /// - `[pa, pa + len)` is a valid, mapped, physmap-accessible physical memory range (`len > 0`,
    ///   `is_physmap_phys_addr(pa)`) whose outward physmap range aligned to the architectural cache
    ///   line size (and for `CacheOpType::Invalidate`, the architectural cache writeback granule,
    ///   e.g. `CTR_EL0.CWG` up to 2 KiB on arm64) does not wrap around `usize` and remains mapped
    ///   in the kernel physmap for the duration of the call.
    /// - Performing `op` on that range is sound (in particular, `CacheOpType::Invalidate` may
    ///   discard dirty data across the entire outward cache writeback granule covering
    ///   `[pa, pa + len)`, so no concurrent Rust accesses or uncleaned kernel writes may share any
    ///   cache line in that granule).
    unsafe fn cache_op_phys(
        pa: PAddr,
        len: u64,
        op: CacheOpType,
        cm: &mut ArchVmICacheConsistencyManager,
    ) {
        debug_assert!(is_physmap_phys_addr(pa));
        debug_assert!(len > 0);
        let len = usize::try_from(len).expect("cache_op_phys len exceeds usize::MAX");

        let va: *const u8 = paddr_to_physmap_ptr(pa);

        match op {
            CacheOpType::Invalidate => {
                // SAFETY: Per `# Safety`, early feature init has completed, the outward cache
                // writeback granule covering `[va, va + len)` does not wrap and remains mapped in
                // the kernel physmap, and discarding dirty data in that granule is sound.
                unsafe {
                    arch_ops::invalidate_cache_range(va, len);
                }
            }
            CacheOpType::Clean => {
                // SAFETY: Per `# Safety`, early feature init has completed, and the outward
                // cache-line-aligned range covering `[va, va + len)` does not wrap and remains
                // mapped in the kernel physmap.
                unsafe {
                    arch_ops::clean_cache_range(va, len);
                }
            }
            CacheOpType::CleanInvalidate => {
                // SAFETY: Per `# Safety`, early feature init has completed, and the outward
                // cache-line-aligned range covering `[va, va + len)` does not wrap and remains
                // mapped in the kernel physmap.
                unsafe {
                    arch_ops::clean_invalidate_cache_range(va, len);
                }
            }
            CacheOpType::Sync => {
                // SAFETY: Per `# Safety`, early feature init has completed, and the outward
                // cache-line-aligned range covering `[va, va + len)` does not wrap and remains
                // mapped in the kernel physmap.
                unsafe {
                    cm.sync_addr(va, len);
                }
            }
        }
    }
}

macro_rules! dispatch_vmo_interface {
    ($self:expr, $method:ident ( $($arg:expr),* $(,)? )) => {
        if let Some(paged) = $self.as_paged() {
            paged.$method($($arg),*)
        } else {
            core::hint::cold_path();
            // SAFETY: `self.as_paged()` returned `None`, so `!self.is_paged()`.
            unsafe { $self.as_physical_unchecked() }.$method($($arg),*)
        }
    };
}

macro_rules! dispatch_vmo_paged_only {
    ($self:expr, $method:ident ( $($arg:expr),* $(,)? ), $default:expr) => {
        if let Some(paged) = $self.as_paged() {
            paged.$method($($arg),*)
        } else {
            core::hint::cold_path();
            $default
        }
    };
}

// SAFETY: `VmObject` only delegates every `VmObjectInterface` method to the enclosing
// `VmObjectPaged` or `VmObjectPhysical` (or returns `VmObjectPhysical`'s exact default on the
// `!is_paged()` path), upholding every contract on `VmObjectInterface`.
unsafe impl sealed::Sealed for VmObject {}

impl VmObjectInterface for VmObject {
    #[inline]
    fn vmo(&self) -> &VmObject {
        self
    }

    #[inline]
    fn lock_ref(&self) -> &VmObjectMutex {
        dispatch_vmo_interface!(self, lock_ref())
    }

    #[inline]
    unsafe fn size_locked(&self, token: &LockToken<'_, VmObjectLockClass>) -> u64 {
        if let Some(paged) = self.as_paged() {
            // SAFETY: Forwarded from `# Safety`; `token` witnesses ownership of `self`'s own VMO
            // lock.
            unsafe { paged.size_locked(token) }
        } else {
            core::hint::cold_path();
            // SAFETY: `self.as_paged()` returned `None`, so `!self.is_paged()`, and `token`
            // witnesses ownership of `self`'s own VMO lock per `# Safety`.
            unsafe { self.as_physical_unchecked().size_locked(token) }
        }
    }

    #[inline]
    fn size(&self) -> u64 {
        dispatch_vmo_interface!(self, size())
    }

    #[inline]
    fn is_resizable(&self) -> bool {
        dispatch_vmo_paged_only!(self, is_resizable(), false)
    }

    #[inline]
    fn is_discardable(&self) -> bool {
        dispatch_vmo_paged_only!(self, is_discardable(), false)
    }

    #[inline]
    fn is_contiguous(&self) -> bool {
        dispatch_vmo_paged_only!(self, is_contiguous(), true)
    }

    #[inline]
    fn is_stream_compatible(&self) -> bool {
        dispatch_vmo_paged_only!(self, is_stream_compatible(), false)
    }

    #[inline]
    fn is_user_pager_backed(&self) -> bool {
        dispatch_vmo_paged_only!(self, is_user_pager_backed(), false)
    }

    #[inline]
    fn is_dirty_tracked(&self) -> bool {
        dispatch_vmo_paged_only!(self, is_dirty_tracked(), false)
    }

    #[inline]
    fn resize(&self, size: u64) -> Result<(), Status> {
        dispatch_vmo_paged_only!(self, resize(size), Err(Status::NOT_SUPPORTED))
    }

    #[inline]
    fn commit_range(&self, offset: u64, len: u64) -> Result<(), Status> {
        dispatch_vmo_paged_only!(self, commit_range(offset, len), Err(Status::NOT_SUPPORTED))
    }

    #[inline]
    fn commit_range_pinned(&self, offset: u64, len: u64, write: bool) -> Result<(), Status> {
        dispatch_vmo_interface!(self, commit_range_pinned(offset, len, write))
    }

    #[inline]
    fn prefetch_range(&self, offset: u64, len: u64) -> Result<(), Status> {
        dispatch_vmo_interface!(self, prefetch_range(offset, len))
    }

    #[inline]
    fn decommit_range(&self, offset: u64, len: u64) -> Result<(), Status> {
        dispatch_vmo_paged_only!(self, decommit_range(offset, len), Err(Status::NOT_SUPPORTED))
    }

    #[inline]
    fn zero_range(&self, offset: u64, len: u64) -> Result<(), Status> {
        dispatch_vmo_paged_only!(self, zero_range(offset, len), Err(Status::NOT_SUPPORTED))
    }

    #[inline]
    fn zero_range_untracked(&self, offset: u64, len: u64) -> Result<(), Status> {
        dispatch_vmo_paged_only!(
            self,
            zero_range_untracked(offset, len),
            Err(Status::NOT_SUPPORTED)
        )
    }

    #[inline]
    fn unpin(&self, offset: u64, len: u64) {
        dispatch_vmo_paged_only!(self, unpin(offset, len), ())
    }

    #[inline]
    fn debug_is_range_pinned(&self, offset: u64, len: u64) -> bool {
        dispatch_vmo_paged_only!(self, debug_is_range_pinned(offset, len), true)
    }

    #[inline]
    fn try_lock_range(&self, offset: u64, len: u64) -> Result<(), Status> {
        dispatch_vmo_paged_only!(self, try_lock_range(offset, len), Err(Status::NOT_SUPPORTED))
    }

    #[inline]
    fn lock_range(&self, offset: u64, len: u64) -> Result<zx_vmo_lock_state_t, Status> {
        dispatch_vmo_paged_only!(self, lock_range(offset, len), Err(Status::NOT_SUPPORTED))
    }

    #[inline]
    fn unlock_range(&self, offset: u64, len: u64) -> Result<(), Status> {
        dispatch_vmo_paged_only!(self, unlock_range(offset, len), Err(Status::NOT_SUPPORTED))
    }

    #[inline]
    fn read<'a>(
        &self,
        offset: u64,
        data: &'a mut [MaybeUninit<u8>],
    ) -> Result<&'a mut [u8], Status> {
        dispatch_vmo_paged_only!(self, read(offset, data), Err(Status::NOT_SUPPORTED))
    }

    #[inline]
    fn write(&self, offset: u64, data: &[u8]) -> Result<(), Status> {
        dispatch_vmo_paged_only!(self, write(offset, data), Err(Status::NOT_SUPPORTED))
    }

    #[inline]
    fn read_user_bytes(
        &self,
        buffer: UserOutPtr<u8>,
        offset: u64,
        size: usize,
        options: VmObjectReadWriteOptions,
    ) -> (Result<(), Status>, usize) {
        dispatch_vmo_paged_only!(
            self,
            read_user_bytes(buffer, offset, size, options),
            (Err(Status::NOT_SUPPORTED), 0)
        )
    }

    #[inline]
    fn write_user_bytes(
        &self,
        buffer: UserInPtr<u8>,
        offset: u64,
        size: usize,
        options: VmObjectReadWriteOptions,
        on_bytes_transferred: Option<&mut dyn FnMut(u64, usize)>,
    ) -> (Result<(), Status>, usize) {
        dispatch_vmo_paged_only!(
            self,
            write_user_bytes(buffer, offset, size, options, on_bytes_transferred),
            (Err(Status::NOT_SUPPORTED), 0)
        )
    }

    #[inline]
    fn lookup_pages(
        &self,
        offset: u64,
        len: u64,
        lookup_fn: &mut dyn FnMut(u64, PAddr) -> Status,
    ) -> Result<(), Status> {
        dispatch_vmo_interface!(self, lookup_pages(offset, len, lookup_fn))
    }

    #[inline]
    fn lookup_contiguous(&self, offset: u64, len: u64) -> Result<PAddr, Status> {
        dispatch_vmo_interface!(self, lookup_contiguous(offset, len))
    }

    #[inline]
    fn take_pages(
        &self,
        offset: u64,
        len: u64,
        pages: Pin<&mut VmPageSpliceList>,
    ) -> Result<(), Status> {
        dispatch_vmo_paged_only!(self, take_pages(offset, len, pages), Err(Status::NOT_SUPPORTED))
    }

    #[inline]
    fn supply_pages(
        &self,
        offset: u64,
        len: u64,
        pages: Pin<&mut VmPageSpliceList>,
        options: SupplyOptions,
    ) -> Result<(), Status> {
        dispatch_vmo_paged_only!(
            self,
            supply_pages(offset, len, pages, options),
            Err(Status::NOT_SUPPORTED)
        )
    }

    #[inline]
    fn fail_page_requests(
        &self,
        offset: u64,
        len: u64,
        error_status: Status,
    ) -> Result<(), Status> {
        dispatch_vmo_paged_only!(
            self,
            fail_page_requests(offset, len, error_status),
            Err(Status::NOT_SUPPORTED)
        )
    }

    #[inline]
    fn dirty_pages(&self, offset: u64, len: u64) -> Result<(), Status> {
        dispatch_vmo_paged_only!(self, dirty_pages(offset, len), Err(Status::NOT_SUPPORTED))
    }

    #[inline]
    fn enumerate_dirty_ranges_raw(
        &self,
        offset: u64,
        len: u64,
        dirty_range_fn: &mut dyn FnMut(u64, u64, bool) -> Result<(), Status>,
    ) -> Result<(), Status> {
        dispatch_vmo_paged_only!(
            self,
            enumerate_dirty_ranges_raw(offset, len, dirty_range_fn),
            Err(Status::NOT_SUPPORTED)
        )
    }

    #[inline]
    fn query_pager_vmo_stats(&self, reset: bool) -> Result<zx_pager_vmo_stats_t, Status> {
        dispatch_vmo_paged_only!(self, query_pager_vmo_stats(reset), Err(Status::NOT_SUPPORTED))
    }

    #[inline]
    fn writeback_begin(&self, offset: u64, len: u64, is_zero_range: bool) -> Result<(), Status> {
        dispatch_vmo_paged_only!(
            self,
            writeback_begin(offset, len, is_zero_range),
            Err(Status::NOT_SUPPORTED)
        )
    }

    #[inline]
    fn writeback_end(&self, offset: u64, len: u64) -> Result<(), Status> {
        dispatch_vmo_paged_only!(self, writeback_end(offset, len), Err(Status::NOT_SUPPORTED))
    }

    #[inline]
    fn hint_range(&self, offset: u64, len: u64, hint: EvictionHint) -> Result<(), Status> {
        dispatch_vmo_paged_only!(self, hint_range(offset, len, hint), Ok(()))
    }

    #[inline]
    fn commit_high_priority_pages(&self, offset: u64, len: u64) {
        dispatch_vmo_paged_only!(self, commit_high_priority_pages(offset, len), ())
    }

    #[inline]
    fn set_user_stream_size(&self, ssm: Option<RefPtr<StreamSizeManager>>) {
        dispatch_vmo_paged_only!(self, set_user_stream_size(ssm), ())
    }

    #[inline]
    fn parent_user_id(&self) -> u64 {
        dispatch_vmo_interface!(self, parent_user_id())
    }

    #[inline]
    fn debug_lookup_depth(&self) -> u32 {
        dispatch_vmo_paged_only!(self, debug_lookup_depth(), 0)
    }

    #[inline]
    fn dump(&self, depth: u32, verbose: bool) {
        dispatch_vmo_interface!(self, dump(depth, verbose))
    }

    #[inline]
    fn cache_op(&self, offset: u64, len: u64, op: CacheOpType) -> Result<(), Status> {
        dispatch_vmo_paged_only!(self, cache_op(offset, len, op), Err(Status::NOT_SUPPORTED))
    }

    #[inline]
    unsafe fn set_mapping_cache_policy(&self, cache_policy: ArchMmuFlags) -> Result<(), Status> {
        if let Some(paged) = self.as_paged() {
            // SAFETY: Forwarded from caller.
            unsafe { paged.set_mapping_cache_policy(cache_policy) }
        } else {
            core::hint::cold_path();
            // SAFETY: `self.as_paged()` returned `None`, so `!self.is_paged()`, and the
            // `set_mapping_cache_policy` safety contract is forwarded from the caller.
            unsafe { self.as_physical_unchecked().set_mapping_cache_policy(cache_policy) }
        }
    }

    #[inline]
    fn create_clone(
        &self,
        resizable: Resizability,
        snapshot_type: SnapshotType,
        offset: u64,
        size: u64,
        copy_name: bool,
    ) -> Result<RefPtr<VmObject>, Status> {
        dispatch_vmo_paged_only!(
            self,
            create_clone(resizable, snapshot_type, offset, size, copy_name),
            Err(Status::NOT_SUPPORTED)
        )
    }

    #[inline]
    fn create_child_slice(
        &self,
        offset: u64,
        size: u64,
        copy_name: bool,
    ) -> Result<RefPtr<VmObject>, Status> {
        dispatch_vmo_interface!(self, create_child_slice(offset, size, copy_name))
    }

    #[inline]
    fn create_child_reference(
        &self,
        resizable: Resizability,
        offset: u64,
        size: u64,
        copy_name: bool,
    ) -> Result<(RefPtr<VmObject>, bool), Status> {
        dispatch_vmo_paged_only!(
            self,
            create_child_reference(resizable, offset, size, copy_name),
            Err(Status::NOT_SUPPORTED)
        )
    }

    #[inline]
    fn child_type(&self) -> ChildType {
        dispatch_vmo_interface!(self, child_type())
    }

    #[inline]
    fn heap_allocation_bytes(&self) -> usize {
        dispatch_vmo_paged_only!(self, heap_allocation_bytes(), 0)
    }

    #[inline]
    fn reclamation_event_count(&self) -> u64 {
        dispatch_vmo_paged_only!(self, reclamation_event_count(), 0)
    }

    #[inline]
    unsafe fn get_page(
        &self,
        offset: u64,
        pf_flags: u32,
        page_request: Option<Pin<&MultiPageRequest>>,
    ) -> Result<(VmPagePtr, PAddr), Status> {
        // SAFETY: Forwarded from caller.
        unsafe {
            dispatch_vmo_paged_only!(
                self,
                get_page(offset, pf_flags, page_request),
                Err(Status::NOT_SUPPORTED)
            )
        }
    }

    #[inline]
    fn get_page_blocking(&self, offset: u64, pf_flags: u32) -> Result<(VmPagePtr, PAddr), Status> {
        dispatch_vmo_paged_only!(
            self,
            get_page_blocking(offset, pf_flags),
            Err(Status::NOT_SUPPORTED)
        )
    }

    #[inline]
    fn detach_source(&self) {
        dispatch_vmo_paged_only!(self, detach_source(), ())
    }

    #[inline]
    fn get_page_source_koid(&self) -> Option<zx_koid_t> {
        dispatch_vmo_paged_only!(self, get_page_source_koid(), None)
    }

    #[inline]
    fn get_attributed_memory_in_range(&self, offset: u64, len: u64) -> AttributionCounts {
        dispatch_vmo_paged_only!(
            self,
            get_attributed_memory_in_range(offset, len),
            AttributionCounts::zero()
        )
    }

    #[inline]
    fn get_attributed_memory_in_reference_owner(&self) -> AttributionCounts {
        dispatch_vmo_paged_only!(
            self,
            get_attributed_memory_in_reference_owner(),
            AttributionCounts::zero()
        )
    }

    #[inline]
    fn get_attributed_memory(&self) -> AttributionCounts {
        dispatch_vmo_paged_only!(self, get_attributed_memory(), AttributionCounts::zero())
    }
}

/// Kernel console `vm_object` command implementation.
#[cfg(console_enabled)]
mod console {
    use super::VmObjectInterface;
    use crate::console::{CMD_AVAIL_NORMAL, CmdArgs, static_command};
    use core::ffi::c_int;
    use kprint::kprintln;
    use zx_status::Status;

    // TODO(https://fxbug.dev/408878701): add option to dump by koid.
    /// Console command handler for `k vm_object`.
    ///
    /// # Safety
    ///
    /// - If `argc > 0` and `argv` is non-null, `argv` must be properly aligned for `CmdArgs`,
    ///   point to a single allocation of at least `argc` initialized `CmdArgs` entries whose total
    ///   size `(argc as usize) * size_of::<CmdArgs>() <= isize::MAX`, and `argv[..argc]` must not
    ///   be mutated for the duration of the call.
    /// - For the `dump` and `dump_pages` subcommands, `argv[2].arg_uint` must be the properly
    ///   aligned address of a live `VmObject` (aligned for its concrete enclosing subtype) whose
    ///   enclosing allocation provenance was exposed at construction and that remains live for the
    ///   duration of the call.
    unsafe extern "C" fn cmd_vm_object(argc: c_int, argv: *const CmdArgs, _flags: u32) -> c_int {
        if argc <= 0 || argv.is_null() {
            return Status::INTERNAL.into_raw();
        }
        // SAFETY: Caller guarantees `argv` is non-null, properly aligned, and points to a single
        // immutable allocation of `argc` initialized `CmdArgs` entries whose byte length does not
        // exceed `isize::MAX`.
        let args = unsafe { core::slice::from_raw_parts(argv, argc as usize) };
        let cmd_name = args[0].as_str();
        let usage_msg = || -> c_int {
            kprintln!("usage:");
            kprintln!("{:s} dump <address>", cmd_name);
            kprintln!("{:s} dump_pages <address>", cmd_name);
            Status::INTERNAL.into_raw()
        };

        if args.len() < 2 {
            kprintln!("not enough arguments");
            return usage_msg();
        }

        let subcmd = args[1].as_str();
        if subcmd == "dump" {
            if args.len() < 3 {
                kprintln!("not enough arguments");
                return usage_msg();
            }

            let o =
                core::ptr::with_exposed_provenance::<super::VmObject>(args[2].arg_uint as usize);

            if o.is_null() || !o.is_aligned() {
                kprintln!("invalid address");
                return usage_msg();
            }

            // SAFETY: `o` is non-null and aligned (checked above), and the caller of
            // `cmd_vm_object` guarantees it is the address of a live `VmObject` (see `# Safety`).
            unsafe { (*o).dump(0, false) };
        } else if subcmd == "dump_pages" {
            if args.len() < 3 {
                kprintln!("not enough arguments");
                return usage_msg();
            }

            let o =
                core::ptr::with_exposed_provenance::<super::VmObject>(args[2].arg_uint as usize);

            if o.is_null() || !o.is_aligned() {
                kprintln!("invalid address");
                return usage_msg();
            }

            // SAFETY: `o` is non-null and aligned (checked above), and the caller of
            // `cmd_vm_object` guarantees it is the address of a live `VmObject` (see `# Safety`).
            unsafe { (*o).dump(0, true) };
        } else {
            kprintln!("unknown command");
            return usage_msg();
        }

        zx_status::sys::ZX_OK
    }

    static_command!(
        VM_OBJECT,
        c"vm_object".as_ptr(),
        c"vm object debug commands".as_ptr(),
        cmd_vm_object,
        CMD_AVAIL_NORMAL
    );
}

impl HasRefCount for VmObject {
    #[inline]
    fn ref_count(&self) -> &fbl::RefCounted {
        &self.ref_count
    }
}

// SAFETY: `allocate` always fails (`Err(AllocError)`), so standalone `VmObject`s are never
// allocated. `VmObject` dispatches destruction directly to `VmObjectPaged::recycle` (when
// `is_paged()`) or `VmObjectPhysical::recycle` (otherwise). `ptr` may only carry provenance for
// the `VmObject` base subobject (e.g., when it came from `RefPtr::from_ref`, which carries
// read-only provenance on `Freeze` bytes such as `canary`, `options`, and struct padding, and
// spatial bounds of `size_of::<VmObject>()`). Reading `is_paged()` ends its short-lived shared
// borrow before recovering the enclosing allocation's exposed provenance and delegating to the
// subtype's `recycle`, allowing `VmObjectPaged::recycle` (C++ `delete`) or
// `VmObjectPhysical::recycle` (Rust `free_exposed`) to soundly destroy and deallocate the
// enclosing object even under cross-language LTO.
unsafe impl Recyclable for VmObject {
    /// Deletes the enclosing `VmObjectPaged` or `VmObjectPhysical`. This must stay equivalent to
    /// `VmObjectPaged::recycle` (and the plain `delete` done by C++ `fbl::RefPtr<VmObjectPaged>`)
    /// and `VmObjectPhysical::recycle`, which destroy the concrete type directly. Kept out of line
    /// so that the (cold) last-reference path does not bloat every `RefPtr<VmObject>` release
    /// site, in Rust or (via cross-language LTO) in C++.
    ///
    /// # Safety
    ///
    /// See [`Recyclable::recycle`]: the final strong reference count on `ptr` was just dropped,
    /// `ptr` points to a live, initialized `VmObject` allocated on the kernel heap as the offset-0
    /// base subobject of a `VmObjectPaged` or `VmObjectPhysical`, and any concurrent accesses
    /// prior to subtype destructor unlinking (such as `ALL_VMOS` enumeration or child list updates
    /// under `ChildListLock`) use only shared references and synchronized interior-mutable fields
    /// without mutating immutable fields (`options`, `canary`).
    #[cold]
    #[inline(never)]
    unsafe fn recycle(ptr: NonNull<Self>) {
        // SAFETY: Caller guarantees the final strong reference count on `ptr` was just dropped,
        // `ptr` points to a live, initialized `VmObject` base subobject, and no concurrent access
        // mutates `options` or holds a mutable borrow. The short-lived shared borrow ends before
        // subtype teardown begins.
        let is_paged = unsafe { ptr.as_ref().is_paged() };
        if is_paged {
            let paged = NonNull::<VmObjectPaged>::with_exposed_provenance(ptr.addr());
            // SAFETY: `is_paged` is true, so `paged` points to the enclosing live `VmObjectPaged`
            // whose last reference was just dropped, with full enclosing allocation provenance.
            unsafe { VmObjectPaged::recycle(paged) };
        } else {
            let physical = NonNull::<VmObjectPhysical>::with_exposed_provenance(ptr.addr());
            // SAFETY: `is_paged` is false, so `physical` points to the enclosing live
            // `VmObjectPhysical` whose last reference was just dropped, with full enclosing
            // allocation provenance.
            unsafe { VmObjectPhysical::recycle(physical) };
        }
    }

    fn allocate(_value: Self) -> Result<NonNull<Self>, AllocError> {
        Err(AllocError)
    }
}

/// Recycles a `VmObject` whose last reference has been dropped (`VmObject::fbl_recycle`).
///
/// # Safety
///
/// `vmo` must be non-null, properly aligned for its concrete enclosing subtype (`VmObjectPaged` or
/// `VmObjectPhysical`), and point to the offset-0 `VmObject` base subobject of a live
/// heap-allocated VMO whose final strong reference count was just dropped (any remaining
/// concurrent accesses before destructor unlinking use only shared references and synchronized
/// interior-mutable fields without mutating `options` or `canary`).
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `zircon/kernel/vm/vm_object.cc`.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_vm_object_recycle(vmo: *mut VmObject) {
    // SAFETY: Per `# Safety`, `vmo` is non-null.
    let ptr = unsafe { NonNull::new_unchecked(vmo) };
    // SAFETY: Forwarded from `# Safety`; `<VmObject as Recyclable>::recycle` dispatches directly
    // to `VmObjectPaged::recycle` or `VmObjectPhysical::recycle`.
    unsafe { VmObject::recycle(ptr) };
}

/// Returns a raw pointer to `vmo`'s object lock (`VmObject::lock`).
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `zircon/kernel/vm/vm_object.cc`.
#[unsafe(no_mangle)]
#[expect(unused_attributes, reason = "emit LLVM inlinehint for cross-language ThinLTO")]
#[inline]
extern "C" fn rust_vm_object_lock(vmo: &VmObject) -> *mut VmObjectMutex {
    if let Some(paged) = vmo.as_paged() {
        paged.lock_raw()
    } else {
        core::hint::cold_path();
        // SAFETY: `vmo.as_paged()` returned `None`, so `!vmo.is_paged()`.
        unsafe { vmo.as_physical_unchecked() }.lock_raw()
    }
}

/// Returns `vmo`'s size in bytes (`VmObject::size`).
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `zircon/kernel/vm/vm_object.cc`.
#[unsafe(no_mangle)]
#[expect(unused_attributes, reason = "emit LLVM inlinehint for cross-language ThinLTO")]
#[inline]
extern "C" fn rust_vm_object_size(vmo: &VmObject) -> u64 {
    vmo.size()
}

/// Writes `vmo`'s attributed memory counts into `*out` (`VmObject::GetAttributedMemory`).
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `zircon/kernel/vm/vm_object.cc`.
#[unsafe(no_mangle)]
extern "C" fn rust_vm_object_get_attributed_memory(vmo: &VmObject, out: &mut AttributionCounts) {
    *out = vmo.get_attributed_memory();
}

/// Reads `len` bytes from `vmo` at `offset` into `ptr` (`VmObject::Read`).
///
/// # Safety
///
/// If `vmo.is_paged()`, `is_kernel_address(ptr.addr())`, and `[offset, offset + len)` passes
/// `VmObjectPaged::Read` range and cache-policy validation with `len > 0`, then `ptr` must be
/// valid for writing `len` bytes in kernel memory without aliasing `vmo`'s backing memory or
/// concurrent conflicting accesses for the duration of the call.
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `zircon/kernel/vm/vm_object.cc`.
#[unsafe(no_mangle)]
#[expect(unused_attributes, reason = "emit LLVM inlinehint for cross-language ThinLTO")]
#[inline]
unsafe extern "C" fn rust_vm_object_read(
    vmo: &VmObject,
    ptr: *mut MaybeUninit<u8>,
    offset: u64,
    len: usize,
) -> zx_status_t {
    let Some(paged) = vmo.as_paged() else {
        core::hint::cold_path();
        return Status::NOT_SUPPORTED.into_raw();
    };
    // SAFETY: Forwarded from `# Safety` to `VmObjectPaged::read_raw`.
    Status::result_into_raw(unsafe { paged.read_raw(ptr, offset, len) })
}

/// Writes `len` bytes from `ptr` into `vmo` at `offset` (`VmObject::Write`).
///
/// # Safety
///
/// If `vmo.is_paged()`, `is_kernel_address(ptr.addr())`, and `[offset, offset + len)` passes
/// `VmObjectPaged::Write` range and cache-policy validation with `len > 0`, then `ptr` must be
/// valid for reading `len` initialized bytes in kernel memory without concurrent conflicting
/// mutations for the duration of the call.
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `zircon/kernel/vm/vm_object.cc`.
#[unsafe(no_mangle)]
#[expect(unused_attributes, reason = "emit LLVM inlinehint for cross-language ThinLTO")]
#[inline]
unsafe extern "C" fn rust_vm_object_write(
    vmo: &VmObject,
    ptr: *const u8,
    offset: u64,
    len: usize,
) -> zx_status_t {
    let Some(paged) = vmo.as_paged() else {
        core::hint::cold_path();
        return Status::NOT_SUPPORTED.into_raw();
    };
    // SAFETY: Forwarded from `# Safety` to `VmObjectPaged::write_raw`.
    Status::result_into_raw(unsafe { paged.write_raw(ptr, offset, len) })
}

/// Returns true if `vmo` has a registered child observer (`VmObject::is_child_observer_valid`).
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `zircon/kernel/vm/vm_object.cc`.
#[unsafe(no_mangle)]
#[expect(unused_attributes, reason = "emit LLVM inlinehint for cross-language ThinLTO")]
#[inline]
extern "C" fn rust_vm_object_is_child_observer_valid(vmo: &VmObject) -> bool {
    vmo.is_child_observer_valid()
}

/// Cold out-of-line panic helper for invalid C++ `VmObject::RangeChangeOp` discriminants.
#[cold]
#[inline(never)]
fn unknown_range_change_op(op: c_int) -> ! {
    panic!("Unknown RangeChangeOp {}", op);
}

/// Converts a raw C++ `VmObject::RangeChangeOp` discriminant to [`RangeChangeOp`], panicking on an
/// unknown value.
#[inline]
fn range_change_op_from_raw(op: c_int) -> RangeChangeOp {
    match op {
        x if x == RangeChangeOp::Unmap as c_int => RangeChangeOp::Unmap,
        x if x == RangeChangeOp::UnmapZeroPage as c_int => RangeChangeOp::UnmapZeroPage,
        x if x == RangeChangeOp::UnmapAndHarvest as c_int => RangeChangeOp::UnmapAndHarvest,
        x if x == RangeChangeOp::RemoveWrite as c_int => RangeChangeOp::RemoveWrite,
        x if x == RangeChangeOp::DebugUnpin as c_int => RangeChangeOp::DebugUnpin,
        _ => unknown_range_change_op(op),
    }
}

/// Cold out-of-line panic helper for invalid C++ `VmObject::CacheOpType` discriminants.
#[cold]
#[inline(never)]
fn unknown_cache_op_type(op: c_int) -> ! {
    panic!("Unknown CacheOpType {}", op);
}

/// Converts a raw C++ `VmObject::CacheOpType` discriminant to [`CacheOpType`], panicking on an
/// unknown value.
#[inline]
fn cache_op_type_from_raw(op: c_int) -> CacheOpType {
    match op {
        x if x == CacheOpType::Invalidate as c_int => CacheOpType::Invalidate,
        x if x == CacheOpType::Clean as c_int => CacheOpType::Clean,
        x if x == CacheOpType::CleanInvalidate as c_int => CacheOpType::CleanInvalidate,
        x if x == CacheOpType::Sync as c_int => CacheOpType::Sync,
        _ => unknown_cache_op_type(op),
    }
}

/// Copies `vmo`'s null-terminated name into `out_name[..len]` (`VmObject::get_name`), initializing
/// all `len` bytes of `out_name` on return.
///
/// # Safety
///
/// If `len > 0`, `out_name` must be non-null and point to a single live allocation valid for reads
/// and writes of at least `len` bytes (`len <= isize::MAX as usize`) with no concurrent accesses
/// for the duration of the call.
///
/// # Safety-usable postcondition
///
/// Upon return, all `len` bytes of `out_name[..len]` are initialized (with `out_name[len - 1] == 0`
/// whenever `len > 0`).
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `zircon/kernel/vm/vm_object.cc`.
#[unsafe(no_mangle)]
#[expect(unused_attributes, reason = "emit LLVM inlinehint for cross-language ThinLTO")]
#[inline]
unsafe extern "C" fn rust_vm_object_get_name(
    vmo: &VmObject,
    out_name: *mut MaybeUninit<u8>,
    len: usize,
) {
    vmo.assert_canary();
    // SAFETY: Per `# Safety`, either `len == 0` or `out_name` points to a single live allocation
    // valid for reads and writes of `len <= isize::MAX` bytes with exclusive access.
    let buf = unsafe { zr::slice_from_raw_parts_mut(out_name, len) };
    ksync::lock!(let guard = vmo.lock());
    // SAFETY: `guard` holds `vmo`'s own object lock.
    unsafe {
        vmo.copy_stored_name_locked(buf, guard.token());
    }
}

/// Copies `vmo`'s null-terminated name into `out_name[..len]` while `vmo`'s object lock is held
/// (`VmObject::get_name_locked`), initializing all `len` bytes of `out_name` on return.
///
/// # Safety
///
/// - The calling thread must hold `vmo`'s own object lock (`vmo.lock_ref()`) with no active Rust
///   `&mut` borrow of `vmo.name`.
/// - If `len > 0`, `out_name` must be non-null and point to a single live allocation valid for
///   reads and writes of at least `len` bytes (`len <= isize::MAX as usize`) with no concurrent
///   accesses for the duration of the call.
///
/// # Safety-usable postcondition
///
/// Upon return, all `len` bytes of `out_name[..len]` are initialized (with `out_name[len - 1] == 0`
/// whenever `len > 0`).
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `zircon/kernel/vm/vm_object.cc`.
#[unsafe(no_mangle)]
#[expect(unused_attributes, reason = "emit LLVM inlinehint for cross-language ThinLTO")]
#[inline]
unsafe extern "C" fn rust_vm_object_get_name_locked(
    vmo: &VmObject,
    out_name: *mut MaybeUninit<u8>,
    len: usize,
) {
    vmo.assert_canary();
    // SAFETY: Per `# Safety`, either `len == 0` or `out_name` points to a single live allocation
    // valid for reads and writes of `len <= isize::MAX` bytes with exclusive access.
    let buf = unsafe { zr::slice_from_raw_parts_mut(out_name, len) };
    // SAFETY: Per `# Safety`, the calling thread holds `vmo`'s own object lock with no active
    // `&mut` borrow of `vmo.name`.
    let token = unsafe { LockToken::<VmObjectLockClass>::new() };
    // SAFETY: `token` witnesses `vmo`'s own object lock.
    unsafe {
        vmo.copy_stored_name_locked(buf, &token);
    }
}

/// Copies `src`'s name into `dst` while `src`'s object lock is held and `dst`'s name is
/// exclusively accessible (`VmObject::CopyNameLocked`).
///
/// # Safety
///
/// The calling thread must hold `src`'s own object lock (with no active Rust `&mut` borrow of
/// `src.name`) and have exclusive access to `dst.name` (either by holding `dst`'s own object lock
/// or because `dst` has not yet been published) with no overlapping Rust borrows of `dst.name`.
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `zircon/kernel/vm/vm_object.cc`.
#[unsafe(no_mangle)]
#[expect(unused_attributes, reason = "emit LLVM inlinehint for cross-language ThinLTO")]
#[inline]
unsafe extern "C" fn rust_vm_object_copy_name_locked(dst: &VmObject, src: &VmObject) {
    // SAFETY: Per `# Safety`, the calling thread holds `src`'s own object lock with no active
    // `&mut` borrow of `src.name`.
    let src_token = unsafe { LockToken::<VmObjectLockClass>::new() };
    // SAFETY: `src_token` witnesses `src`'s own object lock and per `# Safety` the calling thread
    // has exclusive access to `dst.name` with no overlapping borrows.
    unsafe {
        dst.copy_name_locked(src, &src_token);
    }
}

/// Returns `vmo`'s user ID (`VmObject::user_id`).
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `zircon/kernel/vm/vm_object.cc`.
#[unsafe(no_mangle)]
#[expect(unused_attributes, reason = "emit LLVM inlinehint for cross-language ThinLTO")]
#[inline]
extern "C" fn rust_vm_object_user_id(vmo: &VmObject) -> u64 {
    vmo.user_id()
}

/// Returns `vmo`'s parent user ID (`VmObject::parent_user_id`).
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `zircon/kernel/vm/vm_object.cc`.
#[unsafe(no_mangle)]
#[expect(unused_attributes, reason = "emit LLVM inlinehint for cross-language ThinLTO")]
#[inline]
extern "C" fn rust_vm_object_parent_user_id(vmo: &VmObject) -> u64 {
    vmo.parent_user_id()
}

/// Returns `vmo`'s debug lookup depth (`VmObject::DebugLookupDepth`).
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `zircon/kernel/vm/vm_object.cc`.
#[unsafe(no_mangle)]
#[expect(unused_attributes, reason = "emit LLVM inlinehint for cross-language ThinLTO")]
#[inline]
extern "C" fn rust_vm_object_debug_lookup_depth(vmo: &VmObject) -> u32 {
    vmo.debug_lookup_depth()
}

/// Returns `vmo`'s mapping cache policy while `vmo`'s object lock is held
/// (`VmObject::GetMappingCachePolicyLocked`).
///
/// # Safety
///
/// The calling thread must hold `vmo`'s own object lock (`vmo.lock_ref()`) with no active Rust
/// `&mut` borrow of `vmo.cache_policy`.
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `zircon/kernel/vm/vm_object.cc`.
#[unsafe(no_mangle)]
#[expect(unused_attributes, reason = "emit LLVM inlinehint for cross-language ThinLTO")]
#[inline]
unsafe extern "C" fn rust_vm_object_get_mapping_cache_policy_locked(
    vmo: &VmObject,
) -> ArchMmuFlags {
    // SAFETY: Per `# Safety`, the calling thread holds `vmo`'s own object lock with no active
    // `&mut` borrow of `vmo.cache_policy`.
    let token = unsafe { LockToken::<VmObjectLockClass>::new() };
    // SAFETY: `token` witnesses `vmo`'s own object lock.
    unsafe { vmo.get_mapping_cache_policy_locked(&token) }
}

/// Returns `vmo`'s child type (`VmObject::child_type`).
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `zircon/kernel/vm/vm_object.cc`.
#[unsafe(no_mangle)]
#[expect(unused_attributes, reason = "emit LLVM inlinehint for cross-language ThinLTO")]
#[inline]
extern "C" fn rust_vm_object_child_type(vmo: &VmObject) -> ChildType {
    vmo.child_type()
}

/// Returns the number of mappings of `vmo` (`VmObject::num_mappings`).
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `zircon/kernel/vm/vm_object.cc`.
#[unsafe(no_mangle)]
#[expect(unused_attributes, reason = "emit LLVM inlinehint for cross-language ThinLTO")]
#[inline]
extern "C" fn rust_vm_object_num_mappings(vmo: &VmObject) -> u32 {
    vmo.num_mappings()
}

/// Returns the number of mappings of `vmo` while `vmo`'s object lock is held
/// (`VmObject::num_mappings_locked`).
///
/// # Safety
///
/// The calling thread must hold `vmo`'s own object lock (`vmo.lock_ref()`) with no active Rust
/// `&mut` borrow of `vmo.mapping_list_len`.
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `zircon/kernel/vm/vm_object.cc`.
#[unsafe(no_mangle)]
#[expect(unused_attributes, reason = "emit LLVM inlinehint for cross-language ThinLTO")]
#[inline]
unsafe extern "C" fn rust_vm_object_num_mappings_locked(vmo: &VmObject) -> u32 {
    // SAFETY: Per `# Safety`, the calling thread holds `vmo`'s own object lock with no active
    // `&mut` borrow of `vmo.mapping_list_len`.
    let token = unsafe { LockToken::<VmObjectLockClass>::new() };
    // SAFETY: `token` witnesses `vmo`'s own object lock.
    unsafe { vmo.num_mappings_locked(&token) }
}

/// Returns true if `vmo` is mapped into any user `VmAspace` (`VmObject::IsMappedByUser`).
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `zircon/kernel/vm/vm_object.cc`.
#[unsafe(no_mangle)]
#[expect(unused_attributes, reason = "emit LLVM inlinehint for cross-language ThinLTO")]
#[inline]
extern "C" fn rust_vm_object_is_mapped_by_user(vmo: &VmObject) -> bool {
    vmo.is_mapped_by_user()
}

/// Returns an estimate of the number of unique `VmAspace`s `vmo` is mapped into
/// (`VmObject::share_count`).
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `zircon/kernel/vm/vm_object.cc`.
#[unsafe(no_mangle)]
#[expect(unused_attributes, reason = "emit LLVM inlinehint for cross-language ThinLTO")]
#[inline]
extern "C" fn rust_vm_object_share_count(vmo: &VmObject) -> u32 {
    vmo.share_count()
}

/// Adds `child` to `vmo`'s child list while `VmObject::ChildListLock` is held
/// (`VmObject::AddChildLocked`).
///
/// # Safety
///
/// The calling thread must hold the singleton `VmObject::ChildListLock` exclusively (with no
/// active Rust `&` or `&mut` borrows derived from another `ChildListLock` token), and `vmo` and
/// `child` must satisfy [`VmObject::add_child_locked`]'s `# Safety` contract.
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `zircon/kernel/vm/vm_object.cc`.
#[unsafe(no_mangle)]
#[expect(unused_attributes, reason = "emit LLVM inlinehint for cross-language ThinLTO")]
#[inline]
unsafe extern "C" fn rust_vm_object_add_child_locked(vmo: &VmObject, child: &VmObject) -> bool {
    // SAFETY: Per `# Safety`, the calling thread exclusively holds `VmObject::ChildListLock` with
    // no overlapping Rust borrows.
    let mut token = unsafe { LockToken::<VmObjectChildListLockClass>::new() };
    // SAFETY: `token` witnesses `VmObject::ChildListLock`, and all other preconditions are
    // forwarded from `# Safety`.
    unsafe { vmo.add_child_locked(&mut token, child) }
}

/// Unlinks `child` from `vmo`'s child list while `VmObject::ChildListLock` is held and returns
/// `true` if `vmo` now has zero children (first half of `VmObject::RemoveChild`).
///
/// # Safety
///
/// The calling thread must hold the singleton `VmObject::ChildListLock` exclusively (with no
/// active Rust `&` or `&mut` borrows derived from another `ChildListLock` token), and `child` must
/// currently be linked in `vmo`'s `children_list`.
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `zircon/kernel/vm/vm_object.cc`.
#[unsafe(no_mangle)]
#[expect(unused_attributes, reason = "emit LLVM inlinehint for cross-language ThinLTO")]
#[inline]
unsafe extern "C" fn rust_vm_object_drop_child_and_check_empty_locked(
    vmo: &VmObject,
    child: &VmObject,
) -> bool {
    // SAFETY: Per `# Safety`, the calling thread exclusively holds `VmObject::ChildListLock` with
    // no overlapping Rust borrows.
    let mut token = unsafe { LockToken::<VmObjectChildListLockClass>::new() };
    // SAFETY: `token` witnesses `VmObject::ChildListLock`, and `child` membership is forwarded
    // from `# Safety`.
    unsafe { vmo.drop_child_and_check_empty_locked(&mut token, child) }
}

/// Acquires `CHILD_OBSERVER_LOCK` and notifies `vmo`'s child observer (if any) that `vmo` reached
/// zero children (second half of `VmObject::RemoveChild`).
///
/// Callers must keep `vmo` alive (e.g. via an owning `RefPtr`) across this call after releasing
/// `ChildListLock`, and must not hold `ChildListLock` or any lock ordered after
/// `VmObject::ChildObserverLock`.
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `zircon/kernel/vm/vm_object.cc`.
#[unsafe(no_mangle)]
extern "C" fn rust_vm_object_notify_zero_children(vmo: &VmObject) {
    vmo.notify_zero_children();
}

/// Drops `c` from `vmo`'s child list while `VmObject::ChildListLock` is held
/// (`VmObject::DropChildLocked`).
///
/// # Safety
///
/// The calling thread must hold the singleton `VmObject::ChildListLock` exclusively (with no
/// active Rust `&` or `&mut` borrows derived from another `ChildListLock` token), and `c` must
/// currently be linked in `vmo`'s `children_list`.
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `zircon/kernel/vm/vm_object.cc`.
#[unsafe(no_mangle)]
#[expect(unused_attributes, reason = "emit LLVM inlinehint for cross-language ThinLTO")]
#[inline]
unsafe extern "C" fn rust_vm_object_drop_child_locked(vmo: &VmObject, c: &VmObject) {
    // SAFETY: Per `# Safety`, the calling thread exclusively holds `VmObject::ChildListLock` with
    // no overlapping Rust borrows.
    let mut token = unsafe { LockToken::<VmObjectChildListLockClass>::new() };
    // SAFETY: `token` witnesses `VmObject::ChildListLock`, and `c` membership is forwarded from
    // `# Safety`.
    unsafe {
        vmo.drop_child_locked(&mut token, c);
    }
}

/// Returns the number of children of `vmo` (`VmObject::num_children`).
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `zircon/kernel/vm/vm_object.cc`.
#[unsafe(no_mangle)]
#[expect(unused_attributes, reason = "emit LLVM inlinehint for cross-language ThinLTO")]
#[inline]
extern "C" fn rust_vm_object_num_children(vmo: &VmObject) -> u32 {
    vmo.num_children()
}

/// Queries the maximal mapped range of `vmo` (`VmObject::GetMaximalMappedRange`).
///
/// Returns `true` and writes `(min, max)` into `(*out_min, *out_max)` if `vmo` has any mappings;
/// otherwise returns `false`.
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `zircon/kernel/vm/vm_object.cc`.
#[unsafe(no_mangle)]
#[expect(unused_attributes, reason = "emit LLVM inlinehint for cross-language ThinLTO")]
#[inline]
extern "C" fn rust_vm_object_get_maximal_mapped_range(
    vmo: &VmObject,
    out_min: &mut u64,
    out_max: &mut u64,
) -> bool {
    if let Some((min_mapped, max_mapped)) = vmo.get_maximal_mapped_range() {
        *out_min = min_mapped;
        *out_max = max_mapped;
        true
    } else {
        core::hint::cold_path();
        false
    }
}

/// Applies range-change operation `op` to all mappings of `vmo` in `[offset, offset + len)` while
/// `vmo`'s object lock is held (`VmObject::RangeChangeUpdateMappingsLocked`).
///
/// # Safety
///
/// The calling thread must hold `vmo`'s own object lock (`vmo.lock_ref()`) with no active Rust
/// `&mut` borrow of `vmo.mapping_list` and uphold
/// [`VmObject::range_change_update_mappings_locked`]'s `# Safety` contract.
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `zircon/kernel/vm/vm_object.cc`.
// Keep out-of-line so ThinLTO does not inline the local `&token` borrow into recursive C++
// `VmObjectPaged::RangeChangeUpdateLocked` (which triggers SafeStack / stack-protector frames).
#[unsafe(no_mangle)]
#[inline(never)]
unsafe extern "C" fn rust_vm_object_range_change_update_mappings_locked(
    vmo: &VmObject,
    offset: u64,
    len: u64,
    op: c_int,
) {
    let op = range_change_op_from_raw(op);
    // SAFETY: Per `# Safety`, the calling thread holds `vmo`'s own object lock with no active
    // `&mut` borrow of `vmo.mapping_list`.
    let token = unsafe { LockToken::<VmObjectLockClass>::new() };
    // SAFETY: `token` witnesses `vmo`'s own object lock, and all range-change preconditions are
    // forwarded from `# Safety`.
    unsafe {
        vmo.range_change_update_mappings_locked(&token, offset, len, op);
    }
}

/// Performs cache maintenance operation `op` on physical range `[pa, pa + len)` via the physmap
/// (`VmObject::CacheOpPhys`).
///
/// # Safety
///
/// `[pa, pa + len)` and `op` must uphold [`VmObject::cache_op_phys`]'s `# Safety` contract.
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `zircon/kernel/vm/vm_object.cc` (`cm.rust_state()` points to the initialized per-arch
// `ArchVmICacheConsistencyManager` state matching `#[repr(transparent)]`).
#[unsafe(no_mangle)]
#[expect(unused_attributes, reason = "emit LLVM inlinehint for cross-language ThinLTO")]
#[inline]
unsafe extern "C" fn rust_vm_object_cache_op_phys(
    pa: PAddr,
    len: u64,
    op: c_int,
    cm: &mut ArchVmICacheConsistencyManager,
) {
    let op = cache_op_type_from_raw(op);
    // SAFETY: Forwarded from `# Safety`.
    unsafe {
        VmObject::cache_op_phys(pa, len, op, cm);
    }
}

pub use deferred_deleter::VmDeferredDeleter;

mod deferred_deleter {
    use super::{VmObject, bindings, field_align, field_size};
    use crate::ksync_kernel::TrackedCriticalMutex;
    use core::ffi::c_void;
    use core::marker::{PhantomData, PhantomPinned};
    use core::mem::{align_of, offset_of, size_of};
    use core::pin::Pin;
    use fbl::{RefPtr, SinglyLinkedList, SinglyLinkedListContainable, SinglyLinkedListNode};
    use ksync::{KMutex, LockClass, LockToken};
    use lazy_init::{LazyInit, NoCheck};
    use pin_init::pin_init;

    /// Lock class for the singleton [`VmDeferredDeleter`] lock.
    #[derive(Debug, Copy, Clone)]
    struct DeferredDeleteLockClass;

    ksync::declare_interned_string!(
        DEFERRED_DELETE_LOCK_STRING_REG,
        "VmDeferredDeleter::DeferredDeleteLock"
    );

    // SAFETY: `kernel.ld` places `KEEP(*(rust_lock_classes))` in writable `.data`;
    // `LockClassRegistration` matches `RustLockClassRegistrar`'s expected layout and alignment
    // (asserted in `lockdep`), with interior-mutable `state_storage` for C++ placement-new during
    // `call_constructors()`, and `DEFERRED_DELETE_LOCK_STRING_REG` is a `'static`
    // `InternedString`.
    #[unsafe(link_section = "rust_lock_classes")]
    #[used]
    static DEFERRED_DELETE_LOCK_REGISTRATION: ksync::LockClassRegistration =
        ksync::LockClassRegistration::with_flags(
            DEFERRED_DELETE_LOCK_STRING_REG,
            <DeferredDeleteLockClass as LockClass>::FLAGS,
        );

    impl LockClass for DeferredDeleteLockClass {
        const ID: *mut c_void = DEFERRED_DELETE_LOCK_REGISTRATION.get();
        const FLAGS: ksync::LockFlags =
            TrackedCriticalMutex::LOCK_FLAGS | ksync::LOCK_FLAGS_SINGLETON_LOCK;
    }

    /// Tag for the global deferred VMO delete list (`DeferredDeleterState`).
    ///
    /// # Invariants
    ///
    /// Private to `mod deferred_deleter` and used exclusively by the singleton
    /// `DEFERRED_DELETER.delete_list` (no other list may use `DeferredDeleteTag`, so
    /// `deferred_delete_state.in_container()` under `DEFERRED_DELETER.lock` proves membership in
    /// `DEFERRED_DELETER.delete_list`).
    struct DeferredDeleteTag;

    impl SinglyLinkedListContainable<VmObject, DeferredDeleteTag> for VmObject {
        #[inline]
        fn get_node(&self) -> &SinglyLinkedListNode<VmObject> {
            &self.deferred_deleter.deferred_delete_state
        }
    }

    /// Intrusive list wrapper for queued deferred VMO deletions.
    ///
    /// Intentionally exposes only `new`, `push_front`, and `pop_front` (omitting
    /// `SinglyLinkedList::front_mut`, which does not require `fbl::MutPtr` or `Pin`, as well as
    /// `clear`/`swap`), so `DeferredDeleterState` can never hand out aliasing `&mut VmObject`
    /// references or drop queued `RefPtr<VmObject>`s while holding `DEFERRED_DELETER.lock`.
    struct DeleteList(SinglyLinkedList<RefPtr<VmObject>, DeferredDeleteTag>);

    impl DeleteList {
        #[inline]
        const fn new() -> Self {
            Self(SinglyLinkedList::new())
        }

        #[inline]
        fn push_front(&mut self, vmo: RefPtr<VmObject>) {
            self.0.push_front(vmo);
        }

        #[inline]
        fn pop_front(&mut self) -> Option<RefPtr<VmObject>> {
            self.0.pop_front()
        }
    }

    /// Singleton state holding the global deferred VMO delete list, active-deletion flag, and
    /// guarding lock.
    ///
    /// # Invariants
    ///
    /// Only ever instantiated once in the singleton `DEFERRED_DELETER` static; no other
    /// `DeferredDeleterState` or `KMutex<DeferredDeleteLockClass, _>` instance may be created.
    #[ksync::guarded]
    struct DeferredDeleterState {
        /// Mutex that protects the global delete list.
        #[mutex(DeferredDeleteLockClass)]
        lock: KMutex<TrackedCriticalMutex>,

        /// VMOs queued for deferred deletion.
        // Safety invariant: Every entry owns a strong `RefPtr<VmObject>` to a live, pinned,
        // heap-allocated `VmObject`; `DeleteList` never exposes mutable element accessors
        // (`front_mut`).
        #[guarded_by(lock)]
        delete_list: DeleteList,

        /// True while a thread is draining `delete_list`.
        #[guarded_by(lock)]
        running_delete: bool,
    }

    // Compile-time check that every non-list field of `DeferredDeleterState` is `Sync`.
    const _: fn(&DeferredDeleterState) = |s| {
        fn assert_sync<T: Sync>(_: &T) {}
        let DeferredDeleterState { lock, delete_list: _, running_delete } = s;
        assert_sync(lock);
        assert_sync(running_delete);
    };

    // SAFETY: `DeferredDeleterState` is private to `mod deferred_deleter` and only constructed
    // once in `DEFERRED_DELETER`. Its `lock` and `running_delete` fields are `Sync` (asserted
    // above), and all accesses to `delete_list` (and to each queued `VmObject`'s
    // `deferred_delete_state` node) are serialized by acquiring `lock`. `DeleteList` never exposes
    // mutable element accessors (`front_mut`). Every `RefPtr<VmObject>` stored in `delete_list`
    // owns a reference count to a live, pinned, heap-allocated `VmObject` whose live-mutated
    // fields, along with those of its enclosing concrete subtype (`VmObjectPaged` /
    // `VmObjectPhysical`), are internally synchronized through locks or atomics, and whose final
    // destruction (`VmObject::recycle`) is safe to run on any thread.
    unsafe impl Sync for DeferredDeleterState {}

    /// Singleton state guarding deferred VMO deletion.
    ///
    /// # Invariants
    ///
    /// Initialized at `LK_INIT_LEVEL_EARLIEST` by `vm_deferred_deleter_init`, before SMP bringup
    /// or any `VmObject` / `VmDeferredDeleter` use.
    static DEFERRED_DELETER: LazyInit<DeferredDeleterState, NoCheck> = LazyInit::uninit();

    impl DeferredDeleterState {
        /// Returns a shared reference to the initialized deferred deleter singleton.
        ///
        /// # Safety
        ///
        /// The caller must ensure that `DEFERRED_DELETER` has been initialized (i.e. this call
        /// runs after `LK_INIT_LEVEL_EARLIEST` completes).
        #[inline]
        unsafe fn get() -> &'static Self {
            // SAFETY: Per `# Safety`, `DEFERRED_DELETER` has already been initialized at
            // `LK_INIT_LEVEL_EARLIEST` by `vm_deferred_deleter_init`.
            unsafe { DEFERRED_DELETER.get_unchecked() }
        }
    }

    const _: () = {
        fn initialize_deferred_deleter(_level: init::LkInitLevel) {
            let init = pin_init!(DeferredDeleterState {
                lock <- KMutex::init(),
                delete_list: DeleteList::new().into(),
                running_delete: false.into(),
            });
            // SAFETY: `vm_deferred_deleter_init` is unreachable outside this anonymous const block
            // and runs once on the boot CPU with interrupts disabled at `LK_INIT_LEVEL_EARLIEST`
            // (after `call_constructors()` registers `rust_lock_classes` and before SMP bringup or
            // any `VmObject` / deferred delete use), so initialization is strictly serialized
            // against all other accesses.
            let Ok(()) = unsafe { Pin::static_ref(&DEFERRED_DELETER).init_pin(init) };
        }

        init::lk_init_hook!(
            vm_deferred_deleter_init,
            initialize_deferred_deleter,
            init::LK_INIT_LEVEL_EARLIEST
        );
    };

    /// Helper for opting a `VmObject` into a deferred deletion strategy that allows for object
    /// chains to be deleted without causing unbounded recursion due to dropping `RefPtr`s in
    /// destructors.
    ///
    /// The layout matches `bindings::VmDeferredDeleter` (checked below), which is embedded in the
    /// C++ `VmObject` as `deferred_deleter_` with opaque storage initialized and destroyed by Rust
    /// via [`super::rust_vm_deferred_deleter_init`] and
    /// [`super::rust_vm_deferred_deleter_destroy`].
    // LINT.IfChange(VmDeferredDeleterLayout)
    #[repr(C)]
    pub struct VmDeferredDeleter {
        /// Intrusive list node linking the owning `VmObject` into `DEFERRED_DELETER.delete_list`,
        /// guarded by the singleton `DEFERRED_DELETER.lock`.
        // Safety invariant: All reads and writes to `deferred_delete_state` (including
        // `in_container()`) must occur while holding the singleton `DEFERRED_DELETER.lock`, except
        // initialization (`rust_vm_deferred_deleter_init` / `VmDeferredDeleter::new`) and
        // destruction (`rust_vm_deferred_deleter_destroy` / `VmDeferredDeleter` drop) when
        // exclusively owned and unlinked.
        deferred_delete_state: SinglyLinkedListNode<VmObject>,
        /// Intrusive links point to the owning `VmObject` while queued, so it must not move
        /// (`!Unpin` while keeping `VmDeferredDeleter` FFI-safe).
        _pin: PhantomData<PhantomPinned>,
    }
    // LINT.ThenChange(//zircon/kernel/vm/include/vm/vm_object.h:VmDeferredDeleterLayout)

    // Compile-time layout assertions against the C++ VmDeferredDeleter type via bindgen.
    zr::static_assert!(size_of::<VmDeferredDeleter>() == size_of::<bindings::VmDeferredDeleter>());
    zr::static_assert!(
        align_of::<VmDeferredDeleter>() == align_of::<bindings::VmDeferredDeleter>()
    );
    zr::static_assert!(offset_of!(VmDeferredDeleter, deferred_delete_state) == 0);
    zr::static_assert!(
        field_size(|d: &VmDeferredDeleter| &d.deferred_delete_state)
            == size_of::<VmDeferredDeleter>()
    );
    zr::static_assert!(
        field_align(|d: &VmDeferredDeleter| &d.deferred_delete_state)
            == align_of::<VmDeferredDeleter>()
    );

    impl VmDeferredDeleter {
        /// Creates an unlinked [`VmDeferredDeleter`] node.
        #[inline]
        pub(super) const fn new() -> Self {
            Self { deferred_delete_state: SinglyLinkedListNode::new(), _pin: PhantomData }
        }

        /// Returns true if the owning `VmObject` is currently queued in
        /// `DEFERRED_DELETER.delete_list`.
        ///
        /// # Safety
        ///
        /// The caller must ensure `_token` witnesses ownership of the singleton
        /// `DEFERRED_DELETER.lock` (not another `KMutex<DeferredDeleteLockClass, _>` instance).
        ///
        /// # Safety-usable invariant
        ///
        /// Because `DeferredDeleteTag` is private to `mod deferred_deleter` and used exclusively
        /// by `DEFERRED_DELETER.delete_list`, returning `true` guarantees
        /// `DEFERRED_DELETER.delete_list` holds a strong `RefPtr<VmObject>` to the owning VMO.
        #[inline]
        unsafe fn in_container_locked(
            &self,
            _token: &LockToken<'_, DeferredDeleteLockClass>,
        ) -> bool {
            self.deferred_delete_state.in_container()
        }

        /// Drops the `RefPtr` to the given `VmObject` by either placing it on the deferred delete
        /// list for another thread already running deferred delete to drop, or dropping it itself.
        ///
        /// This can be used to avoid unbounded recursion when dropping chained `RefPtr`s, as found
        /// in VMO parent refs. Acquires the deferred delete lock; must not be called with it held.
        pub fn do_deferred_delete(vmo: RefPtr<VmObject>) {
            // SAFETY: `vmo: RefPtr<VmObject>` points to a live, heap-allocated `VmObject` (its
            // existence guarantees post-`LK_INIT_LEVEL_HEAP` boot phase, strictly after
            // `LK_INIT_LEVEL_EARLIEST` initialized `DEFERRED_DELETER`).
            let state = unsafe { DeferredDeleterState::get() };
            ksync::lock!(let mut guard = state.lock_lock());
            // If a parent has multiple children then it's possible for a given object to already
            // be queued for deletion.
            // SAFETY: `guard` holds the singleton `DEFERRED_DELETER.lock`.
            if !unsafe { vmo.deferred_deleter.in_container_locked(guard.token()) } {
                guard.as_mut().delete_list_mut().push_front(vmo);
            } else {
                core::hint::cold_path();
                // By `in_container_locked`'s `# Safety-usable invariant`, `delete_list` holds a
                // distinct strong `RefPtr<VmObject>` while we hold `DEFERRED_DELETER.lock`, so
                // `vmo`'s reference count is at least 2 and `drop(vmo)` cannot destroy the VMO or
                // re-enter `do_deferred_delete` under the lock.
                drop(vmo);
            }
            if !*guard.running_delete() {
                *guard.as_mut().running_delete_mut() = true;
                while let Some(ptr) = guard.as_mut().delete_list_mut().pop_front() {
                    guard.as_mut().call_unlocked(|| drop(ptr));
                }
                *guard.as_mut().running_delete_mut() = false;
            }
        }

        /// Returns true if the owning `VmObject` is currently queued in
        /// `DEFERRED_DELETER.delete_list`.
        #[cfg(ktest)]
        pub(super) fn in_delete_list(&self) -> bool {
            // SAFETY: Kernel unit tests run after boot (`LK_INIT_LEVEL_EARLIEST` has completed).
            let state = unsafe { DeferredDeleterState::get() };
            ksync::lock!(let guard = state.lock_lock());
            // SAFETY: `guard` holds the singleton `DEFERRED_DELETER.lock`.
            unsafe { self.in_container_locked(guard.token()) }
        }

        /// Waits until no thread is actively draining `DEFERRED_DELETER.delete_list`.
        #[cfg(ktest)]
        pub(super) fn wait_for_idle() {
            // SAFETY: Kernel unit tests run after boot (`LK_INIT_LEVEL_EARLIEST` has completed).
            let state = unsafe { DeferredDeleterState::get() };
            ksync::lock!(let mut guard = state.lock_lock());
            while *guard.running_delete() {
                guard.as_mut().call_unlocked(crate::kernel::thread::r#yield);
            }
        }

        /// Assumes the active-deleter role (`running_delete = true`) so subsequent
        /// `do_deferred_delete` calls enqueue without draining until the returned guard is
        /// dropped, at which point all queued VMOs are drained cleanly.
        #[cfg(ktest)]
        pub(super) fn pause_draining() -> impl Drop {
            // SAFETY: Kernel unit tests run after boot (`LK_INIT_LEVEL_EARLIEST` has completed).
            let state = unsafe { DeferredDeleterState::get() };
            {
                ksync::lock!(let mut guard = state.lock_lock());
                while *guard.running_delete() {
                    guard.as_mut().call_unlocked(crate::kernel::thread::r#yield);
                }
                *guard.as_mut().running_delete_mut() = true;
            }
            zr::defer(move || {
                ksync::lock!(let mut guard = state.lock_lock());
                while let Some(ptr) = guard.as_mut().delete_list_mut().pop_front() {
                    guard.as_mut().call_unlocked(|| drop(ptr));
                }
                *guard.as_mut().running_delete_mut() = false;
            })
        }
    }
}

/// Initializes `*deleter` in place during `VmDeferredDeleter::VmDeferredDeleter`, leaving it
/// initialized and unlinked from the deferred delete list.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `deleter` is non-null, properly aligned for `VmDeferredDeleter`, and points to a single live
///   allocation of at least `size_of::<VmDeferredDeleter>()` bytes valid for writes to `*deleter`.
/// - `*deleter` is uninitialized and no other thread or reference accesses it for the duration of
///   this call.
/// - The allocation remains pinned at its address (never moved, overwritten, repurposed, or
///   deallocated) until [`rust_vm_deferred_deleter_destroy`] completes.
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `zircon/kernel/vm/vm_object.cc`.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_vm_deferred_deleter_init(deleter: *mut VmDeferredDeleter) {
    // SAFETY: Per `# Safety`, `deleter` is non-null, aligned, and points to a single live
    // allocation of at least `size_of::<VmDeferredDeleter>()` bytes exclusively write-valid for
    // `*deleter`, which remains pinned until `rust_vm_deferred_deleter_destroy` completes. Leaves
    // `*deleter` initialized and unlinked from the deferred delete list.
    unsafe {
        deleter.write(VmDeferredDeleter::new());
    }
}

/// Destroys `*deleter` in place during `VmDeferredDeleter::~VmDeferredDeleter`, leaving it dropped
/// and uninitialized.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `deleter` is non-null, properly aligned for `VmDeferredDeleter`, and points to a single live
///   allocation of at least `size_of::<VmDeferredDeleter>()` bytes valid for reads and writes of
///   `*deleter`, which was initialized by [`rust_vm_deferred_deleter_init`] and has not yet been
///   destroyed.
/// - `*deleter` is not linked in the deferred delete list, and the caller has exclusive teardown
///   access to `*deleter` with no concurrent readers or writers, and does not access or destroy it
///   again after this call returns.
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `zircon/kernel/vm/vm_object.cc`.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_vm_deferred_deleter_destroy(deleter: *mut VmDeferredDeleter) {
    // SAFETY: Per `# Safety`, `deleter` is non-null, aligned, and points to a single live
    // allocation of at least `size_of::<VmDeferredDeleter>()` bytes with an initialized,
    // exclusively-owned, read/write-valid `VmDeferredDeleter` that is no longer linked in the
    // deferred delete list. Drops `*deleter` in place, leaving its storage uninitialized.
    unsafe {
        core::ptr::drop_in_place(deleter);
    }
}

/// Adopts the reference count carried by `vmo` and drops it via
/// [`VmDeferredDeleter::do_deferred_delete`].
///
/// # Safety
///
/// The caller must ensure that:
///
/// - This call runs in blockable thread context with no spinlocks held, no active
///   `ChainLockTransaction` on the current CPU, and without holding
///   `VmDeferredDeleter::DeferredDeleteLock`.
/// - `vmo` upholds [`VmObject::from_raw`]'s `# Safety` contract (when non-null, aligned for its
///   concrete enclosing subtype, pointing to the offset-0 `VmObject` base subobject of a live,
///   heap-allocated `VmObjectPaged` or `VmObjectPhysical` with exposed enclosing allocation
///   provenance, transferring ownership of one already-adopted reference count).
///
/// # Panics
///
/// Panics if `vmo` is null.
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `zircon/kernel/vm/vm_object.cc`.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_vm_deferred_deleter_do_deferred_delete(vmo: *mut bindings::VmObject) {
    // SAFETY: Per `# Safety`, `vmo` satisfies `VmObject::from_raw`'s `# Safety` contract,
    // transferring ownership of one already-adopted reference count when non-null.
    let vmo = unsafe { VmObject::from_raw(vmo) }
        .expect("rust_vm_deferred_deleter_do_deferred_delete called with null VmObject");
    VmDeferredDeleter::do_deferred_delete(vmo);
}

/// Kernel unit tests for `VmObject`.
#[cfg(ktest)]
#[unittest::suite(name = "vm_object_tests")]
mod tests {
    use super::{
        ArchVmICacheConsistencyManager, CacheOpType, ChildType, RangeChangeOp, Resizability,
        SnapshotType, VmDeferredDeleter, VmObject, VmObjectInterface, VmObjectInterfaceExt,
        VmObjectPaged, VmObjectPhysical, VmObjectReadWriteOptions, bindings,
        rust_vm_deferred_deleter_do_deferred_delete, rust_vm_object_for_each,
        rust_vm_object_get_name, rust_vm_object_get_name_locked, rust_vm_object_read,
        rust_vm_object_write,
    };
    use crate::kernel::types::PAddr;
    use crate::ksync_kernel::CriticalMutexOrderedPolicy;
    use crate::object::{InitialMutability, VmObjectDispatcher};
    use crate::user_memory::UserMemory;
    use crate::vm::arch_vm_aspace::{
        ARCH_MMU_FLAG_PERM_READ, ARCH_MMU_FLAG_PERM_USER, ARCH_MMU_FLAG_PERM_WRITE,
        ARCH_MMU_FLAG_UNCACHED, ARCH_MMU_FLAG_UNCACHED_DEVICE,
    };
    use crate::vm::fault::flag as pf_flag;
    use crate::vm::pmm::{self, ALLOC_FLAG_ANY};
    use crate::vm::scanner::AutoVmScannerDisable;
    use crate::vm::vm_aspace::{Type as AspaceType, VmAspace};
    use core::mem::{DropGuard, MaybeUninit};
    use fbl::{HasRefCount, RefPtr};
    use page::SIZE as PAGE_SIZE_USIZE;
    use unittest::{
        assert_false, expect_eq, expect_err, expect_false, expect_ge, expect_le, expect_lt,
        expect_ok, expect_true, unwrap_ok, unwrap_some,
    };
    use zx_status::Status;
    use zx_types::{ZX_MAX_NAME_LEN, ZX_VMO_CHILD_SLICE, ZX_VMO_ZERO_CHILDREN};
    const PAGE_SIZE: u64 = PAGE_SIZE_USIZE as u64;

    /// Tests native `VmObject` accessors, `downcast_paged`, and `RefPtr::from_ref` lifecycle.
    #[test]
    fn vmo_native_fields_test() {
        let _scanner_disable = AutoVmScannerDisable::new();

        // Non-resizable paged VMO: also exercise `as_paged()` and recycling `VmObjectPaged`
        // through a `RefPtr::from_ref`-derived pointer.
        let paged = unwrap_ok!(VmObjectPaged::create(ALLOC_FLAG_ANY, 0, PAGE_SIZE));
        let paged_from_ref = RefPtr::from_ref(&*paged);
        expect_eq!(paged.ref_count().ref_count_debug(), 2);
        drop(paged);
        expect_eq!(paged_from_ref.ref_count().ref_count_debug(), 1);
        drop(paged_from_ref);

        let paged = unwrap_ok!(VmObjectPaged::create(ALLOC_FLAG_ANY, 0, PAGE_SIZE));
        let vmo = VmObjectPaged::into_vm_object(paged);
        expect_true!(vmo.is_paged());
        expect_true!(vmo.as_paged().is_some());
        expect_eq!(vmo.options(), VmObject::PAGED);
        vmo.assert_canary();
        expect_eq!(vmo.user_id(), 0);
        vmo.set_user_id(0x1234_5678);
        expect_eq!(vmo.user_id(), 0x1234_5678);
        expect_eq!(vmo.ref_count().ref_count_debug(), 1);
        {
            let cloned = vmo.clone();
            expect_eq!(vmo.ref_count().ref_count_debug(), 2);
            drop(cloned);
        }
        expect_eq!(vmo.ref_count().ref_count_debug(), 1);

        // Downcast paged VMO back to `RefPtr<VmObjectPaged>` and drop it cleanly.
        let downcast = unwrap_some!(VmObject::downcast_paged(vmo));
        expect_eq!(downcast.vmo().user_id(), 0x1234_5678);
        drop(downcast);

        // Resizable paged VMO: verify `options()` includes both `PAGED` and `RESIZABLE`, and
        // exercise recycling through a `RefPtr::from_ref`-derived pointer.
        let resizable =
            unwrap_ok!(VmObjectPaged::create(ALLOC_FLAG_ANY, VmObjectPaged::RESIZABLE, PAGE_SIZE));
        let vmo = VmObjectPaged::into_vm_object(resizable);
        expect_true!(vmo.is_paged());
        expect_eq!(vmo.options(), VmObject::PAGED | VmObjectPaged::RESIZABLE);
        let from_ref = RefPtr::from_ref(&*vmo);
        expect_eq!(vmo.ref_count().ref_count_debug(), 2);
        drop(vmo);
        expect_eq!(from_ref.ref_count().ref_count_debug(), 1);
        drop(from_ref);

        // Physical VMO: also exercise recycling through a `RefPtr::from_ref`-derived pointer.
        let (vm_page, pa) = unwrap_ok!(pmm::alloc_page(0));
        let _page_guard = DropGuard::new(vm_page, |page| {
            // SAFETY: `page` is a valid, exclusively owned, non-loaned PMM page allocated via
            // `alloc_page` above and not in any page queue (`VmObjectPhysical` does not take PMM
            // ownership or enqueue the page). `_page_guard` is declared before any
            // `VmObjectPhysical` created from `pa`, so LIFO drop order guarantees every physical
            // VMO is dropped before `page` is freed, even on early return.
            unsafe { pmm::free_page(page) };
        });
        let physical = unwrap_ok!(VmObjectPhysical::create(pa, PAGE_SIZE_USIZE));
        let physical_from_ref = RefPtr::from_ref(&*physical);
        expect_eq!(physical.ref_count().ref_count_debug(), 2);
        drop(physical);
        expect_eq!(physical_from_ref.ref_count().ref_count_debug(), 1);
        drop(physical_from_ref);

        let physical = unwrap_ok!(VmObjectPhysical::create(pa, PAGE_SIZE_USIZE));
        let vmo = VmObjectPhysical::into_vm_object(physical);
        expect_false!(vmo.is_paged());
        expect_eq!(vmo.options(), 0);
        vmo.assert_canary();
        expect_eq!(vmo.user_id(), 0);
        vmo.set_user_id(0x9abc_def0);
        expect_eq!(vmo.user_id(), 0x9abc_def0);
        expect_eq!(vmo.ref_count().ref_count_debug(), 1);
        expect_true!(vmo.as_physical().is_some());
        expect_true!(VmObject::downcast_paged(vmo).is_none());
    }

    /// Tests rounding sizes to page boundaries without overflowing.
    #[test]
    fn test_round_size() {
        unittest::expect_eq!(VmObject::round_size(0).unwrap(), 0);
        unittest::expect_eq!(VmObject::round_size(1).unwrap(), page::SIZE as u64);
        unittest::expect_eq!(VmObject::round_size(page::SIZE as u64).unwrap(), page::SIZE as u64);
        unittest::expect_eq!(
            VmObject::round_size(page::SIZE as u64 + 1).unwrap(),
            2 * page::SIZE as u64
        );
        unittest::expect_true!(VmObject::round_size(u64::MAX).is_err());
    }

    /// Tests querying size under the VMO object lock via `VmObjectInterface`.
    #[test]
    fn vmo_object_lock_size_test() {
        let _scanner_disable = AutoVmScannerDisable::new();
        let paged = unwrap_ok!(VmObjectPaged::create(ALLOC_FLAG_ANY, 0, PAGE_SIZE));
        let vmo = VmObjectPaged::into_vm_object(paged);
        ksync::lock!(let guard = vmo.lock());
        // SAFETY: `guard` holds `vmo`'s own VMO lock.
        expect_eq!(unsafe { vmo.size_locked(guard.token()) }, PAGE_SIZE);
        let _ = vmo.lock_ref();
    }

    /// Tests the size, child type and contiguous lookup of a physical VMO via `VmObject`.
    #[test]
    fn vmo_object_physical_lock_size_test() {
        let (vm_page, pa) = unwrap_ok!(pmm::alloc_page(0));
        let _page_guard = DropGuard::new(vm_page, |page| {
            // SAFETY: `page` was allocated via `alloc_page` above and declared before `vmo`, so
            // LIFO drop order guarantees `vmo` is dropped before `page` is freed.
            unsafe { pmm::free_page(page) };
        });
        let physical = unwrap_ok!(VmObjectPhysical::create(pa, PAGE_SIZE_USIZE));
        let vmo = VmObjectPhysical::into_vm_object(physical);
        {
            ksync::lock!(let guard = vmo.lock());
            // SAFETY: `guard` holds `vmo`'s own VMO lock.
            expect_eq!(unsafe { vmo.size_locked(guard.token()) }, PAGE_SIZE);
        }
        expect_eq!(vmo.size(), PAGE_SIZE);
        expect_true!(vmo.is_contiguous());
        expect_eq!(vmo.child_type(), ChildType::kNotChild);
        expect_true!(unwrap_ok!(vmo.lookup_contiguous(0, PAGE_SIZE)) == pa);
        expect_true!(
            vmo.lookup_contiguous(PAGE_SIZE, PAGE_SIZE).err() == Some(Status::OUT_OF_RANGE)
        );
    }

    /// Tests `VmObjectPhysical::create` and `create_child_slice` validation and inheritance.
    #[test]
    fn vm_object_physical_create_and_slice_test() {
        // `create` argument validation.
        expect_err!(VmObjectPhysical::create(PAddr(1), PAGE_SIZE_USIZE), Status::INVALID_ARGS);
        expect_err!(
            VmObjectPhysical::create(PAddr(PAGE_SIZE_USIZE), PAGE_SIZE_USIZE + 1),
            Status::INVALID_ARGS
        );
        expect_err!(VmObjectPhysical::create(PAddr(PAGE_SIZE_USIZE), 0), Status::INVALID_ARGS);
        expect_err!(
            VmObjectPhysical::create(PAddr(usize::MAX - PAGE_SIZE_USIZE + 1), 2 * PAGE_SIZE_USIZE),
            Status::INVALID_ARGS
        );

        // Two-page physical range (never mapped, so physical addresses are never accessed).
        let base = PAddr(4 * PAGE_SIZE_USIZE);
        let parent = unwrap_ok!(VmObjectPhysical::create(base, 2 * PAGE_SIZE_USIZE));
        expect_eq!(parent.vmo().get_mapping_cache_policy(), ARCH_MMU_FLAG_UNCACHED);
        expect_eq!(parent.child_type(), ChildType::kNotChild);
        expect_eq!(parent.parent_user_id(), 0);
        parent.vmo().set_user_id(0x4242);
        expect_ok!(parent.vmo().set_name(b"phys-parent"));
        // SAFETY: Neither `parent` nor any child slice created from it is ever mapped.
        expect_ok!(unsafe { parent.set_mapping_cache_policy(ARCH_MMU_FLAG_UNCACHED_DEVICE) });

        // `create_child_slice` argument validation and error precedence: alignment checks precede
        // `MAX_SIZE` (`OUT_OF_RANGE`), which in turn precedes `in_range` (`INVALID_ARGS`).
        expect_err!(parent.create_child_slice(1, PAGE_SIZE, false), Status::INVALID_ARGS);
        expect_err!(parent.create_child_slice(0, 1, false), Status::INVALID_ARGS);
        expect_err!(
            parent.create_child_slice(1, VmObject::MAX_SIZE + PAGE_SIZE, false),
            Status::INVALID_ARGS
        );
        expect_err!(
            parent.create_child_slice(0, VmObject::MAX_SIZE + 1, false),
            Status::INVALID_ARGS
        );
        expect_err!(
            parent.create_child_slice(0, VmObject::MAX_SIZE + PAGE_SIZE, false),
            Status::OUT_OF_RANGE
        );
        expect_err!(
            parent.create_child_slice(PAGE_SIZE, 2 * PAGE_SIZE, false),
            Status::INVALID_ARGS
        );
        expect_err!(parent.create_child_slice(3 * PAGE_SIZE, 0, false), Status::INVALID_ARGS);
        expect_err!(
            parent.create_child_slice(u64::MAX - PAGE_SIZE + 1, PAGE_SIZE, false),
            Status::INVALID_ARGS
        );

        // Non-zero offset slice with `copy_name = true` inherits cache policy, name, and user_id.
        let slice = unwrap_ok!(parent.create_child_slice(PAGE_SIZE, PAGE_SIZE, true));
        expect_false!(slice.is_paged());
        expect_eq!(slice.size(), PAGE_SIZE);
        expect_eq!(slice.child_type(), ChildType::kSlice);
        expect_eq!(slice.parent_user_id(), 0x4242);
        expect_eq!(slice.get_mapping_cache_policy(), ARCH_MMU_FLAG_UNCACHED_DEVICE);
        expect_eq!(parent.vmo().num_children(), 1);
        expect_true!(
            unwrap_ok!(slice.lookup_contiguous(0, PAGE_SIZE)) == PAddr(base.0 + PAGE_SIZE_USIZE)
        );
        let mut name_buf = [0u8; ZX_MAX_NAME_LEN];
        slice.get_name(&mut name_buf);
        expect_true!(&name_buf[..11] == b"phys-parent");
        expect_eq!(name_buf[11], 0);

        // Neither parent (has child) nor slice (has parent) may change cache policy.
        // SAFETY: Neither VMO is ever mapped; per `set_mapping_cache_policy`'s contract both calls
        // fail with `BAD_STATE` without modifying the cache policy.
        expect_err!(
            unsafe { parent.set_mapping_cache_policy(ARCH_MMU_FLAG_UNCACHED) },
            Status::BAD_STATE
        );
        // SAFETY: Neither VMO is ever mapped; per `set_mapping_cache_policy`'s contract both calls
        // fail with `BAD_STATE` without modifying the cache policy.
        expect_err!(
            unsafe { slice.set_mapping_cache_policy(ARCH_MMU_FLAG_UNCACHED) },
            Status::BAD_STATE
        );

        // Zero-length slice with `copy_name = false` leaves name empty.
        let empty_slice = unwrap_ok!(parent.create_child_slice(2 * PAGE_SIZE, 0, false));
        expect_eq!(empty_slice.size(), 0);
        expect_eq!(empty_slice.child_type(), ChildType::kSlice);
        expect_eq!(parent.vmo().num_children(), 2);
        let mut empty_name = [0xffu8; ZX_MAX_NAME_LEN];
        empty_slice.get_name(&mut empty_name);
        expect_eq!(empty_name[0], 0);

        drop(empty_slice);
        drop(slice);
        expect_eq!(parent.vmo().num_children(), 0);
        // Once all children are dropped, `parent` may change its cache policy again.
        // SAFETY: `parent` is never mapped.
        expect_ok!(unsafe { parent.set_mapping_cache_policy(ARCH_MMU_FLAG_UNCACHED) });
        expect_eq!(parent.vmo().get_mapping_cache_policy(), ARCH_MMU_FLAG_UNCACHED);

        // Top-of-address-space VMO (`base + size == 2^64`) and a zero-length slice at
        // `offset == size` exercise wrapping child-base calculation without overflow.
        let top = unwrap_ok!(VmObjectPhysical::create(
            PAddr(usize::MAX - PAGE_SIZE_USIZE + 1),
            PAGE_SIZE_USIZE
        ));
        let top_empty_slice = unwrap_ok!(top.create_child_slice(PAGE_SIZE, 0, false));
        expect_eq!(top_empty_slice.size(), 0);
        expect_eq!(top_empty_slice.child_type(), ChildType::kSlice);
        expect_err!(top_empty_slice.lookup_contiguous(0, PAGE_SIZE), Status::OUT_OF_RANGE);
        drop(top_empty_slice);
        drop(top);
    }

    /// Tests downcasting and recycling `RefPtr<VmObject>` created via `RefPtr::from_ref`.
    #[test]
    fn vmo_from_ref_downcast_and_recycle_test() {
        let _scanner_disable = AutoVmScannerDisable::new();

        // Paged VMO: form a `RefPtr<VmObject>` from `&VmObject`, map it and exercise commit and
        // decommit across `VmObject::range_change_update_mappings_locked`, drop the original, then
        // downcast.
        let paged = unwrap_ok!(VmObjectPaged::create(ALLOC_FLAG_ANY, 0, PAGE_SIZE));
        let from_ref_paged = fbl::RefPtr::from_ref(paged.vmo());
        {
            let aspace = unwrap_some!(VmAspace::create(AspaceType::User, b"vmo_from_ref"));
            let aspace = DropGuard::new(aspace, |aspace| {
                let _ = aspace.destroy();
            });
            let mapping =
                unwrap_ok!(unwrap_some!(aspace.root_vmar()).create_vm_mapping_no_overwrite(
                    0,
                    PAGE_SIZE_USIZE,
                    0,
                    0,
                    fbl::RefPtr::from_ref(paged.vmo()),
                    0,
                    ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_PERM_USER,
                ));
            unwrap_ok!(paged.commit_range(0, PAGE_SIZE));
            unwrap_ok!(paged.decommit_range(0, PAGE_SIZE));
            unwrap_ok!(mapping.mapping.destroy());
        }
        drop(paged);
        expect_true!(from_ref_paged.as_paged().is_some());
        expect_true!(from_ref_paged.as_physical().is_none());
        let downcast = unwrap_some!(VmObject::downcast_paged(from_ref_paged));
        expect_eq!(downcast.size(), PAGE_SIZE);
        drop(downcast);

        // Physical VMO: form a `RefPtr<VmObject>` from `&VmObject`, drop the original so the last
        // reference recycles through `VmObject::recycle` -> `VmObjectPhysical::recycle` ->
        // `free_exposed`.
        let (vm_page, pa) = unwrap_ok!(pmm::alloc_page(0));
        let _page_guard = DropGuard::new(vm_page, |page| {
            // SAFETY: `page` was allocated via `alloc_page` above and declared before `physical`
            // and `from_ref_phys`, so LIFO drop order guarantees the physical VMO is dropped
            // before `page` is freed.
            unsafe { pmm::free_page(page) };
        });
        let physical = unwrap_ok!(VmObjectPhysical::create(pa, PAGE_SIZE_USIZE));
        let from_ref_phys = fbl::RefPtr::from_ref(physical.vmo());
        drop(physical);
        expect_true!(from_ref_phys.as_paged().is_none());
        expect_true!(from_ref_phys.as_physical().is_some());
        expect_eq!(from_ref_phys.size(), PAGE_SIZE);
        expect_true!(unwrap_ok!(from_ref_phys.lookup_contiguous(0, PAGE_SIZE)) == pa);
        let mut name_buf = [0u8; 8];
        from_ref_phys.get_name(&mut name_buf);
        expect_true!(VmObject::downcast_paged(from_ref_phys).is_none());
    }

    /// Tests non-final, duplicate, narrowed-provenance, FFI, and chained deferred deletes.
    #[test]
    fn vmo_deferred_delete_test() {
        let _scanner_disable = AutoVmScannerDisable::new();
        // Delete twice to check that a completed deferred delete leaves the deleter reusable.
        let parent = unwrap_ok!(VmObjectPaged::create(ALLOC_FLAG_ANY, 0, PAGE_SIZE));
        for _ in 0..2 {
            let child = unwrap_ok!(parent.create_child_slice(0, PAGE_SIZE, false));
            expect_eq!(parent.vmo().num_children(), 1);
            let extra = child.clone();
            VmDeferredDeleter::do_deferred_delete(extra);
            expect_eq!(parent.vmo().num_children(), 1);
            VmDeferredDeleter::do_deferred_delete(child);
            VmDeferredDeleter::wait_for_idle();
            expect_eq!(parent.vmo().num_children(), 0);
        }

        // Exercise duplicate queueing (the `in_container` `else` branch) by assuming the
        // active-deleter role cleanly and draining all queued VMOs before clearing
        // `running_delete`.
        {
            let dup = VmObjectPaged::into_vm_object(unwrap_ok!(VmObjectPaged::create(
                ALLOC_FLAG_ANY,
                0,
                PAGE_SIZE,
            )));
            let v1 = dup.clone();
            let v2 = dup.clone();
            let v3 = dup.clone();
            expect_eq!(dup.ref_count().ref_count_debug(), 4);

            let drain = VmDeferredDeleter::pause_draining();

            // First call enqueues `dup` without draining because `running_delete` is true.
            VmDeferredDeleter::do_deferred_delete(v1);
            expect_true!(dup.deferred_deleter.in_delete_list());
            expect_eq!(dup.ref_count().ref_count_debug(), 4);

            // Second call sees `dup` already in `delete_list` and drops `v2` immediately.
            VmDeferredDeleter::do_deferred_delete(v2);
            expect_true!(dup.deferred_deleter.in_delete_list());
            expect_eq!(dup.ref_count().ref_count_debug(), 3);

            // Third call exercises the FFI trampoline hitting the same already-queued branch.
            // SAFETY: Running in blockable test thread context with no spinlocks,
            // `ChainLockTransaction`, or `DeferredDeleteLock` held. `VmObject::into_raw` returns
            // a non-null pointer aligned for `VmObjectPaged` carrying full enclosing C++-heap
            // allocation provenance and transfers ownership of `v3`'s already-adopted reference
            // count.
            unsafe {
                rust_vm_deferred_deleter_do_deferred_delete(VmObject::into_raw(v3));
            }
            expect_true!(dup.deferred_deleter.in_delete_list());
            expect_eq!(dup.ref_count().ref_count_debug(), 2);

            // Drain pops and drops the queued ref, leaving only `dup` unlinked.
            drop(drain);
            expect_false!(dup.deferred_deleter.in_delete_list());
            expect_eq!(dup.ref_count().ref_count_debug(), 1);
        }

        // Drop a narrowed-provenance `RefPtr::from_ref` as the final reference to exercise
        // enclosing allocation provenance recovery through `do_deferred_delete`.
        let from_ref = fbl::RefPtr::from_ref(parent.vmo());
        drop(parent);
        VmDeferredDeleter::do_deferred_delete(from_ref);

        // Also drop a narrowed-provenance `RefPtr::from_ref` as the final reference through the
        // C++ FFI trampoline `rust_vm_deferred_deleter_do_deferred_delete`.
        let ffi_vmo = unwrap_ok!(VmObjectPaged::create(ALLOC_FLAG_ANY, 0, PAGE_SIZE));
        let ffi_from_ref = fbl::RefPtr::from_ref(ffi_vmo.vmo());
        drop(ffi_vmo);
        // SAFETY: Running in blockable test thread context with no spinlocks,
        // `ChainLockTransaction`, or `DeferredDeleteLock` held. `VmObject::into_raw` recovers
        // full enclosing C++-heap `VmObjectPaged` allocation provenance and transfers ownership of
        // `ffi_from_ref`'s final already-adopted reference count to
        // `rust_vm_deferred_deleter_do_deferred_delete`.
        unsafe {
            rust_vm_deferred_deleter_do_deferred_delete(VmObject::into_raw(ffi_from_ref));
        }

        // Multi-level paged slice chain (`paged_root -> paged_child -> paged_grandchild`): keep
        // each parent alive while deleting its descendant via `do_deferred_delete` so C++
        // `VmObjectPaged::RehomeChildrenOnDestroy` upgrades `parent_` and re-enters C++
        // `VmDeferredDeleter::DoDeferredDelete` while `running_delete` is true.
        {
            let paged_root = unwrap_ok!(VmObjectPaged::create(ALLOC_FLAG_ANY, 0, PAGE_SIZE));
            let paged_child = unwrap_ok!(paged_root.create_child_slice(0, PAGE_SIZE, false));
            let paged_grandchild = unwrap_ok!(paged_child.create_child_slice(0, PAGE_SIZE, false));
            expect_eq!(paged_root.vmo().num_children(), 1);
            expect_eq!(paged_child.num_children(), 1);
            VmDeferredDeleter::do_deferred_delete(paged_grandchild);
            VmDeferredDeleter::wait_for_idle();
            expect_eq!(paged_child.num_children(), 0);
            VmDeferredDeleter::do_deferred_delete(paged_child);
            VmDeferredDeleter::wait_for_idle();
            expect_eq!(paged_root.vmo().num_children(), 0);
            VmDeferredDeleter::do_deferred_delete(VmObjectPaged::into_vm_object(paged_root));
        }

        // Cascading final deletion of a multi-level physical slice chain
        // (`root -> child -> grandchild`), where each physical slice holds a strong `RefPtr` to
        // its parent and exercises `VmObjectPhysical::recycle` ->
        // `VmDeferredDeleter::do_deferred_delete`.
        let (vm_page, pa) = unwrap_ok!(pmm::alloc_page(0));
        let _page_guard = DropGuard::new(vm_page, |page| {
            // SAFETY: `page` was allocated via `alloc_page` above, declared before the VMOs, and
            // `wait_for_idle` below guarantees all queued physical slices have been destroyed
            // before freeing.
            unsafe { pmm::free_page(page) };
        });
        let root = unwrap_ok!(VmObjectPhysical::create(pa, PAGE_SIZE_USIZE));
        let child = unwrap_ok!(root.create_child_slice(0, PAGE_SIZE, false));
        let grandchild = unwrap_ok!(child.create_child_slice(0, PAGE_SIZE, false));
        expect_eq!(root.vmo().num_children(), 1);
        expect_eq!(child.num_children(), 1);
        expect_eq!(root.ref_count().ref_count_debug(), 2);
        expect_eq!(child.ref_count().ref_count_debug(), 2);
        drop(root);
        drop(child);
        VmDeferredDeleter::do_deferred_delete(grandchild);
        VmDeferredDeleter::wait_for_idle();
    }

    /// Tests that `read_user` respects `TRIM_LENGTH` when straddling the end of a VMO.
    #[test]
    fn vmo_read_user_trim_length_test() {
        let _scanner_disable = AutoVmScannerDisable::new();

        let vmo = unwrap_ok!(VmObjectPaged::create(ALLOC_FLAG_ANY, 0, PAGE_SIZE));
        unwrap_ok!(vmo.commit_range(0, PAGE_SIZE));

        let user_memory = unwrap_some!(UserMemory::create(PAGE_SIZE_USIZE));
        unwrap_ok!(user_memory.commit_and_map(0..PAGE_SIZE_USIZE));

        let offset = PAGE_SIZE / 2;
        let size = PAGE_SIZE_USIZE;
        let expected_trimmed = (PAGE_SIZE - offset) as usize;

        let (res, actual) = vmo.read_user(
            user_memory.user_out::<u8>(),
            offset,
            size,
            VmObjectReadWriteOptions::TRIM_LENGTH,
        );
        expect_ok!(res);
        expect_eq!(actual, expected_trimmed);

        let (res, actual) = vmo.read_user(
            user_memory.user_out::<u8>(),
            offset,
            size,
            VmObjectReadWriteOptions::NONE,
        );
        expect_eq!(Status::result_into_raw(res), Status::OUT_OF_RANGE.into_raw());
        expect_eq!(actual, 0);

        let (res, actual) = vmo.write_user(
            user_memory.user_in::<u8>(),
            offset,
            size,
            VmObjectReadWriteOptions::TRIM_LENGTH,
        );
        expect_ok!(res);
        expect_eq!(actual, expected_trimmed);

        let (res, actual) = vmo.write_user(
            user_memory.user_in::<u8>(),
            offset,
            size,
            VmObjectReadWriteOptions::NONE,
        );
        expect_eq!(Status::result_into_raw(res), Status::OUT_OF_RANGE.into_raw());
        expect_eq!(actual, 0);
    }

    /// Tests global VMO list membership, ordering, early exit, and add/remove behavior.
    #[test]
    fn vmo_global_list_test() {
        let _scanner_disable = AutoVmScannerDisable::new();

        let (vm_page, pa) = unwrap_ok!(pmm::alloc_page(0));
        let _page_guard = DropGuard::new(vm_page, |page| {
            // SAFETY: `page` was allocated via `alloc_page` above and declared before `vmo2`, so
            // LIFO drop order guarantees `vmo2` is destroyed before `page` is freed.
            unsafe { pmm::free_page(page) };
        });

        // Create three VMOs in sequence so they are appended oldest-to-newest.
        let vmo1 = unwrap_ok!(VmObjectPaged::create(ALLOC_FLAG_ANY, 0, PAGE_SIZE));
        let vmo2 = unwrap_ok!(VmObjectPhysical::create(pa, PAGE_SIZE_USIZE));
        let vmo3 = unwrap_ok!(VmObjectPaged::create(ALLOC_FLAG_ANY, 0, PAGE_SIZE));
        const VMO2_TEST_USER_ID: u64 = 0x564d_4f5f_474c_5354;
        const VMO3_TEST_USER_ID: u64 = 0x564d_4f5f_5047_4433;
        vmo2.vmo().set_user_id(VMO2_TEST_USER_ID);
        vmo3.vmo().set_user_id(VMO3_TEST_USER_ID);

        expect_true!(vmo1.vmo().in_global_list());
        expect_true!(vmo2.vmo().in_global_list());
        expect_true!(vmo3.vmo().in_global_list());

        // Verify `for_each` visits all three VMOs once in oldest-to-newest order and preserves
        // subtype downcasting (including enclosing subtype field access) on each `&VmObject`.
        let mut step = 0usize;
        let mut idx1 = None;
        let mut idx2 = None;
        let mut idx3 = None;
        let mut count1 = 0usize;
        let mut count2 = 0usize;
        let mut count3 = 0usize;
        let mut vmo1_is_paged = false;
        let mut vmo2_is_physical = false;
        let mut vmo3_is_paged = false;
        // SAFETY: Kernel unit tests run post-`LK_INIT_LEVEL_EARLIEST` in blockable thread context
        // with no spinlocks, no active `ChainLockTransaction`, and no `ALL_VMOS.lock` (or later
        // lock) held. The callback only compares pointers and calls `as_paged`/`as_physical` and
        // `size` without re-entering `ALL_VMOS.lock`, mutating the list, calling
        // `RefPtr::from_ref`/`add_ref`, or dropping any `RefPtr<VmObject>`.
        let res = unsafe {
            VmObject::for_each(|vmo| {
                if core::ptr::eq(vmo, vmo1.vmo()) {
                    idx1 = Some(step);
                    count1 += 1;
                    vmo1_is_paged = vmo.as_paged().is_some_and(|p| p.size() == PAGE_SIZE);
                } else if core::ptr::eq(vmo, vmo2.vmo()) {
                    idx2 = Some(step);
                    count2 += 1;
                    vmo2_is_physical = vmo.as_physical().is_some_and(|p| p.size() == PAGE_SIZE);
                } else if core::ptr::eq(vmo, vmo3.vmo()) {
                    idx3 = Some(step);
                    count3 += 1;
                    vmo3_is_paged = vmo.as_paged().is_some_and(|p| p.size() == PAGE_SIZE);
                }
                step += 1;
                Ok(())
            })
        };
        expect_ok!(res);
        expect_eq!(count1, 1);
        expect_eq!(count2, 1);
        expect_eq!(count3, 1);
        expect_true!(vmo1_is_paged);
        expect_true!(vmo2_is_physical);
        expect_true!(vmo3_is_paged);
        let i1 = unwrap_some!(idx1);
        let i2 = unwrap_some!(idx2);
        let i3 = unwrap_some!(idx3);
        expect_lt!(i1, i2);
        expect_lt!(i2, i3);

        // Verify early exit stops iteration immediately and propagates the error status.
        let mut saw1 = false;
        let mut saw2 = false;
        let mut saw3 = false;
        // SAFETY: Post-`LK_INIT_LEVEL_EARLIEST` blockable thread context with no locks or
        // `ChainLockTransaction` held; the callback only compares pointers without re-entering
        // `ALL_VMOS.lock`, acquiring a strong `RefPtr`, or dropping any `RefPtr<VmObject>`.
        let res = unsafe {
            VmObject::for_each(|vmo| {
                if core::ptr::eq(vmo, vmo1.vmo()) {
                    saw1 = true;
                    return Err(Status::STOP);
                }
                if core::ptr::eq(vmo, vmo2.vmo()) {
                    saw2 = true;
                }
                if core::ptr::eq(vmo, vmo3.vmo()) {
                    saw3 = true;
                }
                Ok(())
            })
        };
        expect_err!(res, Status::STOP);
        expect_true!(saw1);
        expect_false!(saw2);
        expect_false!(saw3);

        let mut saw1 = false;
        let mut saw2 = false;
        let mut saw3 = false;
        // SAFETY: Post-`LK_INIT_LEVEL_EARLIEST` blockable thread context with no locks or
        // `ChainLockTransaction` held; the callback only compares pointers without re-entering
        // `ALL_VMOS.lock`, acquiring a strong `RefPtr`, or dropping any `RefPtr<VmObject>`.
        let res = unsafe {
            VmObject::for_each(|vmo| {
                if core::ptr::eq(vmo, vmo1.vmo()) {
                    saw1 = true;
                } else if core::ptr::eq(vmo, vmo2.vmo()) {
                    saw2 = true;
                    return Err(Status::INTERNAL);
                } else if core::ptr::eq(vmo, vmo3.vmo()) {
                    saw3 = true;
                }
                Ok(())
            })
        };
        expect_err!(res, Status::INTERNAL);
        expect_true!(saw1);
        expect_true!(saw2);
        expect_false!(saw3);

        // Exercise the C FFI `rust_vm_object_for_each` trampoline directly for both `ZX_OK` full
        // traversal and non-`ZX_OK` early exit.
        struct FfiForEachState {
            target1: *const bindings::VmObject,
            target2: *const bindings::VmObject,
            target3: *const bindings::VmObject,
            stop_on_target2: bool,
            step: usize,
            idx1: Option<usize>,
            idx2: Option<usize>,
            idx3: Option<usize>,
        }
        /// Test callback for [`rust_vm_object_for_each`].
        ///
        /// # Safety
        ///
        /// `ctx` must be a non-null, properly aligned pointer to a live, initialized
        /// `FfiForEachState` exclusively accessible for writes for the duration of this call.
        unsafe extern "C" fn ffi_cb(
            vmo: *mut bindings::VmObject,
            ctx: *mut core::ffi::c_void,
        ) -> zx_types::zx_status_t {
            // SAFETY: Per `# Safety`, `ctx` points to a live, aligned, exclusively accessible
            // `FfiForEachState` valid for the duration of this synchronous callback.
            let state = unsafe { &mut *ctx.cast::<FfiForEachState>() };
            let cur = state.step;
            state.step += 1;
            if core::ptr::eq(vmo, state.target1) {
                state.idx1 = Some(cur);
            } else if core::ptr::eq(vmo, state.target2) {
                state.idx2 = Some(cur);
                if state.stop_on_target2 {
                    return Status::STOP.into_raw();
                }
            } else if core::ptr::eq(vmo, state.target3) {
                state.idx3 = Some(cur);
            }
            zx_types::ZX_OK
        }
        let mut ffi_full_state = FfiForEachState {
            target1: core::ptr::from_ref(vmo1.vmo()).cast(),
            target2: core::ptr::from_ref(vmo2.vmo()).cast(),
            target3: core::ptr::from_ref(vmo3.vmo()).cast(),
            stop_on_target2: false,
            step: 0,
            idx1: None,
            idx2: None,
            idx3: None,
        };
        // SAFETY: Kernel unit tests run well after `LK_INIT_LEVEL_EARLIEST` (so `ALL_VMOS` is
        // initialized) in blockable thread context with no locks or `ChainLockTransaction` held;
        // `ffi_cb` is a valid `extern "C"` callback; `ctx` points to the live, aligned,
        // exclusively owned local `ffi_full_state` for the synchronous duration of
        // `rust_vm_object_for_each`; `ffi_cb` only compares `vmo` addresses without retaining,
        // dereferencing, or mutating `vmo` (or its enclosing subtype / `global_list_node`), never
        // re-enters `ALL_VMOS.lock`, and cannot unwind across FFI (Zircon builds with
        // `panic = "abort"`).
        let raw_status = unsafe {
            rust_vm_object_for_each(ffi_cb, core::ptr::from_mut(&mut ffi_full_state).cast())
        };
        expect_eq!(raw_status, zx_types::ZX_OK);
        let fi1 = unwrap_some!(ffi_full_state.idx1);
        let fi2 = unwrap_some!(ffi_full_state.idx2);
        let fi3 = unwrap_some!(ffi_full_state.idx3);
        expect_lt!(fi1, fi2);
        expect_lt!(fi2, fi3);

        let mut ffi_stop_state = FfiForEachState {
            target1: core::ptr::from_ref(vmo1.vmo()).cast(),
            target2: core::ptr::from_ref(vmo2.vmo()).cast(),
            target3: core::ptr::from_ref(vmo3.vmo()).cast(),
            stop_on_target2: true,
            step: 0,
            idx1: None,
            idx2: None,
            idx3: None,
        };
        // SAFETY: Same preconditions as the full-traversal `rust_vm_object_for_each` call above,
        // with `ctx` pointing to the live, aligned, exclusively owned local `ffi_stop_state`.
        let raw_status = unsafe {
            rust_vm_object_for_each(ffi_cb, core::ptr::from_mut(&mut ffi_stop_state).cast())
        };
        expect_eq!(raw_status, Status::STOP.into_raw());
        expect_lt!(unwrap_some!(ffi_stop_state.idx1), unwrap_some!(ffi_stop_state.idx2));
        expect_true!(ffi_stop_state.idx3.is_none());

        // Dropping `vmo2` (`VmObjectPhysical`) removes it from the global list while keeping
        // `vmo1` and `vmo3` ordered.
        let vmo2_addr = core::ptr::from_ref(vmo2.vmo()).addr();
        drop(vmo2);

        let mut step = 0usize;
        let mut idx1 = None;
        let mut idx3 = None;
        let mut saw_dropped = false;
        // SAFETY: Post-`LK_INIT_LEVEL_EARLIEST` blockable thread context with no locks or
        // `ChainLockTransaction` held; the callback only inspects pointers/flags/`user_id` without
        // re-entering `ALL_VMOS.lock`, acquiring a strong `RefPtr`, or dropping any
        // `RefPtr<VmObject>`.
        let res = unsafe {
            VmObject::for_each(|vmo| {
                if core::ptr::from_ref(vmo).addr() == vmo2_addr
                    && !vmo.is_paged()
                    && vmo.user_id() == VMO2_TEST_USER_ID
                {
                    saw_dropped = true;
                }
                if core::ptr::eq(vmo, vmo1.vmo()) {
                    idx1 = Some(step);
                } else if core::ptr::eq(vmo, vmo3.vmo()) {
                    idx3 = Some(step);
                }
                step += 1;
                Ok(())
            })
        };
        expect_ok!(res);
        expect_false!(saw_dropped);
        expect_lt!(unwrap_some!(idx1), unwrap_some!(idx3));

        // Explicitly remove and re-add `vmo1` so it moves to the tail (newer than `vmo3`), using
        // `zr::defer` so `vmo1` is always re-linked before `~VmObjectPaged()` runs.
        {
            vmo1.vmo().remove_from_global_list();
            assert_false!(vmo1.vmo().in_global_list());
            let _readd = zr::defer(|| {
                // SAFETY: `assert_false!` above confirmed `vmo1` is not in the global list, no
                // other thread can add `vmo1` concurrently, `vmo1` is pinned and live on the C++
                // heap until `~VmObjectPaged()` removes it again, and it is fully initialized with
                // no unsynchronized mutations.
                unsafe {
                    vmo1.vmo().add_to_global_list();
                }
            });
            expect_true!(vmo3.vmo().in_global_list());

            let mut saw1 = false;
            let mut saw3 = false;
            // SAFETY: Post-`LK_INIT_LEVEL_EARLIEST` blockable thread context with no locks or
            // `ChainLockTransaction` held; the callback only compares pointers without re-entering
            // `ALL_VMOS.lock`, acquiring a strong `RefPtr`, or dropping any `RefPtr<VmObject>`.
            let res = unsafe {
                VmObject::for_each(|vmo| {
                    if core::ptr::eq(vmo, vmo1.vmo()) {
                        saw1 = true;
                    } else if core::ptr::eq(vmo, vmo3.vmo()) {
                        saw3 = true;
                    }
                    Ok(())
                })
            };
            expect_ok!(res);
            expect_false!(saw1);
            expect_true!(saw3);
        }

        // After `_readd` runs, `vmo1` is back in the global list after `vmo3`.
        expect_true!(vmo1.vmo().in_global_list());
        let mut step = 0usize;
        let mut idx1 = None;
        let mut idx3 = None;
        // SAFETY: Post-`LK_INIT_LEVEL_EARLIEST` blockable thread context with no locks or
        // `ChainLockTransaction` held; the callback only compares pointers without re-entering
        // `ALL_VMOS.lock`, acquiring a strong `RefPtr`, or dropping any `RefPtr<VmObject>`.
        let res = unsafe {
            VmObject::for_each(|vmo| {
                if core::ptr::eq(vmo, vmo1.vmo()) {
                    idx1 = Some(step);
                } else if core::ptr::eq(vmo, vmo3.vmo()) {
                    idx3 = Some(step);
                }
                step += 1;
                Ok(())
            })
        };
        expect_ok!(res);
        expect_lt!(unwrap_some!(idx3), unwrap_some!(idx1));

        // Explicitly drop `vmo3` (`VmObjectPaged`) and verify `~VmObjectPaged()` ->
        // `DestructorHelper()` -> `RemoveFromGlobalList()` unlinked it in release builds too.
        let vmo3_addr = core::ptr::from_ref(vmo3.vmo()).addr();
        drop(vmo3);

        let mut saw1 = false;
        let mut saw_dropped_paged = false;
        // SAFETY: Post-`LK_INIT_LEVEL_EARLIEST` blockable thread context with no locks or
        // `ChainLockTransaction` held; the callback only inspects pointers/flags/`user_id` without
        // re-entering `ALL_VMOS.lock`, acquiring a strong `RefPtr`, or dropping any
        // `RefPtr<VmObject>`.
        let res = unsafe {
            VmObject::for_each(|vmo| {
                if core::ptr::from_ref(vmo).addr() == vmo3_addr
                    && vmo.is_paged()
                    && vmo.user_id() == VMO3_TEST_USER_ID
                {
                    saw_dropped_paged = true;
                }
                if core::ptr::eq(vmo, vmo1.vmo()) {
                    saw1 = true;
                }
                Ok(())
            })
        };
        expect_ok!(res);
        expect_false!(saw_dropped_paged);
        expect_true!(saw1);
    }

    /// Tests native VMO name storage, truncation, embedded NUL, FFI uninit buffers, and copying.
    #[test]
    fn vmo_name_test() {
        let _scanner_disable = AutoVmScannerDisable::new();
        let vmo = VmObjectPaged::into_vm_object(unwrap_ok!(VmObjectPaged::create(
            ALLOC_FLAG_ANY,
            0,
            PAGE_SIZE,
        )));

        // Default name is empty and zero-fills output buffers.
        let mut buf = [0xaa_u8; ZX_MAX_NAME_LEN];
        vmo.get_name(&mut buf);
        expect_true!(buf.iter().all(|&b| b == 0));

        // Zero-length output slice is a no-op.
        vmo.get_name(&mut []);

        // Set and retrieve a normal name, including truncated output buffers (`len == 1` and
        // short).
        expect_ok!(vmo.set_name(b"hello-vmo"));
        buf.fill(0xff);
        vmo.get_name(&mut buf);
        expect_true!(&buf[..9] == b"hello-vmo");
        expect_true!(buf[9..].iter().all(|&b| b == 0));

        let mut tiny = [0xff_u8; 1];
        vmo.get_name(&mut tiny);
        expect_eq!(tiny[0], 0);

        let mut short = [0xff_u8; 6];
        vmo.get_name(&mut short);
        expect_true!(&short[..5] == b"hello");
        expect_eq!(short[5], 0);

        // Embedded NUL terminates the input.
        expect_ok!(vmo.set_name(b"ab\0cd"));
        buf.fill(0xff);
        vmo.get_name(&mut buf);
        expect_true!(&buf[..2] == b"ab");
        expect_true!(buf[2..].iter().all(|&b| b == 0));

        // Input longer than `ZX_MAX_NAME_LEN - 1` is truncated and NUL-terminated.
        let long_name = [b'x'; ZX_MAX_NAME_LEN + 8];
        expect_ok!(vmo.set_name(&long_name));
        buf.fill(0xff);
        vmo.get_name(&mut buf);
        expect_true!(buf[..ZX_MAX_NAME_LEN - 1].iter().all(|&b| b == b'x'));
        expect_eq!(buf[ZX_MAX_NAME_LEN - 1], 0);

        // Exercise C++ FFI name getters with uninitialized output buffers (including output sizes
        // smaller and larger than `ZX_MAX_NAME_LEN`).
        expect_ok!(vmo.set_name(b"ffi"));

        let mut raw_out = [MaybeUninit::<u8>::uninit(); ZX_MAX_NAME_LEN];
        // SAFETY: `raw_out` is a stack buffer valid for reads and writes of `ZX_MAX_NAME_LEN`
        // bytes.
        unsafe { rust_vm_object_get_name(&vmo, raw_out.as_mut_ptr(), raw_out.len()) };
        // SAFETY: By `rust_vm_object_get_name`'s postcondition, all `ZX_MAX_NAME_LEN` bytes are
        // initialized.
        let initialized = unsafe { raw_out.assume_init_ref() };
        expect_true!(&initialized[..3] == b"ffi");
        expect_true!(initialized[3..].iter().all(|&b| b == 0));

        let mut wide_out = [MaybeUninit::<u8>::uninit(); ZX_MAX_NAME_LEN + 8];
        // SAFETY: `wide_out` is valid for reads and writes of `ZX_MAX_NAME_LEN + 8` bytes.
        unsafe { rust_vm_object_get_name(&vmo, wide_out.as_mut_ptr(), wide_out.len()) };
        // SAFETY: By `rust_vm_object_get_name`'s postcondition, all bytes are initialized.
        let wide_bytes = unsafe { wide_out.assume_init_ref() };
        expect_true!(&wide_bytes[..3] == b"ffi");
        expect_true!(wide_bytes[3..].iter().all(|&b| b == 0));

        {
            ksync::lock!(let guard = vmo.lock());
            let mut locked_out = [MaybeUninit::<u8>::uninit(); 8];
            // SAFETY: `guard` holds `vmo`'s own object lock with no active `&mut` borrow of
            // `vmo.name`, and `locked_out` is valid for reads and writes.
            unsafe {
                rust_vm_object_get_name_locked(&vmo, locked_out.as_mut_ptr(), locked_out.len());
            }
            // SAFETY: By `rust_vm_object_get_name_locked`'s postcondition, all 8 bytes are
            // initialized.
            let locked_bytes = unsafe { locked_out.assume_init_ref() };
            expect_true!(&locked_bytes[..3] == b"ffi");
            expect_true!(locked_bytes[3..].iter().all(|&b| b == 0));
            let _ = guard;
        }

        // Test `copy_name_locked` (distinct VMOs and self-copy no-op).
        let dst = VmObjectPaged::into_vm_object(unwrap_ok!(VmObjectPaged::create(
            ALLOC_FLAG_ANY,
            0,
            PAGE_SIZE,
        )));
        {
            ksync::lock!(
                let src_guard = vmo.lock_ref().lock_policy_with::<CriticalMutexOrderedPolicy>(1)
            );
            ksync::lock!(
                let dst_guard = dst.lock_ref().lock_policy_with::<CriticalMutexOrderedPolicy>(2)
            );
            // SAFETY: `src_guard` holds `vmo`'s lock and `dst_guard` holds `dst`'s lock.
            unsafe {
                dst.copy_name_locked(&vmo, src_guard.token());
                vmo.copy_name_locked(&vmo, src_guard.token());
            }
            let _ = dst_guard;
        }
        buf.fill(0xff);
        dst.get_name(&mut buf);
        expect_true!(&buf[..3] == b"ffi");
        expect_true!(buf[3..].iter().all(|&b| b == 0));
    }

    /// Tests `num_mappings`, `is_mapped_by_user`, `share_count`, and `get_maximal_mapped_range`.
    #[test]
    fn vmo_mapping_queries_test() {
        let _scanner_disable = AutoVmScannerDisable::new();
        let vmo = VmObjectPaged::into_vm_object(unwrap_ok!(VmObjectPaged::create(
            ALLOC_FLAG_ANY,
            0,
            6 * PAGE_SIZE,
        )));

        expect_eq!(vmo.num_mappings(), 0);
        expect_false!(vmo.is_mapped_by_user());
        expect_eq!(vmo.share_count(), 1);
        expect_true!(vmo.get_maximal_mapped_range().is_none());

        // Mapping only in the kernel aspace must report `num_mappings() == 1` and
        // `is_mapped_by_user() == false` (exercising the non-user loop fall-through).
        {
            let km = unwrap_ok!(
                unwrap_some!(VmAspace::kernel_aspace().root_vmar()).create_vm_mapping_no_overwrite(
                    0,
                    PAGE_SIZE_USIZE,
                    0,
                    crate::vm::vm_address_region::flag::DEBUG_DYNAMIC_KERNEL_MAPPING,
                    vmo.clone(),
                    0,
                    ARCH_MMU_FLAG_PERM_READ,
                )
            );
            let km_guard = DropGuard::new(km.mapping, |mapping| {
                let _ = mapping.destroy();
            });
            expect_eq!(vmo.num_mappings(), 1);
            expect_false!(vmo.is_mapped_by_user());
            expect_eq!(vmo.share_count(), 1);
            expect_ok!(DropGuard::dismiss(km_guard).destroy());
        }
        expect_eq!(vmo.num_mappings(), 0);

        let user1 = DropGuard::new(
            unwrap_some!(VmAspace::create(AspaceType::User, b"vmo_map_q1")),
            |aspace| {
                let _ = aspace.destroy();
            },
        );
        let user2 = DropGuard::new(
            unwrap_some!(VmAspace::create(AspaceType::User, b"vmo_map_q2")),
            |aspace| {
                let _ = aspace.destroy();
            },
        );

        let m1 = unwrap_ok!(unwrap_some!(user1.root_vmar()).create_vm_mapping_no_overwrite(
            0,
            PAGE_SIZE_USIZE,
            0,
            0,
            vmo.clone(),
            PAGE_SIZE,
            ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_PERM_USER,
        ));
        expect_eq!(vmo.num_mappings(), 1);
        expect_true!(vmo.is_mapped_by_user());
        expect_eq!(vmo.share_count(), 1);
        let (min_mapped, max_mapped) = unwrap_some!(vmo.get_maximal_mapped_range());
        expect_eq!(min_mapped, PAGE_SIZE);
        expect_eq!(max_mapped, 2 * PAGE_SIZE);

        // Second mapping in the same user aspace: `num_mappings` increases to 2, `share_count`
        // stays 1, and maximal mapped range spans both mappings.
        let m2 = unwrap_ok!(unwrap_some!(user1.root_vmar()).create_vm_mapping_no_overwrite(
            0,
            2 * PAGE_SIZE_USIZE,
            0,
            0,
            vmo.clone(),
            3 * PAGE_SIZE,
            ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_PERM_USER,
        ));
        expect_eq!(vmo.num_mappings(), 2);
        expect_true!(vmo.is_mapped_by_user());
        expect_eq!(vmo.share_count(), 1);
        let (min_mapped, max_mapped) = unwrap_some!(vmo.get_maximal_mapped_range());
        expect_eq!(min_mapped, PAGE_SIZE);
        expect_eq!(max_mapped, 5 * PAGE_SIZE);

        // Third mapping in a distinct user aspace at offset 0: `share_count` becomes 2.
        let m3 = unwrap_ok!(unwrap_some!(user2.root_vmar()).create_vm_mapping_no_overwrite(
            0,
            PAGE_SIZE_USIZE,
            0,
            0,
            vmo.clone(),
            0,
            ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_PERM_USER,
        ));
        expect_eq!(vmo.num_mappings(), 3);
        expect_eq!(vmo.share_count(), 2);
        let (min_mapped, max_mapped) = unwrap_some!(vmo.get_maximal_mapped_range());
        expect_eq!(min_mapped, 0);
        expect_eq!(max_mapped, 5 * PAGE_SIZE);

        // Fourth mapping at the same `object_offset` (0) in `user1` exercises `MappingKey`'s
        // pointer tiebreaker on insertion, lookup, and out-of-order removal.
        let m4 = unwrap_ok!(unwrap_some!(user1.root_vmar()).create_vm_mapping_no_overwrite(
            0,
            PAGE_SIZE_USIZE,
            0,
            0,
            vmo.clone(),
            0,
            ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_PERM_USER,
        ));
        expect_eq!(vmo.num_mappings(), 4);
        expect_eq!(vmo.share_count(), 2);

        unwrap_ok!(m3.mapping.destroy());
        expect_eq!(vmo.num_mappings(), 3);
        expect_eq!(vmo.share_count(), 1);
        unwrap_ok!(m4.mapping.destroy());
        unwrap_ok!(m2.mapping.destroy());
        unwrap_ok!(m1.mapping.destroy());
        expect_eq!(vmo.num_mappings(), 0);
        expect_false!(vmo.is_mapped_by_user());
        expect_eq!(vmo.share_count(), 1);
        expect_true!(vmo.get_maximal_mapped_range().is_none());
        expect_ok!(DropGuard::dismiss(user2).destroy());
        expect_ok!(DropGuard::dismiss(user1).destroy());
    }

    /// Tests `debug_lookup_depth`, `is_child_observer_valid`, and `cache_op_phys`.
    #[test]
    fn vmo_misc_ported_methods_test() {
        let _scanner_disable = AutoVmScannerDisable::new();

        // `debug_lookup_depth` on paged root (0), clone (1), grandchild clone (2), and physical
        // (0). Commit distinct data at each level so CoW creates a real multi-level parent chain.
        let paged = unwrap_ok!(VmObjectPaged::create(ALLOC_FLAG_ANY, 0, PAGE_SIZE));
        let root_vmo = VmObjectPaged::into_vm_object(paged);
        expect_false!(root_vmo.is_child_observer_valid());
        expect_eq!(root_vmo.debug_lookup_depth(), 0);
        expect_ok!(root_vmo.write(0, b"vmo-rw-test"));

        let clone = unwrap_ok!(root_vmo.create_clone(
            Resizability::NonResizable,
            SnapshotType::Full,
            0,
            PAGE_SIZE,
            false,
        ));
        expect_eq!(root_vmo.num_children(), 1);
        expect_eq!(clone.debug_lookup_depth(), 1);
        expect_ok!(clone.write(0, b"clone-write"));
        let grandchild = unwrap_ok!(clone.create_clone(
            Resizability::NonResizable,
            SnapshotType::Full,
            0,
            PAGE_SIZE,
            false,
        ));
        expect_eq!(grandchild.debug_lookup_depth(), 2);
        // Drop the intermediate `clone` before `grandchild` to exercise C++
        // `RehomeChildrenOnDestroy` popping a Rust-linked entry from `children_list`.
        drop(clone);
        expect_eq!(root_vmo.num_children(), 1);
        drop(grandchild);
        expect_eq!(root_vmo.num_children(), 0);
        expect_eq!(root_vmo.debug_lookup_depth(), 0);

        // Exercise `read` and `get_attributed_memory*` through `VmObject`.
        let mut read_buf = [MaybeUninit::<u8>::uninit(); 11];
        let read_bytes = unwrap_ok!(root_vmo.read(0, &mut read_buf));
        expect_true!(read_bytes == b"vmo-rw-test");
        expect_eq!(root_vmo.get_attributed_memory().uncompressed_bytes, PAGE_SIZE as usize);
        expect_eq!(
            root_vmo.get_attributed_memory_in_range(0, PAGE_SIZE).uncompressed_bytes,
            PAGE_SIZE as usize
        );

        // `VmObject::cache_op_phys` across all 4 `CacheOpType` variants on an owned PMM page.
        let (vm_page, pa) = unwrap_ok!(pmm::alloc_page(0));
        let _page_guard = DropGuard::new(vm_page, |page| {
            // SAFETY: `page` was allocated via `alloc_page` above and is exclusively owned here.
            unsafe { pmm::free_page(page) };
        });
        let phys = VmObjectPhysical::into_vm_object(unwrap_ok!(VmObjectPhysical::create(
            pa,
            PAGE_SIZE_USIZE,
        )));
        expect_eq!(phys.debug_lookup_depth(), 0);
        expect_false!(phys.is_child_observer_valid());
        expect_eq!(phys.get_attributed_memory().uncompressed_bytes, 0);
        expect_err!(phys.write(0, b"x"), Status::NOT_SUPPORTED);

        let mut cm = ArchVmICacheConsistencyManager::new();
        // SAFETY: `pa` is a freshly allocated, exclusively owned, physmap-accessible PMM page of
        // `PAGE_SIZE` bytes (aligned to the architectural cache writeback granule) with no live
        // Rust references to its backing memory, and early CPU/cache feature init has completed.
        unsafe {
            VmObject::cache_op_phys(pa, PAGE_SIZE, CacheOpType::Clean, &mut cm);
            VmObject::cache_op_phys(pa, PAGE_SIZE, CacheOpType::CleanInvalidate, &mut cm);
            VmObject::cache_op_phys(pa, PAGE_SIZE, CacheOpType::Invalidate, &mut cm);
            VmObject::cache_op_phys(pa, PAGE_SIZE, CacheOpType::Sync, &mut cm);
        }
        cm.finish();
    }

    /// Tests zero-length and oversized `read`/`write` on paged and physical VMOs.
    #[test]
    fn vmo_zero_length_read_write_test() {
        let _scanner_disable = AutoVmScannerDisable::new();

        // Paged VMO: zero-length slices must pass `is_kernel_address` via a valid kernel dummy
        // pointer while still executing range checks in `ReadWriteInternal`.
        let paged = VmObjectPaged::into_vm_object(unwrap_ok!(VmObjectPaged::create(
            ALLOC_FLAG_ANY,
            0,
            PAGE_SIZE,
        )));
        let empty = unwrap_ok!(paged.read(0, &mut []));
        expect_eq!(empty.len(), 0);
        expect_ok!(paged.write(0, &[]));
        let at_end = unwrap_ok!(paged.read(PAGE_SIZE, &mut []));
        expect_eq!(at_end.len(), 0);
        expect_ok!(paged.write(PAGE_SIZE, &[]));
        expect_err!(paged.read(PAGE_SIZE + 1, &mut []).map(|_| ()), Status::OUT_OF_RANGE);
        expect_err!(paged.write(PAGE_SIZE + 1, &[]), Status::OUT_OF_RANGE);

        // Exercise FFI trampolines with a valid kernel pointer and `len == 0` or
        // `len == usize::MAX` (verifying FFI forwarding does not form an intermediate Rust slice
        // before range checks).
        let mut stack_uninit = [MaybeUninit::<u8>::uninit(); 1];
        let stack_bytes = [0u8; 1];
        // SAFETY: `stack_uninit` is a valid kernel stack buffer and `len == 0`.
        expect_eq!(
            unsafe { rust_vm_object_read(&paged, stack_uninit.as_mut_ptr(), 0, 0) },
            zx_status::sys::ZX_OK
        );
        // SAFETY: `stack_bytes` is a valid kernel stack buffer and `len == 0`.
        expect_eq!(
            unsafe { rust_vm_object_write(&paged, stack_bytes.as_ptr(), 0, 0) },
            zx_status::sys::ZX_OK
        );
        // SAFETY: `stack_uninit` is a valid kernel stack buffer and `len == 0`.
        expect_eq!(
            unsafe { rust_vm_object_read(&paged, stack_uninit.as_mut_ptr(), PAGE_SIZE + 1, 0) },
            Status::OUT_OF_RANGE.into_raw()
        );
        // SAFETY: `stack_bytes` is a valid kernel stack buffer and `len == 0`.
        expect_eq!(
            unsafe { rust_vm_object_write(&paged, stack_bytes.as_ptr(), PAGE_SIZE + 1, 0) },
            Status::OUT_OF_RANGE.into_raw()
        );
        // SAFETY: `offset + usize::MAX` fails range validation in `VmObjectPaged::Read` without
        // dereferencing `stack_uninit`.
        expect_eq!(
            unsafe { rust_vm_object_read(&paged, stack_uninit.as_mut_ptr(), 0, usize::MAX) },
            Status::OUT_OF_RANGE.into_raw()
        );
        // SAFETY: `offset + usize::MAX` fails range validation in `VmObjectPaged::Write` without
        // dereferencing `stack_bytes`.
        expect_eq!(
            unsafe { rust_vm_object_write(&paged, stack_bytes.as_ptr(), 0, usize::MAX) },
            Status::OUT_OF_RANGE.into_raw()
        );

        // Physical VMO: zero-length Rust calls and null-pointer FFI calls (even with `len > 0`)
        // must return `NOT_SUPPORTED` without forming an invalid slice.
        let (vm_page, pa) = unwrap_ok!(pmm::alloc_page(0));
        let _page_guard = DropGuard::new(vm_page, |page| {
            // SAFETY: `page` was allocated via `alloc_page` above and is exclusively owned here.
            unsafe { pmm::free_page(page) };
        });
        let phys = VmObjectPhysical::into_vm_object(unwrap_ok!(VmObjectPhysical::create(
            pa,
            PAGE_SIZE_USIZE,
        )));
        expect_err!(phys.read(0, &mut []).map(|_| ()), Status::NOT_SUPPORTED);
        expect_err!(phys.write(0, &[]), Status::NOT_SUPPORTED);
        // SAFETY: `!phys.is_paged()`, so `rust_vm_object_read` / `write` never dereference `ptr`.
        expect_eq!(
            unsafe { rust_vm_object_read(&phys, core::ptr::null_mut(), 0, 0) },
            Status::NOT_SUPPORTED.into_raw()
        );
        // SAFETY: `!phys.is_paged()`, so `rust_vm_object_read` never dereferences `ptr`.
        expect_eq!(
            unsafe { rust_vm_object_read(&phys, core::ptr::null_mut(), 0, 16) },
            Status::NOT_SUPPORTED.into_raw()
        );
        // SAFETY: `!phys.is_paged()`, so `rust_vm_object_write` never dereferences `ptr`.
        expect_eq!(
            unsafe { rust_vm_object_write(&phys, core::ptr::null(), 0, 0) },
            Status::NOT_SUPPORTED.into_raw()
        );
        // SAFETY: `!phys.is_paged()`, so `rust_vm_object_write` never dereferences `ptr`.
        expect_eq!(
            unsafe { rust_vm_object_write(&phys, core::ptr::null(), 0, 16) },
            Status::NOT_SUPPORTED.into_raw()
        );
    }

    /// Tests `remove_child` via `Adoptable`, `set_child_observer`, and `OnZeroChild` delivery.
    #[test]
    fn vmo_child_observer_and_remove_child_test() {
        let _scanner_disable = AutoVmScannerDisable::new();

        let parent = VmObjectPaged::into_vm_object(unwrap_ok!(VmObjectPaged::create(
            ALLOC_FLAG_ANY,
            0,
            PAGE_SIZE,
        )));
        expect_false!(parent.is_child_observer_valid());

        let (handle, _rights) =
            unwrap_ok!(VmObjectDispatcher::create(&parent, PAGE_SIZE, InitialMutability::Mutable));
        expect_true!(parent.is_child_observer_valid());
        let signals = handle.dispatcher().poll_signals();
        expect_eq!(signals & ZX_VMO_ZERO_CHILDREN, ZX_VMO_ZERO_CHILDREN);

        // Creating a child through the dispatcher clears `ZX_VMO_ZERO_CHILDREN`.
        let real_child =
            unwrap_ok!(handle.dispatcher().create_child(ZX_VMO_CHILD_SLICE, 0, PAGE_SIZE, false));
        expect_eq!(parent.num_children(), 1);
        expect_eq!(handle.dispatcher().poll_signals() & ZX_VMO_ZERO_CHILDREN, 0);

        // Link two standalone paged VMOs into `parent`'s child list and drop `real_child`, leaving
        // two children managed exclusively through Rust `add_child_locked` / `remove_child`.
        let child1 = VmObjectPaged::into_vm_object(unwrap_ok!(VmObjectPaged::create(
            ALLOC_FLAG_ANY,
            0,
            PAGE_SIZE,
        )));
        let child2 = VmObjectPaged::into_vm_object(unwrap_ok!(VmObjectPaged::create(
            ALLOC_FLAG_ANY,
            0,
            PAGE_SIZE,
        )));
        {
            ksync::lock!(let mut guard = parent.child_list_lock().lock());
            // SAFETY: `guard` holds the singleton `VmObject::ChildListLock`; `parent` and
            // `child1`/`child2` are distinct, live, pinned `VmObjectPaged` instances not in any
            // child list, and both children are removed below before either child or `parent` is
            // dropped.
            unsafe {
                expect_false!(parent.add_child_locked(guard.as_mut().token_mut(), &child1));
                expect_false!(parent.add_child_locked(guard.as_mut().token_mut(), &child2));
            }
        }
        expect_eq!(parent.num_children(), 3);

        drop(real_child);
        expect_eq!(parent.num_children(), 2);
        expect_eq!(handle.dispatcher().poll_signals() & ZX_VMO_ZERO_CHILDREN, 0);

        // Removing the first of two remaining children must NOT trigger `OnZeroChild`.
        {
            ksync::lock!(let mut adopt = parent.child_list_lock().lock_adoptable());
            // SAFETY: `child1` is linked in `parent`'s `children_list`.
            unsafe {
                parent.remove_child(&child1, adopt.as_mut());
            }
        }
        expect_eq!(parent.num_children(), 1);
        expect_eq!(handle.dispatcher().poll_signals() & ZX_VMO_ZERO_CHILDREN, 0);

        // Removing the last remaining child must release `ChildListLock`, acquire
        // `CHILD_OBSERVER_LOCK`, and trigger `OnZeroChild` (re-asserting `ZX_VMO_ZERO_CHILDREN`).
        {
            ksync::lock!(let mut adopt = parent.child_list_lock().lock_adoptable());
            // SAFETY: `child2` is linked in `parent`'s `children_list`.
            unsafe {
                parent.remove_child(&child2, adopt.as_mut());
            }
        }
        expect_eq!(parent.num_children(), 0);
        let signals = handle.dispatcher().poll_signals();
        expect_eq!(signals & ZX_VMO_ZERO_CHILDREN, ZX_VMO_ZERO_CHILDREN);

        // Adding a child to an empty list returns `true` (first child), and removing it via
        // `remove_child` restores zero children cleanly.
        {
            ksync::lock!(let mut guard = parent.child_list_lock().lock());
            // SAFETY: `guard` holds the singleton `VmObject::ChildListLock`; `parent` and `child1`
            // are distinct, live, pinned `VmObjectPaged` instances not in any child list, and
            // `child1` is removed immediately below.
            expect_true!(unsafe { parent.add_child_locked(guard.as_mut().token_mut(), &child1) });
        }
        expect_eq!(parent.num_children(), 1);
        {
            ksync::lock!(let mut adopt = parent.child_list_lock().lock_adoptable());
            // SAFETY: `child1` is linked in `parent`'s `children_list`.
            unsafe {
                parent.remove_child(&child1, adopt.as_mut());
            }
        }
        expect_eq!(parent.num_children(), 0);

        // Dropping the last handle clears the child observer via `set_child_observer(null)`.
        drop(handle);
        expect_false!(parent.is_child_observer_valid());

        // Physical VMO: dropping the last slice through `VmObjectPhysical::recycle` must also
        // invoke `remove_child` and re-assert `ZX_VMO_ZERO_CHILDREN` on the parent dispatcher.
        let phys_parent = VmObjectPhysical::into_vm_object(unwrap_ok!(VmObjectPhysical::create(
            PAddr(4 * PAGE_SIZE_USIZE),
            2 * PAGE_SIZE_USIZE,
        )));
        expect_false!(phys_parent.is_child_observer_valid());

        let (phys_handle, _rights) = unwrap_ok!(VmObjectDispatcher::create(
            &phys_parent,
            2 * PAGE_SIZE,
            InitialMutability::Mutable,
        ));
        expect_true!(phys_parent.is_child_observer_valid());
        expect_eq!(
            phys_handle.dispatcher().poll_signals() & ZX_VMO_ZERO_CHILDREN,
            ZX_VMO_ZERO_CHILDREN
        );

        let phys_slice1 = unwrap_ok!(phys_handle.dispatcher().create_child(
            ZX_VMO_CHILD_SLICE,
            0,
            PAGE_SIZE,
            false,
        ));
        let phys_slice2 = unwrap_ok!(phys_handle.dispatcher().create_child(
            ZX_VMO_CHILD_SLICE,
            PAGE_SIZE,
            PAGE_SIZE,
            false,
        ));
        expect_eq!(phys_parent.num_children(), 2);
        expect_eq!(phys_handle.dispatcher().poll_signals() & ZX_VMO_ZERO_CHILDREN, 0);

        // Dropping the first of two slices must not trigger `OnZeroChild`.
        drop(phys_slice1);
        expect_eq!(phys_parent.num_children(), 1);
        expect_eq!(phys_handle.dispatcher().poll_signals() & ZX_VMO_ZERO_CHILDREN, 0);

        // Dropping the final slice recycles it via `VmObjectPhysical::recycle` -> `remove_child`
        // and re-asserts `ZX_VMO_ZERO_CHILDREN`.
        drop(phys_slice2);
        expect_eq!(phys_parent.num_children(), 0);
        expect_eq!(
            phys_handle.dispatcher().poll_signals() & ZX_VMO_ZERO_CHILDREN,
            ZX_VMO_ZERO_CHILDREN
        );

        drop(phys_handle);
        expect_false!(phys_parent.is_child_observer_valid());
    }

    /// Tests `share_count` estimation past 64 aspaces and `range_change_update_mappings_locked`.
    #[test]
    fn vmo_share_count_overflow_and_range_change_test() {
        let _scanner_disable = AutoVmScannerDisable::new();

        // `share_count` with > 64 unique user aspaces exercises the `ASPACE_BUCKETS` estimation
        // branch.
        const NUM_ASPACES: usize = 66;
        let shared_vmo = VmObjectPaged::into_vm_object(unwrap_ok!(VmObjectPaged::create(
            ALLOC_FLAG_ANY,
            0,
            PAGE_SIZE,
        )));
        {
            let mut aspaces =
                DropGuard::new([const { None::<RefPtr<VmAspace>> }; NUM_ASPACES], |list| {
                    for aspace in list.into_iter().flatten() {
                        let _ = aspace.destroy();
                    }
                });
            for slot in aspaces.iter_mut() {
                let aspace =
                    slot.insert(unwrap_some!(VmAspace::create(AspaceType::User, b"vmo_share64")));
                let _ =
                    unwrap_ok!(unwrap_some!(aspace.root_vmar()).create_vm_mapping_no_overwrite(
                        0,
                        PAGE_SIZE_USIZE,
                        0,
                        0,
                        shared_vmo.clone(),
                        0,
                        ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_PERM_USER,
                    ));
            }
            expect_eq!(shared_vmo.num_mappings(), NUM_ASPACES as u32);
            expect_eq!(shared_vmo.share_count(), NUM_ASPACES as u32);

            // Adding a second mapping in the first aspace keeps `share_count` bounded within
            // `[64, mapping_list_len]`.
            let first_aspace = unwrap_some!(aspaces[0].as_ref());
            let _ =
                unwrap_ok!(unwrap_some!(first_aspace.root_vmar()).create_vm_mapping_no_overwrite(
                    0,
                    PAGE_SIZE_USIZE,
                    0,
                    0,
                    shared_vmo.clone(),
                    0,
                    ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_PERM_USER,
                ));
            expect_eq!(shared_vmo.num_mappings(), (NUM_ASPACES + 1) as u32);
            let estimate = shared_vmo.share_count();
            expect_ge!(estimate, 64);
            expect_le!(estimate, (NUM_ASPACES + 1) as u32);
            for aspace in DropGuard::dismiss(aspaces).into_iter().flatten() {
                expect_ok!(aspace.destroy());
            }
        }
        expect_eq!(shared_vmo.num_mappings(), 0);

        // `range_change_update_mappings_locked` across `RemoveWrite`, `Unmap`, `UnmapAndHarvest`,
        // `UnmapZeroPage`, and `DebugUnpin`.
        let vmo = VmObjectPaged::into_vm_object(unwrap_ok!(VmObjectPaged::create(
            ALLOC_FLAG_ANY,
            0,
            3 * PAGE_SIZE,
        )));
        expect_ok!(vmo.commit_range(0, 2 * PAGE_SIZE));

        let user = DropGuard::new(
            unwrap_some!(VmAspace::create(AspaceType::User, b"vmo_range_chg")),
            |aspace| {
                let _ = aspace.destroy();
            },
        );
        let rw_flags = ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_PERM_WRITE | ARCH_MMU_FLAG_PERM_USER;
        let m1 = unwrap_ok!(unwrap_some!(user.root_vmar()).create_vm_mapping_no_overwrite(
            0,
            PAGE_SIZE_USIZE,
            0,
            0,
            vmo.clone(),
            0,
            rw_flags,
        ));
        let m2 = unwrap_ok!(unwrap_some!(user.root_vmar()).create_vm_mapping_no_overwrite(
            0,
            PAGE_SIZE_USIZE,
            0,
            0,
            vmo.clone(),
            PAGE_SIZE,
            rw_flags,
        ));
        let m3 = unwrap_ok!(unwrap_some!(user.root_vmar()).create_vm_mapping_no_overwrite(
            0,
            PAGE_SIZE_USIZE,
            0,
            0,
            vmo.clone(),
            2 * PAGE_SIZE,
            ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_PERM_USER,
        ));
        expect_ok!(m1.mapping.map_range(0, PAGE_SIZE_USIZE, true, false));
        expect_ok!(m2.mapping.map_range(0, PAGE_SIZE_USIZE, true, false));

        let (_, m1_flags) = unwrap_ok!(user.arch_aspace().query(m1.base));
        expect_eq!(m1_flags & ARCH_MMU_FLAG_PERM_WRITE, ARCH_MMU_FLAG_PERM_WRITE);
        let (_, m2_flags) = unwrap_ok!(user.arch_aspace().query(m2.base));
        expect_eq!(m2_flags & ARCH_MMU_FLAG_PERM_WRITE, ARCH_MMU_FLAG_PERM_WRITE);

        // `RemoveWrite` on `[0, PAGE_SIZE)` strips write permission from `m1` only.
        {
            ksync::lock!(let guard = vmo.lock());
            // SAFETY: `guard` holds `vmo`'s lock, range is page-aligned and non-zero, and `user`
            // is an unused test aspace with no concurrent accesses or live Rust references.
            unsafe {
                vmo.range_change_update_mappings_locked(
                    guard.token(),
                    0,
                    PAGE_SIZE,
                    RangeChangeOp::RemoveWrite,
                );
            }
        }
        if let Ok((_, flags)) = user.arch_aspace().query(m1.base) {
            expect_eq!(flags & ARCH_MMU_FLAG_PERM_WRITE, 0);
        }
        let (_, m2_flags) = unwrap_ok!(user.arch_aspace().query(m2.base));
        expect_eq!(m2_flags & ARCH_MMU_FLAG_PERM_WRITE, ARCH_MMU_FLAG_PERM_WRITE);

        // `Unmap` on `[0, PAGE_SIZE)` unmaps `m1` while leaving `m2` mapped.
        {
            ksync::lock!(let guard = vmo.lock());
            // SAFETY: `guard` holds `vmo`'s lock, range is page-aligned and non-zero, and `user`
            // is an unused test aspace with no concurrent accesses or live Rust references.
            unsafe {
                vmo.range_change_update_mappings_locked(
                    guard.token(),
                    0,
                    PAGE_SIZE,
                    RangeChangeOp::Unmap,
                );
            }
        }
        expect_err!(user.arch_aspace().query(m1.base).map(|_| ()), Status::NOT_FOUND);
        expect_ok!(user.arch_aspace().query(m2.base).map(|_| ()));

        // `UnmapAndHarvest` on `[PAGE_SIZE, 2 * PAGE_SIZE)` unmaps `m2`'s committed PMM page.
        {
            ksync::lock!(let guard = vmo.lock());
            // SAFETY: `guard` holds `vmo`'s lock, range is page-aligned and non-zero, `m2` maps a
            // committed PMM-managed page, and `user` is an unused test aspace.
            unsafe {
                vmo.range_change_update_mappings_locked(
                    guard.token(),
                    PAGE_SIZE,
                    PAGE_SIZE,
                    RangeChangeOp::UnmapAndHarvest,
                );
            }
        }
        expect_err!(user.arch_aspace().query(m2.base).map(|_| ()), Status::NOT_FOUND);

        // Map the shared zero page into `m3` via a read-only soft fault, then verify
        // `UnmapZeroPage` unmaps it and `DebugUnpin` runs cleanly.
        // SAFETY: No `VmObject` lock is held, and `user` is an unused user aspace.
        expect_ok!(unsafe { user.soft_fault(m3.base, pf_flag::USER) });
        expect_ok!(user.arch_aspace().query(m3.base).map(|_| ()));
        {
            ksync::lock!(let guard = vmo.lock());
            // SAFETY: `guard` holds `vmo`'s lock, range is page-aligned and non-zero, `m3` maps
            // only the shared zero page in `[2 * PAGE_SIZE, 3 * PAGE_SIZE)`, and `user` is unused.
            unsafe {
                vmo.range_change_update_mappings_locked(
                    guard.token(),
                    2 * PAGE_SIZE,
                    PAGE_SIZE,
                    RangeChangeOp::UnmapZeroPage,
                );
                vmo.range_change_update_mappings_locked(
                    guard.token(),
                    2 * PAGE_SIZE,
                    PAGE_SIZE,
                    RangeChangeOp::DebugUnpin,
                );
            }
        }
        expect_err!(user.arch_aspace().query(m3.base).map(|_| ()), Status::NOT_FOUND);

        unwrap_ok!(m3.mapping.destroy());
        unwrap_ok!(m2.mapping.destroy());
        unwrap_ok!(m1.mapping.destroy());
        expect_ok!(DropGuard::dismiss(user).destroy());
    }
}
