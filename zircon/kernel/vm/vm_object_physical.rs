// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::arch_vm_aspace::{ARCH_MMU_FLAG_UNCACHED, ArchMmuFlags};
use super::page::VmPagePtr;
use super::page_source::MultiPageRequest;
use super::stream_size_manager::StreamSizeManager;
use super::vm_address_region::{allocate_exposed, free_exposed};
use super::vm_object::{
    ChildType, VmObject, VmObjectChildListLockClass, VmObjectInterface, VmObjectLockClass,
    VmObjectMutex, sealed,
};
use crate::kernel::types::PAddr;
use crate::ksync_kernel::TrackedCriticalMutex;
use ::page as kernel_page;
use core::mem::{MaybeUninit, offset_of};
use core::pin::Pin;
use core::ptr::NonNull;
use debug::ltracef;
use fbl::{HasRefCount, Recyclable, RefPtr, UninitRecyclable};
use kalloc::AllocError;
use ksync::{KCell, KMutex, LockClass, LockToken, guarded};
use pin_init::{pin_data, pin_init, pinned_drop};
use zx_status::Status;
use zx_types::ZX_CACHE_POLICY_MASK;

const LOCAL_TRACE: u32 = 0;

const PAGE_SIZE: u64 = kernel_page::SIZE as u64;

const fn in_range(offset: u64, len: u64, size: u64) -> bool {
    if let Some(end) = offset.checked_add(len) { end <= size } else { false }
}

/// VMO representing a physical range of memory.
///
/// Embeds `vmo` (`VmObject`) at offset 0 so `&VmObjectPhysical` / `RefPtr<VmObjectPhysical>` can
/// upcast to `&VmObject` / `RefPtr<VmObject>`, and `VmObject::as_physical` /
/// `VmObject::destroy_deferred` can downcast back when `!is_paged()`.
#[guarded]
#[pin_data(PinnedDrop)]
#[repr(C)]
pub struct VmObjectPhysical {
    /// Embedded base VM object at offset 0.
    #[pin]
    vmo: VmObject,

    /// Lock protecting this VMO's state.
    #[pin]
    #[mutex(flags = ksync::LOCK_FLAGS_NESTABLE)]
    lock: KMutex<TrackedCriticalMutex>,

    /// Size of the physical range in bytes. Immutable after initialization.
    size: u64,
    /// Base physical address of the range. Immutable after initialization.
    base: PAddr,
    /// Whether this VMO is a child slice of another physical VMO. Immutable after initialization.
    is_slice: bool,
    /// User ID of the parent VMO (captured when creating a slice), or 0 if not a slice.
    /// Immutable after initialization.
    parent_user_id: u64,

    /// Parent physical VMO for slices. Guarded by `VmObject::ChildListLock`.
    // Safety invariant: Whenever `Some(p)` (observed under `VmObject::ChildListLock`),
    // `self.vmo` is currently linked in `p.vmo.children_list`.
    parent: KCell<Option<RefPtr<VmObjectPhysical>>, VmObjectChildListLockClass>,
}

zr::static_assert!(offset_of!(VmObjectPhysical, vmo) == 0);

// `VmObjectPhysical::lock_ref()` reinterprets `self.lock` as a `VmObjectMutex`, which is only
// sound while the compile-time flags of both lock classes match.
zr::static_assert!(
    <VmObjectPhysicalLockClass as LockClass>::FLAGS == <VmObjectLockClass as LockClass>::FLAGS
);

#[pinned_drop]
impl PinnedDrop for VmObjectPhysical {
    fn drop(self: Pin<&mut Self>) {
        // Unlinking from `ALL_VMOS` and any parent's `children_list` happens in
        // `VmObjectPhysical::destroy_deferred` through a shared reference before `free_exposed`
        // calls `drop_in_place` (which forms `&mut Self`), preventing aliasing with concurrent
        // `VmObject::for_each` walkers or sibling `ChildListLock` updates.
        //
        // After this runs, fields drop in declaration order (`vmo`, then `lock`, then `parent`).
        // `VmObject`'s drop only checks its canary, asserts `mapping_list` and `children_list` are
        // empty, and drops its own fields without touching `self.lock`; `self.lock`'s drop
        // destroys the mutex without touching `self.vmo`; and `self.parent` is already `None`.
        let this = self.project();
        debug_assert!(this.parent.get_inner_mut().is_none());
    }
}

// Manual `Send` and `Sync` impls are required because `parent: KCell<Option<RefPtr<
// VmObjectPhysical>>, VmObjectChildListLockClass>` is self-referential through `RefPtr`'s manual
// `where T: Send + Sync` impls, which prevents auto-trait coinduction.
//
// SAFETY: Transferring ownership of, or destroying, a `VmObjectPhysical` (including via
// `RefPtr<VmObjectPhysical>`) across kernel threads is sound because neither the object nor its
// kernel heap allocation (`kalloc::DefaultAllocator`) has thread-local affinity (and
// `VmObjectPhysical` has no `Default` or other safe constructor outside `create` /
// `create_child_slice`):
// - `vmo`: Embedded at offset 0 of a heap-allocated `VmObjectPhysical`. Its `ref_count`
//   (`fbl::RefCounted`) and `user_id` (`RelaxedAtomicU64`) are atomic, `canary` and `options` are
//   plain data immutable while live, and its intrusive list nodes, `MappingTree`, raw pointers,
//   metadata, and `delete_node` reference only kernel-global lists and heap allocations with
//   no per-thread state (until `delete_node` is exclusively owned during deferred deletion).
// - `lock`: `KMutex<VmObjectPhysicalLockClass, TrackedCriticalMutex>` is `Send`
//   (`TrackedCriticalMutex: Send`), and its `Drop` (`Mutex::destroy`) requires only unlocked
//   thread context rather than running on the constructing thread.
// - `size`, `base`, `is_slice`, `parent_user_id`: Plain `Copy` metadata (`u64`, `PAddr`, `bool`)
//   with no thread affinity (`Send`).
// - `parent`: `KCell<Option<RefPtr<VmObjectPhysical>>, VmObjectChildListLockClass>` holds at most
//   an owning pointer to an ancestor `VmObjectPhysical` on the kernel heap (forming a finite
//   acyclic slice-parent chain); moving or dropping that pointer on another thread has no thread
//   affinity for the same reasons.
// - Atomic refcounting and cross-thread `recycle`: `HasRefCount::ref_count` delegates to
//   `vmo.ref_count()`, whose `RefCounted::release` performs a `Release` atomic decrement paired
//   with an `Acquire` fence on the last reference so all prior accesses on other threads
//   happen-before `VmObjectPhysical::recycle` -> `DeferredDeleter` ->
//   `VmObjectPhysical::destroy_deferred`. `destroy_deferred` unlinks under `ALL_VMOS.lock`
//   (`VmObjectAllVmosLockClass`) and `ChildListLock`, runs `free_exposed` (dropping
//   `VmObjectPhysical`, `VmObject` / `MappingTree`, and `lock`, and deallocating via
//   `kalloc::DefaultAllocator`), and then drops any `parent` `RefPtr` (which enqueues on the active
//   `DeferredDeleteScope`), all of which are valid on any kernel thread in thread context.
unsafe impl Send for VmObjectPhysical {}

// SAFETY: Sharing `&VmObjectPhysical` concurrently across multiple kernel threads cannot cause data
// races or unsynchronized interior mutation:
// - `vmo`: `canary`, `options`, and struct padding are immutable while live; `ref_count`
//   (`fbl::RefCounted`) and `user_id` (`RelaxedAtomicU64`) use atomic operations;
//   `child_list_node` (`DoublyLinkedListNode`, private `ChildListTag`) and `global_list_node`
//   (`DoublyLinkedListNode`, private `GlobalListTag`) are private intrusive list nodes backed
//   by internal `UnsafeCell`s and accessed only under the singleton `VmObject::ChildListLock` and
//   `ALL_VMOS.lock` (`VmObjectAllVmosLockClass`), respectively; `delete_node`
//   (`DeferredDeleteNode`) is `Sync` and only mutated under exclusive ownership after `ref_count`
//   reaches zero; and every remaining field mutated while live
//   (`cache_policy`, `mapping_list`, `mapping_list_len`, and `name` under this VMO's `lock`;
//   `children_list` and `children_list_len` under the singleton `VmObject::ChildListLock`; and
//   `child_observer` under the singleton `CHILD_OBSERVER_LOCK` (`VmObjectChildObserverLockClass`))
//   lives inside `KCell` (`UnsafeCell`) and is accessed only while holding its respective mutex.
// - `lock`: `KMutex<VmObjectPhysicalLockClass, TrackedCriticalMutex>` is `Sync`
//   (`TrackedCriticalMutex: Sync`), internally synchronizing concurrent lock acquisitions across
//   Rust and C++.
// - `size`, `base`, `is_slice`, `parent_user_id`: Plain `Copy + Sync` metadata initialized in place
//   by `VmObjectPhysical::alloc` before publication and never mutated while live.
// - `parent`: Wrapped in `KCell<Option<RefPtr<VmObjectPhysical>>, VmObjectChildListLockClass>`
//   (`UnsafeCell`), with every shared or mutable access (`set_mapping_cache_policy`,
//   `create_child_slice`, `VmObjectPhysical::destroy_deferred`) serialized exclusively by the
//   singleton `VmObject::ChildListLock`; any stored `RefPtr<VmObjectPhysical>` only shares
//   `&VmObjectPhysical` or updates its atomic `ref_count`.
// - Atomic refcounting and cross-thread `recycle`: Concurrent `RefPtr::from_ref`, `Clone`, and
//   `Drop` operations across threads synchronize via `vmo.ref_count()`'s atomic counter, ensuring
//   `VmObjectPhysical::recycle` runs only after the final strong reference is released. Non-owning
//   list walkers (`ALL_VMOS` and `ChildListLock`) may still form shared borrows concurrently after
//   `ref_count == 0` until `VmObjectPhysical::destroy_deferred` unlinks under those locks; they
//   only read immutable fields or access synchronized interior-mutable fields
//   (`UnsafeCell`/atomics), never mutating immutable fields or calling `AddRef`.
unsafe impl Sync for VmObjectPhysical {}

// Compile-time check that `VmObjectPhysical` and `RefPtr<VmObjectPhysical>` implement `Send + Sync`
// and that every field of `VmObjectPhysical` satisfies `Send + Sync` (forcing any newly added
// field to be audited against the manual `Send`/`Sync` impls above).
const _: () = {
    const fn assert_send_sync<T: Send + Sync>(_: &T) {}
    const _: fn(&VmObjectPhysical, &RefPtr<VmObjectPhysical>) = |vmo_phys, ref_ptr| {
        assert_send_sync(vmo_phys);
        assert_send_sync(ref_ptr);
        let VmObjectPhysical { vmo, lock, size, base, is_slice, parent_user_id, parent } = vmo_phys;
        assert_send_sync(vmo);
        assert_send_sync(lock);
        assert_send_sync(size);
        assert_send_sync(base);
        assert_send_sync(is_slice);
        assert_send_sync(parent_user_id);
        assert_send_sync(parent);
    };
};

impl VmObjectPhysical {
    /// Returns a reference to the `VmObject` embedded base subobject.
    #[inline]
    pub fn vmo(&self) -> &VmObject {
        &self.vmo
    }

    /// Allocates and constructs a `VmObjectPhysical` on the kernel heap with `cache_policy`
    /// initialized to the physical default `ARCH_MMU_FLAG_UNCACHED`, returning `None` if memory is
    /// exhausted.
    ///
    /// Allocates from the kernel heap (available after `LK_INIT_LEVEL_HEAP` in heap-allocation
    /// context).
    ///
    /// When `Some(vmo)` is returned, `vmo` is the sole, unpublished reference to a freshly
    /// Rust-heap-allocated, pinned `VmObjectPhysical` (carrying full enclosing write provenance
    /// exposed via `allocate_exposed`) that is not in the global VMO list or any child list and has
    /// `parent == None`, no children, and no mappings.
    ///
    /// # Panics
    ///
    /// * Panics in debug builds if `size` is not page-rounded.
    /// * Dropping the returned `RefPtr` without first adding it to the global VMO list via
    ///   `vmo.vmo.add_to_global_list()` panics in debug builds inside
    ///   `VmObjectPhysical::destroy_deferred` -> `remove_from_global_list()` (which is guarded
    ///   against unlinked nodes in release builds).
    #[must_use]
    fn alloc(base: PAddr, size: u64, is_slice: bool, parent_user_id: u64) -> Option<RefPtr<Self>> {
        debug_assert!(kernel_page::is_page_rounded(size as usize));
        // Physical VMOs should default to uncached access.
        const {
            assert!((ARCH_MMU_FLAG_UNCACHED & !(ZX_CACHE_POLICY_MASK as ArchMmuFlags)) == 0);
        }
        let vmo = RefPtr::pin_init(pin_init!(Self {
            // SAFETY: `vmo` is at offset 0 of `VmObjectPhysical` (asserted above);
            // `RefPtr::pin_init` allocates pinned kernel-heap storage (post-`LK_INIT_LEVEL_HEAP`)
            // via `allocate_exposed::<VmObjectPhysical>()` (`kalloc::DefaultAllocator`, exposing
            // full enclosing allocation provenance) and adopts `vmo.ref_count` before returning;
            // `options == 0` has `VmObject::PAGED` clear matching `VmObjectPhysical`;
            // `ARCH_MMU_FLAG_UNCACHED` is asserted within `ZX_CACHE_POLICY_MASK` above and is the
            // authorized default unmapped cache policy for physical VMOs; the deferred-deletion
            // drain loop unlinks `vmo.delete_node` before calling
            // `VmObjectPhysical::destroy_deferred`, which then unlinks `vmo` from `ALL_VMOS`
            // (guarded against unlinked nodes in release builds) and any parent's `children_list`
            // before dropping `vmo` (while `vmo` cannot have active mappings or children when its
            // last strong reference drops because each holds a strong `RefPtr`).
            vmo <- unsafe { VmObject::init(0, ARCH_MMU_FLAG_UNCACHED) },
            lock <- KMutex::init(),
            size,
            base,
            is_slice,
            parent_user_id,
            parent: KCell::new(None),
        }))
        .ok()?;
        ltracef!("{:p}, size {:#x}\n", RefPtr::as_ptr(&vmo), size);
        Some(vmo)
    }

    /// Create a new physical VMO for the given physical region.
    pub fn create(base: PAddr, size: usize) -> Result<RefPtr<VmObjectPhysical>, Status> {
        if !kernel_page::is_page_rounded(base.0) || !kernel_page::is_page_rounded(size) || size == 0
        {
            core::hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }

        // check that base + size is a valid range
        if base.0.checked_add(size - 1).is_none() {
            core::hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }

        let Some(vmo) =
            Self::alloc(base, size as u64, /*is_slice=*/ false, /*parent_user_id=*/ 0)
        else {
            core::hint::cold_path();
            return Err(Status::NO_MEMORY);
        };

        // SAFETY: `vmo` is fully initialized with no subsequent unsynchronized mutations, is not
        // yet in the global VMO list with no concurrent addition (unpublished local allocation),
        // and remains pinned and live on the kernel heap until `VmObjectPhysical::destroy_deferred`
        // removes it via `remove_from_global_list()`.
        unsafe {
            vmo.vmo.add_to_global_list();
        }

        Ok(vmo)
    }

    /// Converts a `RefPtr<VmObjectPhysical>` into a base `RefPtr<VmObject>`.
    #[inline]
    pub fn into_vm_object(this: RefPtr<Self>) -> RefPtr<VmObject> {
        // SAFETY: `vmo` is at offset 0 of `VmObjectPhysical` (asserted above) and shares the exact
        // same `fbl::RefCounted` counter (`VmObjectPhysical::ref_count` forwards to
        // `VmObject::ref_count`). `VmObject::recycle` enqueues onto `DeferredDeleter`, which later
        // dispatches via `VmObject::destroy_deferred` to `VmObjectPhysical::destroy_deferred` when
        // `!is_paged()`, deleting the enclosing `VmObjectPhysical`. `RefPtr::cast` consumes `this`
        // without dereferencing, preserving the full `VmObjectPhysical` allocation provenance.
        unsafe { this.cast::<VmObject>() }
    }

    /// Attempts to lookup the given range in the VMO. If it exists and is physically contiguous,
    /// returns the physical address of the start of the range. The offset must be page aligned.
    /// Ranges of length zero are considered invalid and will return `Status::INVALID_ARGS`.
    #[inline]
    pub fn lookup_contiguous_locked(
        &self,
        _token: &LockToken<'_, VmObjectLockClass>,
        offset: u64,
        len: u64,
    ) -> Result<PAddr, Status> {
        self.vmo.assert_canary();
        if len == 0 || !kernel_page::is_aligned(offset as usize) {
            core::hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }
        if !in_range(offset, len, self.size) {
            core::hint::cold_path();
            return Err(Status::OUT_OF_RANGE);
        }
        Ok(PAddr(self.base.0 + (offset as usize)))
    }

    /// Initializes `vmo.cache_policy` on a newly constructed, unpublished `VmObjectPhysical`.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// - `this` is the sole, unpublished `RefPtr<Self>` returned by [`Self::alloc`] (carrying full
    ///   enclosing write provenance, not yet linked into any child list or global list, and
    ///   inaccessible to any other thread).
    /// - `cache_policy` contains only bits within `ZX_CACHE_POLICY_MASK`.
    /// - `cache_policy` upholds `VmObject::cache_policy`'s invariant (either the default unmapped
    ///   policy for a newly created physical VMO, or a policy already authorized for `this`'s
    ///   physical range).
    #[inline]
    unsafe fn init_cache_policy(this: &mut RefPtr<Self>, cache_policy: ArchMmuFlags) {
        let raw: *mut Self = RefPtr::as_ptr(this).cast_mut();
        // SAFETY: Per `# Safety`, `raw` was returned by `Self::alloc` (non-null, aligned, live,
        // initialized `VmObjectPhysical` carrying full enclosing write provenance). `vmo` is at
        // offset 0 of `VmObjectPhysical`, so `&raw mut (*raw).vmo` is in-bounds and aligned for
        // `VmObject` without forming `&mut Self`. `&mut RefPtr<Self>` plus `# Safety` guarantee
        // exclusive unpublished access with no overlapping borrows of `cache_policy`. The
        // `cache_policy` mask and invariant preconditions are forwarded from `# Safety`.
        unsafe {
            VmObject::init_cache_policy(&raw mut (*raw).vmo, cache_policy);
        }
    }
}

// SAFETY: `VmObjectPhysical` upholds every `VmObjectInterface` contract relied upon by unsafe
// code.
unsafe impl sealed::Sealed for VmObjectPhysical {}

impl VmObjectInterface for VmObjectPhysical {
    #[inline]
    fn vmo(&self) -> &VmObject {
        VmObjectPhysical::vmo(self)
    }

    #[inline]
    fn lock_ref(&self) -> &VmObjectMutex {
        // SAFETY: `KMutex<Class, TrackedCriticalMutex>` is `#[repr(transparent)]` over
        // `TrackedCriticalMutex`, and the compile-time flags of `VmObjectPhysicalLockClass` and
        // `VmObjectLockClass` are asserted equal above. The runtime lockdep class identity is
        // bound when the mutex is initialized by `KMutex::init` (in `VmObjectPhysical::alloc`), so
        // viewing it through a different class type does not change it.
        unsafe { &*(&raw const self.lock).cast::<VmObjectMutex>() }
    }

    #[inline]
    unsafe fn size_locked(&self, _token: &LockToken<'_, VmObjectLockClass>) -> u64 {
        self.size
    }

    #[inline]
    fn is_contiguous(&self) -> bool {
        true
    }

    fn commit_range_pinned(&self, offset: u64, len: u64, _write: bool) -> Result<(), Status> {
        self.vmo.assert_canary();
        if len == 0 || !kernel_page::is_aligned(offset as usize) {
            core::hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }
        ksync::lock!(let _guard = self.lock_lock());
        if !in_range(offset, len, self.size) {
            core::hint::cold_path();
            return Err(Status::OUT_OF_RANGE);
        }
        // Physical VMOs are always committed and so are always pinned.
        Ok(())
    }

    fn prefetch_range(&self, offset: u64, len: u64) -> Result<(), Status> {
        self.vmo.assert_canary();
        if !in_range(offset, len, self.size) {
            core::hint::cold_path();
            return Err(Status::OUT_OF_RANGE);
        }
        Ok(())
    }

    fn unpin(&self, _offset: u64, _len: u64) {
        // Unpin is a no-op for physical VMOs as they are always pinned.
    }

    #[inline]
    fn debug_is_range_pinned(&self, _offset: u64, _len: u64) -> bool {
        true
    }

    fn lookup_pages(
        &self,
        offset: u64,
        len: u64,
        lookup_fn: &mut dyn FnMut(u64, PAddr) -> Status,
    ) -> Result<(), Status> {
        self.vmo.assert_canary();
        if len == 0 {
            core::hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }
        ksync::lock!(let _guard = self.lock_lock());
        if !in_range(offset, len, self.size) {
            core::hint::cold_path();
            return Err(Status::OUT_OF_RANGE);
        }
        let mut cur_offset = kernel_page::round_down(offset as usize) as u64;
        let end = offset + len;
        let end_page_offset = kernel_page::round_up(end as usize) as u64;
        let base_addr = self.base;
        while cur_offset < end_page_offset {
            let pa = PAddr(base_addr.0 + (cur_offset as usize));
            let status = lookup_fn(cur_offset, pa);
            if status != Status::NEXT {
                core::hint::cold_path();
                if status == Status::STOP {
                    return Ok(());
                }
                // Any other status ends the enumeration with that status. A callback returning
                // `Status::OK` therefore also ends the enumeration successfully, as
                // `Status::ok(ZX_OK)` is `Ok(())`.
                return Status::ok(status.into_raw());
            }
            cur_offset += PAGE_SIZE;
        }
        Ok(())
    }

    fn lookup_contiguous(&self, offset: u64, len: u64) -> Result<PAddr, Status> {
        // `size` and `base` are immutable after initialization, but we still acquire the VMO lock
        // so `lookup_contiguous` upholds the trait's locking contract and lockdep checks
        // consistently with paged VMOs.
        ksync::lock!(let guard = self.lock_ref().lock());
        self.lookup_contiguous_locked(guard.token(), offset, len)
    }

    fn set_user_stream_size(&self, _ssm: Option<RefPtr<StreamSizeManager>>) {
        // Physical VMOs have no operations that can be told to use the user stream size, so can
        // safely just ignore this request.
    }

    fn parent_user_id(&self) -> u64 {
        self.parent_user_id
    }

    fn dump(&self, depth: u32, _verbose: bool) {
        self.vmo.assert_canary();
        ksync::lock!(let _guard = self.lock_lock());

        for _ in 0..depth {
            kprint::kprint!("  ");
        }

        kprint::kprintln!(
            "object {:p} base {:#x} size {:#x} ref {}",
            self,
            self.base.0,
            self.size,
            self.ref_count().ref_count_debug(),
        );
    }

    #[inline]
    unsafe fn set_mapping_cache_policy(&self, cache_policy: ArchMmuFlags) -> Result<(), Status> {
        if (cache_policy & !(ZX_CACHE_POLICY_MASK as ArchMmuFlags)) != 0 {
            core::hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }

        ksync::lock!(let mut guard = self.lock_ref().lock());

        // If the cache policy is already configured on this VMO and matches
        // the requested policy then this is a no-op. This is a common practice
        // in the serialio and magma drivers.
        // SAFETY: `guard` holds `self.lock_ref()`.
        if cache_policy == unsafe { self.vmo.get_mapping_cache_policy_locked(guard.token()) } {
            return Ok(());
        }

        // If this VMO is mapped already or is a slice, it is not safe to allow its caching policy
        // to change.
        // SAFETY: `guard` holds `self.lock_ref()`.
        if self.is_slice || unsafe { self.vmo.num_mappings_locked(guard.token()) } != 0 {
            core::hint::cold_path();
            return Err(Status::BAD_STATE);
        }

        {
            ksync::lock!(let child_list_guard = self.vmo.child_list_lock().lock());
            // SAFETY: `child_list_guard` holds the singleton `VmObject::ChildListLock` obtained
            // from `self.vmo.child_list_lock()`, which guards `self.parent` and
            // `self.vmo.children_list_len`.
            let has_parent = unsafe { self.parent.get(child_list_guard.token()) }.is_some();
            // SAFETY: `child_list_guard` witnesses the singleton `VmObject::ChildListLock`.
            let has_children = unsafe { self.vmo.has_children_locked(child_list_guard.token()) };
            if has_children || has_parent {
                core::hint::cold_path();
                return Err(Status::BAD_STATE);
            }
        }

        // SAFETY: `guard` holds `self.lock_ref()` exclusively on the current thread,
        // `cache_policy` was verified to contain only `ZX_CACHE_POLICY_MASK` bits above, we
        // verified above that `self` has no active mappings, children, or parent (and no child or
        // mapping can be added while `self.lock_ref()` is held), and mapping-attribute safety is
        // forwarded from `# Safety`.
        unsafe {
            self.vmo.set_cache_policy_locked(guard.as_mut().token_mut(), cache_policy);
        }
        Ok(())
    }

    fn create_child_slice(
        &self,
        offset: u64,
        size: u64,
        copy_name: bool,
    ) -> Result<RefPtr<VmObject>, Status> {
        self.vmo.assert_canary();

        // Offset must be page aligned.
        if !kernel_page::is_page_rounded(offset as usize) {
            core::hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }

        // Make sure size is page aligned.
        if !kernel_page::is_page_rounded(size as usize) {
            core::hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }

        if size > VmObject::MAX_SIZE {
            core::hint::cold_path();
            return Err(Status::OUT_OF_RANGE);
        }

        // Slice must be wholly contained. `self.size` and `self.base` are immutable after
        // initialization, so no lock is needed to validate the range before allocating the child.
        if !in_range(offset, size, self.size) {
            core::hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }
        // A zero-length slice at `offset == self.size` of a VMO reaching the end of the 64-bit
        // physical address space (`base + size == 2^64`) wraps to `0` and has no addressable
        // pages.
        let child_base = PAddr(self.base.0.wrapping_add(offset as usize));

        // To mimic a slice we can just create a physical vmo with the correct region. This works
        // since nothing is resizable and the slice must be wholly contained.
        // We can read and store the user_id here since for a slice to be being created the
        // dispatcher side of this object must have completed, and hence the user_id has been set.
        let Some(mut vmo) =
            Self::alloc(child_base, size, /*is_slice=*/ true, self.vmo.user_id())
        else {
            core::hint::cold_path();
            return Err(Status::NO_MEMORY);
        };

        {
            ksync::lock!(let guard = self.lock_ref().lock());

            // Inherit the current cache policy
            // SAFETY: `guard` holds `self.lock_ref()`.
            let cache_policy = unsafe { self.vmo.get_mapping_cache_policy_locked(guard.token()) };
            // SAFETY: `vmo` is the sole, unpublished reference just returned by `Self::alloc`
            // (carrying full enclosing write provenance). By `get_mapping_cache_policy_locked`'s
            // `# Safety-usable invariant`, `cache_policy` contains only `ZX_CACHE_POLICY_MASK`
            // bits and is already authorized for `self`'s enclosing physical range (of which `vmo`
            // is a subrange).
            unsafe {
                Self::init_cache_policy(&mut vmo, cache_policy);
            }

            if copy_name {
                // SAFETY: `guard` holds `self.lock_ref()` (with no active Rust `&mut` borrow of
                // `self.vmo.name`), and `vmo` has not yet been published to any child list, global
                // list, or caller, so this thread has exclusive access to `vmo.vmo.name` with no
                // overlapping Rust borrows.
                unsafe {
                    vmo.vmo.copy_name_locked(&self.vmo, guard.token());
                }
            }

            {
                ksync::lock!(let mut child_guard = self.vmo.child_list_lock().lock());
                // Initialize parent and link `vmo.vmo` into `self.vmo.children_list` in the same
                // `ChildListLock` critical section, establishing `VmObjectPhysical::parent`'s
                // safety invariant.
                // SAFETY: `child_guard` holds the singleton `VmObject::ChildListLock` exclusively
                // with no overlapping borrows of `vmo.parent`. `vmo` was freshly allocated with
                // `parent == None`, so replacing it cannot drop a parent reference while
                // `ChildListLock` is held.
                let prev = unsafe { vmo.parent.get_mut(child_guard.as_mut().token_mut()) }
                    .replace(RefPtr::from_ref(self));
                debug_assert!(prev.is_none());
                // add the new vmo as a child.
                // SAFETY: `child_guard` holds the singleton `VmObject::ChildListLock` obtained
                // from `self.vmo.child_list_lock()`. Both `self` and `vmo` are `VmObjectPhysical`
                // (`!is_paged()`) and distinct allocations; `vmo` was freshly allocated and is not
                // in any child list; both `self` and `vmo` remain pinned and live on the kernel
                // heap, and `vmo.parent` holds a strong `RefPtr` to `self` so
                // `VmObjectPhysical::destroy_deferred` removes `vmo` from `self`'s child list
                // before either object is destroyed.
                let _ = unsafe {
                    self.vmo.add_child_locked(child_guard.as_mut().token_mut(), &vmo.vmo)
                };
            }
        }

        // SAFETY: `vmo` is fully initialized with no subsequent unsynchronized mutations, is not
        // yet in the global VMO list with no concurrent addition (only this constructor calls
        // `add_to_global_list` on `vmo`), and remains pinned and live on the kernel heap until
        // `VmObjectPhysical::destroy_deferred` removes it via `remove_from_global_list()`.
        unsafe {
            vmo.vmo.add_to_global_list();
        }

        Ok(VmObjectPhysical::into_vm_object(vmo))
    }

    fn child_type(&self) -> ChildType {
        if self.is_slice { ChildType::kSlice } else { ChildType::kNotChild }
    }

    unsafe fn get_page(
        &self,
        _offset: u64,
        _pf_flags: u32,
        _page_request: Option<Pin<&MultiPageRequest>>,
    ) -> Result<(VmPagePtr, PAddr), Status> {
        Err(Status::NOT_SUPPORTED)
    }
}

impl HasRefCount for VmObjectPhysical {
    #[inline]
    fn ref_count(&self) -> &fbl::RefCounted {
        self.vmo.ref_count()
    }
}

impl VmObjectPhysical {
    /// Destroys and frees a `VmObjectPhysical` once popped from
    /// [`DeferredDeleteScope`](crate::kernel::deferred_deleter::DeferredDeleteScope).
    ///
    /// # Safety
    ///
    /// The caller must ensure:
    ///
    /// - `ptr` points to a live, initialized `VmObjectPhysical` allocated via [`allocate_exposed`]
    ///   whose final strong reference count has reached zero and whose embedded `delete_node` is
    ///   unqueued.
    /// - Any concurrent accesses prior to unlinking (such as `ALL_VMOS` enumeration or sibling
    ///   `ChildListLock` updates) use only shared references and synchronized interior-mutable
    ///   fields without mutating immutable fields (`options`, `canary`, `size`, `base`,
    ///   `is_slice`, `parent_user_id`, and padding) or calling `AddRef`.
    /// - The calling CPU's current `Thread` pointer is initialized (after `construct_first_thread`
    ///   / `create_idle_thread`) in blockable thread context (`!blocking_disallowed()`), with
    ///   interrupts enabled (once the scheduler is active on the calling CPU), no spinlocks,
    ///   `ChainLockTransaction`, or locks conflicting with `VmObjectPhysical` teardown held, and
    ///   no aliasing Rust references to any installed `DeferredDeleteScope` on the calling thread
    ///   (because dropping `parent_ptr` transitively enqueues deferred deletions).
    /// - Ownership is consumed: `ptr` must not be used after this call.
    #[cold]
    #[inline(never)]
    pub(super) unsafe fn destroy_deferred(ptr: NonNull<Self>) {
        let parent_ptr = {
            // SAFETY: Caller guarantees `ptr` points to a live, initialized `VmObjectPhysical`
            // whose final strong reference was released. Other CPUs walking `ALL_VMOS` (under
            // `ALL_VMOS.lock`) or updating a parent's `children_list` (under `ChildListLock`) may
            // concurrently hold shared references or access synchronized interior-mutable fields
            // until unlinking completes below, which this shared reference does not conflict with.
            let this = unsafe { ptr.as_ref() };
            this.vmo.assert_canary();
            ltracef!("{:p}\n", this);
            this.vmo.remove_from_global_list();

            ksync::lock!(let mut guard = this.vmo.child_list_lock().lock());
            // SAFETY: `guard` holds the singleton `VmObject::ChildListLock` guarding
            // `this.parent`. Taking `parent` and immediately unlinking `this.vmo` below preserves
            // `VmObjectPhysical::parent`'s safety invariant.
            let parent_ptr = unsafe { this.parent.get_mut(guard.as_mut().token_mut()) }.take();
            if let Some(ref parent_ptr) = parent_ptr {
                ksync::lock!(let mut adopt = guard.as_mut().take());
                // SAFETY: By `VmObjectPhysical::parent`'s safety invariant, `this.vmo` is
                // currently linked in `parent_ptr.vmo.children_list`.
                unsafe {
                    parent_ptr.vmo.remove_child(&this.vmo, adopt.as_mut());
                }
            }
            parent_ptr
        };

        // SAFETY: `ptr` points to an initialized `VmObjectPhysical` in storage returned by
        // `allocate_exposed`, has no references left, has been removed from `ALL_VMOS` and its
        // parent's `children_list` (so no other CPU can reach it), and is not used afterwards.
        unsafe { free_exposed(ptr) }

        // Drop `parent_ptr` outside `ChildListLock` and after freeing `ptr`. `destroy_deferred` is
        // only called from `DeferredDeleter`'s drain loop, which keeps an active
        // `DeferredDeleteScope` installed on the current thread (including during
        // `enqueue_without_scope`'s synchronous fallback when no entry-point scope was present), so
        // a 1->0 downref always appends to that scope rather than recursing.
        drop(parent_ptr);
    }
}

// SAFETY: `VmObjectPhysical` is allocated via `allocate_exposed` and freed via `free_exposed` so
// `VmObject::destroy_deferred` / `VmObjectPhysical::destroy_deferred` can soundly destroy and free
// the object through any pointer regardless of provenance. Every `VmObjectPhysical` is constructed
// in place by `RefPtr::pin_init` in storage that `allocate_uninit` returned.
// `HasRefCount::ref_count` is the single `RefCounted` counter of the offset-0 `VmObject` base
// (`vmo`), shared with every `RefPtr<VmObject>` to it, so all `RefPtr`s to the object agree on
// which release is the last and `recycle` runs exactly once per allocation. Forwarding to
// `VmObject::recycle` enqueues the object on `DeferredDeleter`, which later invokes
// `VmObjectPhysical::destroy_deferred`.
unsafe impl Recyclable for VmObjectPhysical {
    /// Enqueues a `VmObjectPhysical` whose final reference has been released onto the current
    /// thread's `DeferredDeleteScope`.
    ///
    /// # Safety
    ///
    /// See [`Recyclable::recycle`].
    ///
    /// # Panics
    ///
    /// Same execution-context and panic conditions as [`<VmObject as Recyclable>::recycle`]:
    /// panics in all builds if `blocking_disallowed()`, and when no `DeferredDeleteScope` is
    /// installed on the calling thread requires interrupts enabled (once the scheduler is active)
    /// and no spinlocks, `ChainLockTransaction`, or conflicting locks held.
    #[inline]
    unsafe fn recycle(ptr: NonNull<Self>) {
        // SAFETY: `vmo` is at offset 0 of `VmObjectPhysical` (asserted above) and shares its single
        // reference count with `RefPtr<VmObject>`, so `Recyclable::recycle`'s contract on `ptr`
        // discharges `<VmObject as Recyclable>::recycle`.
        unsafe { VmObject::recycle(ptr.cast::<VmObject>()) };
    }
}

// SAFETY: As for `Recyclable` above: `allocate_uninit` allocates via `allocate_exposed`
// (`kalloc::Box::try_new_uninit`), and `recycle_uninit` reclaims that uninitialized `kalloc::Box`
// without dropping `Self`.
unsafe impl UninitRecyclable for VmObjectPhysical {
    fn allocate_uninit() -> Result<NonNull<MaybeUninit<Self>>, AllocError> {
        allocate_exposed()
    }

    /// Reclaims uninitialized storage returned by [`Self::allocate_uninit`] without dropping
    /// `Self`.
    ///
    /// # Safety
    ///
    /// See [`UninitRecyclable::recycle_uninit`]: `ptr` must have been returned by
    /// [`Self::allocate_uninit`], must have no remaining references, and must not be used
    /// afterwards.
    unsafe fn recycle_uninit(ptr: NonNull<MaybeUninit<Self>>) {
        // SAFETY: `ptr` was allocated as a `kalloc::Box` by `allocate_uninit`, has no references
        // left, and is not used afterwards.
        drop(unsafe { kalloc::Box::from_non_null(ptr) });
    }
}
