// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::arch_vm_aspace::ArchMmuFlags;
use super::attribution::AttributionCounts;
use super::page::VmPagePtr;
use super::page_source::{MultiPageRequest, PageSource};
use super::stream_size_manager::StreamSizeManager;
use super::vm_cow_pages::{
    DeferredOps, LookupCursor, PriorityChanger, VmCowPages, VmCowPagesLockClass, VmCowRange,
};
use super::vm_object::{
    CacheOpType, ChildType, EvictionHint, RangeChangeOp, Resizability, SnapshotType, SupplyOptions,
    UnmanagedVmoPtr, VmObject, VmObjectChildListLockClass, VmObjectInterface, VmObjectInterfaceExt,
    VmObjectLockClass, VmObjectMutex, VmObjectReadWriteOptions, field_align, field_size, sealed,
    zx_pager_vmo_stats_t, zx_vmo_lock_state_t,
};
use super::vm_page_list::VmPageSpliceList;
use crate::kernel::types::PAddr;
use crate::ksync_kernel::CriticalMutexOrderedPolicy;
use crate::user_copy::{UserInIovec, UserInPtr, UserOutIovec, UserOutPtr};
use core::ffi::c_void;
use core::mem::{MaybeUninit, align_of, offset_of, size_of};
use core::pin::Pin;
use core::ptr::NonNull;
use fbl::{
    DoublyLinkedList, DoublyLinkedListContainable, DoublyLinkedListNode, HasRefCount, Recyclable,
    RefPtr,
};
use kalloc::AllocError;
use ksync::{KCell, LockToken};
use pin_init::{PinInit, pin_init_from_closure};
use vm_object_paged_bindings as bindings;
use zx_status::Status;
use zx_types::{zx_koid_t, zx_status_t};

/// Tag for a paged VMO's intrusive reference list (`VmObjectPaged::reference_list`),
/// binary-compatible with C++ `VmObjectPaged::ReferenceList`
/// (`fbl::DoublyLinkedListCustomTraits<VmObjectPaged*, ReferenceListTraits>`).
// Safety invariant: Private to this module; each `VmObjectPaged::reference_list_node_state` is
// linked in at most one `VmObjectPaged`'s `reference_list` under the shared `VmCowPages` lock.
struct ReferenceListTag;

/// The main VM object type, based on a copy-on-write set of pages.
///
/// Same layout as the C++ `VmObjectPaged` (asserted against `bindings::VmObjectPaged` and
/// `VmObjectPagedLayout` below). Embeds `vmo` (`VmObject`) at offset 0 so `&VmObjectPaged` /
/// `RefPtr<VmObjectPaged>` can upcast to `&VmObject` / `RefPtr<VmObject>`, and
/// `VmObject::as_paged` / `VmObject::downcast_paged` / `VmObject::recycle` can downcast back when
/// `is_paged()`.
///
/// Instances are allocated and destroyed by C++ (`VmObjectPaged::Create*`, `CreateClone`,
/// `CreateChild*`, and `~VmObjectPaged()`). Every field mutated while the object is live resides
/// inside `UnsafeCell` (`KCell`, `DoublyLinkedListNode`, `SinglyLinkedListNode`, or atomics),
/// while `vmo.canary`, `vmo.options`, `cow_pages`, `cow_range`, and struct padding are immutable
/// while live. `VmObjectPaged::VmObjectPaged` exposes full enclosing allocation provenance via
/// `rust_vm_object_expose_provenance` before publication, and [`VmObjectPaged::as_raw`] and
/// [`VmObjectPaged::recycle`] recover that exposed provenance so C++ methods and teardown never
/// write or deallocate through read-only `&VmObjectPaged` provenance.
// LINT.IfChange(VmObjectPagedLayout)
#[derive(DoublyLinkedListContainable)]
#[repr(C)]
pub struct VmObjectPaged {
    /// Embedded private base VM object at offset 0.
    vmo: VmObject,
    /// Node for the owning VMO's `reference_list`, guarded by the shared `VmCowPages` lock.
    // Safety invariant: All reads and writes to `reference_list_node_state` (including
    // `in_container()`) must occur while holding the shared `VmCowPages` lock
    // (`self.cow_pages.lock_ref()`), except at C++ construction and destruction when exclusively
    // owned and unlinked.
    #[dll_node(tag = ReferenceListTag)]
    reference_list_node_state: DoublyLinkedListNode<VmObjectPaged>,
    /// List of every reference child.
    // Safety invariant: Every entry points to a live, pinned, fully initialized C++-heap-allocated
    // `VmObjectPaged` carrying full enclosing allocation provenance (exposed via
    // `rust_vm_object_expose_provenance`), sharing this VMO's `cow_pages` lock, and is removed
    // from this list before either the reference child or `self` is destroyed.
    // `UnmanagedVmoPtr` does not implement `fbl::MutPtr`, so no mutable element references
    // are ever handed out. Note that an entry's refcount may already be zero if that reference
    // child is entering `~VmObjectPaged()` while blocked on the shared `VmCowPages` lock, so
    // callers iterating `reference_list` must not call `RefPtr::from_ref` / `AddRef` on entries.
    reference_list: KCell<
        DoublyLinkedList<UnmanagedVmoPtr<VmObjectPaged>, ReferenceListTag>,
        VmObjectLockClass,
    >,
    /// Parent pointer (may be `None`). This is a raw pointer as we have no need to hold our parent
    /// alive once they want to go away.
    // Safety invariant: Whenever `Some(p)` (observed while holding `VmObject::ChildListLock`),
    // `p` points to a live, pinned, fully initialized C++-heap-allocated `VmObjectPaged` carrying
    // full enclosing allocation provenance whose fields and `vmo` base subobject remain valid for
    // at least the duration of the `VmObject::ChildListLock` hold (parent teardown acquires
    // `VmObject::ChildListLock` in `RehomeChildrenOnDestroy` to update every child's `parent`
    // pointer before running member destructors or freeing `p`), with no conflicting mutable
    // borrows. Note that `p`'s refcount may already be zero if `p` is entering `~VmObjectPaged()`,
    // so callers must not call `AddRef` on `p` (use `MakeRefPtrUpgradeFromRaw` if upgrading).
    parent: KCell<Option<NonNull<VmObjectPaged>>, VmObjectChildListLockClass>,
    /// Backing copy-on-write page hierarchy. Immutable after construction (always non-null).
    cow_pages: RefPtr<VmCowPages>,
    /// The range in `cow_pages` that this `VmObject` references.
    ///
    /// This range can be less than the whole `VmCowPages` for a slice reference. Immutable after
    /// construction.
    cow_range: VmCowRange,
    /// A user supplied stream size that can be queried. By itself this has no semantic meaning and
    /// is only read and used specifically when requested by the user. See `set_user_stream_size`.
    user_stream_size: KCell<Option<RefPtr<StreamSizeManager>>, VmObjectLockClass>,
}
// LINT.ThenChange(
//   //zircon/kernel/vm/include/vm/vm_object_paged.h:VmObjectPagedLayout,
//   //zircon/kernel/vm/include/vm/vm_object_paged_layout.h:VmObjectPagedLayout,
// )

// Compile-time layout assertions against the C++ `VmObjectPaged` type via bindgen of
// `<vm/vm_object_paged_layout.h>`.
zr::static_assert!(size_of::<VmObjectPaged>() == size_of::<bindings::VmObjectPaged>());
zr::static_assert!(align_of::<VmObjectPaged>() == align_of::<bindings::VmObjectPaged>());
zr::static_assert!(size_of::<VmObjectPaged>() == bindings::VmObjectPagedLayout_kSize);
zr::static_assert!(align_of::<VmObjectPaged>() == bindings::VmObjectPagedLayout_kAlign);
zr::static_assert!(offset_of!(VmObjectPaged, vmo) == 0);
zr::static_assert!(
    field_size(|v: &VmObjectPaged| &v.vmo) == bindings::VmObjectPagedLayout_kVmoSize
);
zr::static_assert!(
    field_align(|v: &VmObjectPaged| &v.vmo) == bindings::VmObjectPagedLayout_kVmoAlign
);
zr::static_assert!(
    offset_of!(VmObjectPaged, reference_list_node_state)
        == bindings::VmObjectPagedLayout_kReferenceListNodeStateOffset
);
zr::static_assert!(
    field_size(|v: &VmObjectPaged| &v.reference_list_node_state)
        == bindings::VmObjectPagedLayout_kReferenceListNodeStateSize
);
zr::static_assert!(
    field_align(|v: &VmObjectPaged| &v.reference_list_node_state)
        == bindings::VmObjectPagedLayout_kReferenceListNodeStateAlign
);
zr::static_assert!(
    offset_of!(VmObjectPaged, reference_list) == bindings::VmObjectPagedLayout_kReferenceListOffset
);
zr::static_assert!(
    field_size(|v: &VmObjectPaged| &v.reference_list)
        == bindings::VmObjectPagedLayout_kReferenceListSize
);
zr::static_assert!(
    field_align(|v: &VmObjectPaged| &v.reference_list)
        == bindings::VmObjectPagedLayout_kReferenceListAlign
);
zr::static_assert!(
    offset_of!(VmObjectPaged, parent) == bindings::VmObjectPagedLayout_kParentOffset
);
zr::static_assert!(
    field_size(|v: &VmObjectPaged| &v.parent) == bindings::VmObjectPagedLayout_kParentSize
);
zr::static_assert!(
    field_align(|v: &VmObjectPaged| &v.parent) == bindings::VmObjectPagedLayout_kParentAlign
);
zr::static_assert!(
    offset_of!(VmObjectPaged, cow_pages) == bindings::VmObjectPagedLayout_kCowPagesOffset
);
zr::static_assert!(
    field_size(|v: &VmObjectPaged| &v.cow_pages) == bindings::VmObjectPagedLayout_kCowPagesSize
);
zr::static_assert!(
    field_align(|v: &VmObjectPaged| &v.cow_pages) == bindings::VmObjectPagedLayout_kCowPagesAlign
);
zr::static_assert!(
    offset_of!(VmObjectPaged, cow_range) == bindings::VmObjectPagedLayout_kCowRangeOffset
);
zr::static_assert!(
    field_size(|v: &VmObjectPaged| &v.cow_range) == bindings::VmObjectPagedLayout_kCowRangeSize
);
zr::static_assert!(
    field_align(|v: &VmObjectPaged| &v.cow_range) == bindings::VmObjectPagedLayout_kCowRangeAlign
);
zr::static_assert!(
    offset_of!(VmObjectPaged, user_stream_size)
        == bindings::VmObjectPagedLayout_kUserStreamSizeOffset
);
zr::static_assert!(
    field_size(|v: &VmObjectPaged| &v.user_stream_size)
        == bindings::VmObjectPagedLayout_kUserStreamSizeSize
);
zr::static_assert!(
    field_align(|v: &VmObjectPaged| &v.user_stream_size)
        == bindings::VmObjectPagedLayout_kUserStreamSizeAlign
);

// Manual `Send` and `Sync` impls are required because `vmo`, `reference_list_node_state`,
// `reference_list`, `parent`, `cow_pages`, and `user_stream_size` contain raw pointers or
// opaque/FFI-bridged refcounted types that do not auto-implement `Send + Sync`.
//
// SAFETY: Transferring ownership of, or destroying, a `VmObjectPaged` (including via
// `RefPtr<VmObjectPaged>`) across kernel threads is sound because neither the object nor its C++
// kernel heap allocation (`operator new`/`operator delete`) has thread-local affinity (and
// `VmObjectPaged` has no `Default` or other safe by-value constructor; `Recyclable::allocate`
// always fails, so instances only exist on the C++ kernel heap):
// - `vmo`: Embedded at offset 0 of a heap-allocated `VmObjectPaged`. Its `ref_count`
//   (`fbl::RefCounted`) and `user_id` (`RelaxedAtomicU64`) are atomic, `canary` and `options` are
//   plain data immutable while live, and its intrusive list nodes, `MappingTree`, raw pointers,
//   metadata, and `deferred_deleter` reference only kernel-global lists and heap allocations with
//   no per-thread state.
// - `reference_list_node_state`, `reference_list`: Intrusive doubly-linked list node and list
//   storing non-owning pointers to other kernel-heap `VmObjectPaged` instances sharing the same
//   `VmCowPages` lock, with no thread-local affinity.
// - `parent`: `KCell<Option<NonNull<VmObjectPaged>>, VmObjectChildListLockClass>` holds an
//   optional non-owning pointer to an ancestor `VmObjectPaged` on the kernel heap with no
//   thread-local affinity.
// - `cow_pages`: Owning `RefPtr<VmCowPages>` to an internally synchronized kernel-heap
//   `VmCowPages` (atomic `RefCountedUpgradeable` + `Lock<CriticalMutex>`), safe to transfer and
//   drop from any kernel thread in thread context.
// - `cow_range`: Plain `Copy + Send` metadata (`VmCowRange { offset: u64, len: u64 }`).
// - `user_stream_size`: `KCell<Option<RefPtr<StreamSizeManager>>, VmObjectLockClass>` holds an
//   optional owning `RefPtr` to a kernel-heap `StreamSizeManager` (`#[ref_counted]`,
//   `kalloc::DefaultAllocator`, `KMutex<TrackedMutex>`, `AtomicU64`) with no thread-local
//   affinity, safe to transfer and drop from any kernel thread in thread context.
// - Atomic refcounting and cross-thread `recycle`: `HasRefCount::ref_count` delegates to
//   `vmo.ref_count()`, whose `RefCounted::release` performs a `Release` atomic decrement paired
//   with an `Acquire` fence on the last reference so all prior accesses on other threads
//   happen-before `VmObjectPaged::recycle` -> `cpp_vm_object_paged_free` (`delete vmo`), which is
//   valid on any kernel thread in thread context.
unsafe impl Send for VmObjectPaged {}

// SAFETY: Sharing `&VmObjectPaged` concurrently across multiple kernel threads cannot cause data
// races or unsynchronized interior mutation:
// - `vmo`: `canary`, `options`, and struct padding are immutable while live; `ref_count`
//   (`fbl::RefCounted`) and `user_id` (`RelaxedAtomicU64`) use atomic operations;
//   `child_list_node`, `global_list_node`, and `deferred_deleter` are private intrusive list nodes
//   backed by internal `UnsafeCell`s and accessed only under `VmObject::ChildListLock`,
//   `ALL_VMOS.lock`, and `DEFERRED_DELETER`, respectively; and every remaining live-mutated field
//   lives inside `KCell` (`UnsafeCell`) and is accessed only while holding its respective mutex.
// - `reference_list_node_state`, `reference_list`: Backed by internal `UnsafeCell`s
//   (`DoublyLinkedListNode` and `KCell`) and accessed only while holding the shared `VmCowPages`
//   lock (`self.cow_pages.lock_ref()`), except during exclusive construction/destruction.
// - `parent`: Wrapped in `KCell<Option<NonNull<VmObjectPaged>>, VmObjectChildListLockClass>`
//   (`UnsafeCell`), with every read and write serialized by the singleton
//   `VmObject::ChildListLock`.
// - `cow_pages`: Immutable `const` `RefPtr<VmCowPages>` initialized before publication;
//   `VmCowPages` internally synchronizes all concurrent accesses via its `Lock<CriticalMutex>` and
//   atomic refcount.
// - `cow_range`: Plain `Copy + Sync` metadata initialized before publication and never mutated
//   while live.
// - `user_stream_size`: Wrapped in `KCell<Option<RefPtr<StreamSizeManager>>, VmObjectLockClass>`
//   (`UnsafeCell`), with every read and write serialized by this VMO's lock
//   (`self.cow_pages.lock_ref()`), and `StreamSizeManager` internally synchronizes concurrent
//   operations via its `KMutex<TrackedMutex>` and `AtomicU64` (`get_stream_size`).
// - Atomic refcounting and cross-thread `recycle`: Concurrent `RefPtr::from_ref`, `Clone`, and
//   `Drop` operations across threads synchronize via `vmo.ref_count()`'s atomic counter, ensuring
//   `VmObjectPaged::recycle` runs only after the final reference is released and all shared
//   borrows across threads have ended.
unsafe impl Sync for VmObjectPaged {}

// Compile-time check that `VmObjectPaged` and `RefPtr<VmObjectPaged>` implement `Send + Sync`, and
// exhaustive field destructure forcing any newly added field to be audited against the manual
// `Send`/`Sync` impls above.
const _: () = {
    const fn assert_send_sync<T: Send + Sync>(_: &T) {}
    const _: fn(&VmObjectPaged, &RefPtr<VmObjectPaged>) = |vmo_paged, ref_ptr| {
        assert_send_sync(vmo_paged);
        assert_send_sync(ref_ptr);
        let VmObjectPaged {
            vmo: _,
            reference_list_node_state: _,
            reference_list: _,
            parent: _,
            cow_pages: _,
            cow_range,
            user_stream_size: _,
        } = vmo_paged;
        assert_send_sync(cow_range);
    };
};

impl VmObjectPaged {
    /// `VmObject::options` bit indicating this paged VMO can be resized.
    pub const RESIZABLE: u32 = bindings::VmObjectPaged_kResizable;
    /// `VmObject::options` bit indicating this paged VMO is backed by contiguous physical memory.
    pub const CONTIGUOUS: u32 = bindings::VmObjectPaged_kContiguous;
    /// `VmObject::options` bit indicating this paged VMO is a child slice.
    pub const SLICE: u32 = bindings::VmObjectPaged_kSlice;
    /// `VmObject::options` bit indicating this paged VMO's pages are discardable by the kernel.
    pub const DISCARDABLE: u32 = bindings::VmObjectPaged_kDiscardable;
    /// `VmObject::options` bit indicating this paged VMO's pages are permanently pinned.
    pub const ALWAYS_PINNED: u32 = bindings::VmObjectPaged_kAlwaysPinned;
    /// `VmObject::options` bit indicating this paged VMO is a reference child.
    pub const REFERENCE: u32 = bindings::VmObjectPaged_kReference;
    /// `VmObject::options` bit indicating operations on this VMO may block on page requests.
    pub const CAN_BLOCK_ON_PAGE_REQUESTS: u32 = bindings::VmObjectPaged_kCanBlockOnPageRequests;

    /// Domain-specific conversion: returns a raw FFI pointer for `VmObjectPaged` carrying the
    /// full enclosing allocation provenance exposed at construction.
    #[inline]
    pub(super) fn as_raw(&self) -> *mut bindings::VmObjectPaged {
        // Recover the full allocation provenance exposed by `rust_vm_object_expose_provenance`
        // in `VmObjectPaged::VmObjectPaged`, rather than casting `&self` directly (which carries
        // read-only provenance over immutable fields). Every field of `VmObjectPaged` and its
        // embedded `VmObject` mutated while live resides inside `UnsafeCell`, while immutable
        // fields (`vmo.canary`, `vmo.options`, `cow_pages`, `cow_range`, and struct padding) are
        // never mutated while live.
        core::ptr::with_exposed_provenance_mut(core::ptr::from_ref(self).addr())
    }

    /// Domain-specific conversion: constructs a `RefPtr<VmObjectPaged>` from a raw FFI pointer.
    ///
    /// # Safety
    ///
    /// If `ptr` is non-null, the caller must ensure that:
    ///
    /// - `ptr` is properly aligned for `VmObjectPaged` and points to a live, fully initialized
    ///   C++-heap-allocated `VmObjectPaged` whose offset-0 allocation provenance was exposed at
    ///   construction via `rust_vm_object_expose_provenance` and that is recyclable via
    ///   `cpp_vm_object_paged_free`.
    /// - Ownership of one already-adopted reference count is transferred to the returned `RefPtr`
    ///   (the caller must not release or reuse that reference after calling `from_raw`).
    pub unsafe fn from_raw(ptr: *mut Self) -> Option<RefPtr<Self>> {
        if ptr.is_null() {
            return None;
        }
        // Recover full allocation provenance exposed at `VmObjectPaged` construction.
        let ptr = core::ptr::with_exposed_provenance_mut::<Self>(ptr.addr());
        // SAFETY: `VmObjectPaged` is `#[repr(C)]` with field-by-field layout, offset, size,
        // alignment, and representation equivalence asserted at compile time against the C++
        // `VmObjectPaged` via `VmObjectPagedLayout`. Forwarded from caller: `ptr` is non-null,
        // aligned for `VmObjectPaged`, and points to a live, fully initialized C++-heap-allocated
        // object recyclable via `cpp_vm_object_paged_free` with exposed allocation provenance and
        // one transferred, already-adopted reference count.
        Some(unsafe { RefPtr::from_raw(ptr) })
    }

    /// Consumes a `RefPtr<VmObjectPaged>` and returns a raw pointer carrying the full enclosing
    /// allocation provenance exposed at construction, transferring ownership of one reference
    /// count to the caller.
    #[inline]
    pub fn into_raw(this: RefPtr<Self>) -> *mut Self {
        // Recover full allocation provenance exposed at `VmObjectPaged` construction in case
        // `this` was created via `RefPtr::from_ref(&*paged)` with read-only provenance over
        // immutable fields.
        core::ptr::with_exposed_provenance_mut(RefPtr::into_raw(this).addr())
    }

    /// Domain-specific conversion: constructs a `&VmObjectPaged` from a raw pointer.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `ptr` is non-null, properly aligned for `VmObjectPaged`, and
    /// points to a live, fully initialized C++-heap-allocated `VmObjectPaged` (whose full
    /// enclosing allocation provenance was exposed at construction via
    /// `rust_vm_object_expose_provenance` and that is recyclable via `cpp_vm_object_paged_free`)
    /// that remains live for the lifetime `'a` with no conflicting mutable borrows or writes to
    /// immutable fields (`vmo.canary`, `vmo.options`, `cow_pages`, `cow_range`, and struct
    /// padding). Either the pointee must have a non-zero reference count for `'a`, or the caller
    /// must ensure nothing calls `RefPtr::from_ref` or `RefPtr::add_ref` on the returned
    /// `&VmObjectPaged`.
    #[inline]
    pub(super) unsafe fn from_raw_ref<'a>(ptr: *const bindings::VmObjectPaged) -> &'a Self {
        // Recover full allocation provenance exposed at `VmObjectPaged` construction.
        let ptr = core::ptr::with_exposed_provenance::<Self>(ptr.addr());
        // SAFETY: `VmObjectPaged` is `#[repr(C)]` with field-by-field layout, offset, size,
        // alignment, and representation equivalence asserted at compile time against the C++
        // `VmObjectPaged` via `VmObjectPagedLayout`, and the caller guarantees `ptr` is non-null,
        // aligned, has exposed full allocation provenance, and points to a live, initialized
        // `VmObjectPaged` valid for `'a` with no conflicting mutable borrows, writes to immutable
        // fields, or invalid `AddRef` on a zero-refcount dying object.
        unsafe { ptr.as_ref_unchecked() }
    }

    /// Returns a reference to the `VmObject` private base subobject.
    #[inline]
    pub fn vmo(&self) -> &VmObject {
        &self.vmo
    }

    /// Returns a raw pointer to this paged VMO's object lock (`VmCowPages::lock`).
    #[inline]
    pub(super) fn lock_raw(&self) -> *mut VmObjectMutex {
        self.cow_pages().lock_raw()
    }

    /// Forwards a raw C++ `VmObject::Read` call directly to `VmObjectPaged::Read` without forming
    /// an intermediate Rust slice before C++ range and cache-policy validation runs.
    ///
    /// # Safety
    ///
    /// If `is_kernel_address(ptr.addr())` and `[offset, offset + len)` passes `VmObjectPaged::Read`
    /// range and cache-policy validation with `len > 0`, then `ptr` must be valid for writing `len`
    /// bytes in kernel memory without aliasing `self`'s backing memory or concurrent conflicting
    /// accesses for the duration of the call.
    #[inline]
    pub(super) unsafe fn read_raw(
        &self,
        ptr: *mut MaybeUninit<u8>,
        offset: u64,
        len: usize,
    ) -> Result<(), Status> {
        // SAFETY: `self.as_raw()` points to a live `VmObjectPaged`, and `ptr`/`len` validity on
        // the validated copy path is forwarded from `# Safety`.
        Status::ok(unsafe {
            bindings::cpp_vm_object_paged_read(self.as_raw(), ptr.cast(), offset, len)
        })
    }

    /// Forwards a raw C++ `VmObject::Write` call directly to `VmObjectPaged::Write` without forming
    /// an intermediate Rust slice before C++ range and cache-policy validation runs.
    ///
    /// # Safety
    ///
    /// If `is_kernel_address(ptr.addr())` and `[offset, offset + len)` passes
    /// `VmObjectPaged::Write` range and cache-policy validation with `len > 0`, then `ptr` must be
    /// valid for reading `len` initialized bytes in kernel memory without concurrent conflicting
    /// mutations for the duration of the call.
    #[inline]
    pub(super) unsafe fn write_raw(
        &self,
        ptr: *const u8,
        offset: u64,
        len: usize,
    ) -> Result<(), Status> {
        // SAFETY: `self.as_raw()` points to a live `VmObjectPaged`, and `ptr`/`len` validity on
        // the validated copy path is forwarded from `# Safety`.
        Status::ok(unsafe {
            bindings::cpp_vm_object_paged_write(self.as_raw(), ptr.cast(), offset, len)
        })
    }

    /// Returns whether this paged VMO is a child slice.
    #[inline]
    pub fn is_slice(&self) -> bool {
        (self.vmo.options() & Self::SLICE) != 0
    }

    /// Returns whether this paged VMO is a reference child.
    #[inline]
    pub fn is_reference(&self) -> bool {
        (self.vmo.options() & Self::REFERENCE) != 0
    }

    /// Does this VMO have any children that can see pages owned by this VMO (i.e. pages held by
    /// its `VmCowPages` page list).
    ///
    /// # Panics
    ///
    /// Debug-asserts that `self` is not a reference child (`!self.is_reference()`).
    pub fn children_cannot_access_pages(&self) -> bool {
        // If this is a reference whose parent has gone away, then `reference_list` can contain
        // sibling references. Only consider actual children for this check.
        debug_assert!(!self.is_reference());
        ksync::lock!(let guard = self.lock());
        // There are two cases to consider here:
        // - If there is a hidden node above this node in the parent chain, this node can only be a
        // leaf in the `VmCowPages` hierarchy tree. So its page list can only be seen by any
        // references/slices, hence the check for `reference_list.is_empty()`.
        // `cow_pages.has_no_children_locked()` will always be true for this case.
        // - If there is no hidden node, then a CoW clone can exist below this node and can see its
        // pages, so we need to check for all types of children, both children represented in the
        // CoW tree, and also the reference list.
        //
        // SAFETY: `guard` holds `self`'s own VMO lock, which guards `self.reference_list`.
        unsafe { self.reference_list.get(guard.token()) }.is_empty()
            && self.cow_pages.has_no_children_locked(guard.token())
    }

    /// Returns the memory attributed to the byte range `[offset, offset + len)` in the reference
    /// owner's (`VmCowPages`) offset space.
    ///
    /// `self` must be a reference (or slice, which is a reference internally). Unlike
    /// [`VmObjectInterface::get_attributed_memory_in_reference_owner`], `offset` and `len` are not
    /// translated or clamped by a slice's window, nor are they trimmed to the owner's size. Both
    /// `offset` and `len` must be page-aligned (`page::SIZE`) without overflowing `u64`.
    ///
    /// # Panics
    ///
    /// Panics in debug builds if `!self.is_reference()`, if `offset` or `len` is not page-aligned,
    /// or if `offset + len` overflows `u64`.
    pub fn get_attributed_memory_range_in_reference_owner(
        &self,
        offset: u64,
        len: u64,
    ) -> AttributionCounts {
        debug_assert!(self.is_reference());
        let cow_pages = self.cow_pages();
        ksync::lock!(let guard = cow_pages
            .lock_ref()
            .lock_policy_with::<CriticalMutexOrderedPolicy>(cow_pages.lock_order() as usize));
        cow_pages.get_attributed_memory_in_range_locked(guard.token(), VmCowRange::new(offset, len))
    }

    /// Create a new paged VMO.
    pub fn create(
        pmm_alloc_flags: u32,
        options: u32,
        size: u64,
    ) -> Result<RefPtr<VmObjectPaged>, Status> {
        let mut status = 0;
        // SAFETY: `status` is a valid local mutable reference.
        let raw = unsafe {
            bindings::cpp_vm_object_paged_create(pmm_alloc_flags, options, size, &mut status)
        };
        Status::ok(status)?;
        // SAFETY: On `ZX_OK`, `cpp_vm_object_paged_create` exports a non-null, properly aligned
        // pointer to a freshly C++-heap-allocated, initialized `VmObjectPaged` (whose full
        // allocation provenance was exposed by `VmObjectPaged::VmObjectPaged` via
        // `rust_vm_object_expose_provenance` and that is recyclable via
        // `cpp_vm_object_paged_free`) and transfers ownership of one already-adopted reference
        // count.
        Ok(unsafe { Self::from_raw(raw.cast()) }.expect("create returned ZX_OK; must be non-null"))
    }

    /// Create a VMO backed by a contiguous range of physical memory.  The
    /// returned vmo has all of its pages committed, and does not allow
    /// decommitting them.
    pub fn create_contiguous(
        pmm_alloc_flags: u32,
        size: u64,
        alignment_log2: u8,
    ) -> Result<RefPtr<VmObjectPaged>, Status> {
        let mut status = 0;
        // SAFETY: `status` is a valid local mutable reference.
        let raw = unsafe {
            bindings::cpp_vm_object_paged_create_contiguous(
                pmm_alloc_flags,
                size,
                alignment_log2,
                &mut status,
            )
        };
        Status::ok(status)?;
        // SAFETY: On `ZX_OK`, `cpp_vm_object_paged_create_contiguous` exports a non-null, properly
        // aligned pointer to a freshly C++-heap-allocated, initialized `VmObjectPaged` (whose full
        // allocation provenance was exposed by `VmObjectPaged::VmObjectPaged` via
        // `rust_vm_object_expose_provenance` and that is recyclable via
        // `cpp_vm_object_paged_free`) and transfers ownership of one already-adopted reference
        // count.
        Ok(unsafe { Self::from_raw(raw.cast()) }
            .expect("create_contiguous returned ZX_OK; must be non-null"))
    }

    /// Create a new paged VMO backed by an external `PageSource`.
    pub fn create_external(
        src: RefPtr<PageSource>,
        options: u32,
        size: u64,
    ) -> Result<RefPtr<VmObjectPaged>, Status> {
        let mut status = 0;
        let src_raw = RefPtr::into_raw(src).cast_mut().cast();
        // SAFETY: `src_raw` transfers ownership of one `PageSource` reference count to C++, and
        // `status` is a valid local mutable reference.
        let raw = unsafe {
            bindings::cpp_vm_object_paged_create_external(src_raw, options, size, &mut status)
        };
        Status::ok(status)?;
        // SAFETY: On `ZX_OK`, `cpp_vm_object_paged_create_external` exports a non-null, properly
        // aligned pointer to a freshly C++-heap-allocated, initialized `VmObjectPaged` (whose full
        // allocation provenance was exposed by `VmObjectPaged::VmObjectPaged` via
        // `rust_vm_object_expose_provenance` and that is recyclable via
        // `cpp_vm_object_paged_free`) and transfers ownership of one already-adopted reference
        // count.
        Ok(unsafe { Self::from_raw(raw.cast()) }
            .expect("create_external returned ZX_OK; must be non-null"))
    }

    /// Resets any pager VMO modification statistics.
    pub fn reset_pager_vmo_stats(&self) {
        // SAFETY: `self.as_raw()` returns a valid `VmObjectPaged` pointer.
        unsafe { bindings::cpp_vm_object_paged_reset_pager_vmo_stats(self.as_raw()) }
    }

    /// Creates a VMO from wired pages.
    ///
    /// Creating a VMO using this method is destructive. Once the VMO is released, its
    /// pages will be released into the general purpose page pool, so it is not possible
    /// to create multiple VMOs for the same region using this method.
    ///
    /// `exclusive` indicates whether or not the created vmo should have exclusive access to
    /// the pages. If `exclusive` is true, then `data` will be unmapped from the
    /// kernel address space (unless they lie in the physmap).
    ///
    /// # Safety
    ///
    /// - If `data.len() > 0`, `data.as_ptr()` and `data.len()` must be page-aligned and `data`
    ///   must point to wired kernel memory that has not already been wrapped in a VMO.
    /// - If `exclusive` is true (or once the returned VMO is released and its pages are freed back
    ///   to the PMM), no code may access the memory through `data` (or any other alias to those
    ///   pages) after it is unmapped or freed.
    pub unsafe fn create_from_wired_pages(
        data: &'static [u8],
        exclusive: bool,
    ) -> Result<RefPtr<VmObjectPaged>, Status> {
        // SAFETY: Forwarded from `# Safety`.
        unsafe {
            Self::create_from_wired_pages_raw(NonNull::from(data).cast(), data.len(), exclusive)
        }
    }

    /// Creates a VMO from `size` bytes of wired pages starting at `data`.
    ///
    /// See [`Self::create_from_wired_pages`] for details on ownership and `exclusive`.
    ///
    /// # Safety
    ///
    /// If `size > 0`, `data` and `size` must be page-aligned and `data` must point to `size` bytes
    /// of wired kernel memory that has not already been wrapped in a VMO, and if `exclusive` is
    /// true (or once the returned VMO is released), the memory must not be accessed through `data`
    /// after it is unmapped or freed.
    pub unsafe fn create_from_wired_pages_raw(
        data: NonNull<u8>,
        size: usize,
        exclusive: bool,
    ) -> Result<RefPtr<VmObjectPaged>, Status> {
        let mut status = 0;
        // SAFETY: Caller guarantees `data` points to `size` bytes of wired kernel memory, and
        // `status` is a valid local mutable reference.
        let raw = unsafe {
            bindings::cpp_vm_object_paged_create_from_wired_pages(
                data.as_ptr().cast(),
                size,
                exclusive,
                &mut status,
            )
        };
        Status::ok(status)?;
        // SAFETY: On `ZX_OK`, `cpp_vm_object_paged_create_from_wired_pages` exports a non-null,
        // properly aligned pointer to a freshly C++-heap-allocated, initialized `VmObjectPaged`
        // (whose full allocation provenance was exposed by `VmObjectPaged::VmObjectPaged` via
        // `rust_vm_object_expose_provenance` and that is recyclable via
        // `cpp_vm_object_paged_free`) and transfers ownership of one already-adopted reference
        // count.
        Ok(unsafe { Self::from_raw(raw.cast()) }
            .expect("create_from_wired_pages_raw returned ZX_OK; must be non-null"))
    }

    /// Exposed for testing.
    pub fn debug_get_cow_pages(&self) -> Option<RefPtr<VmCowPages>> {
        Some(self.cow_pages.clone())
    }

    /// Returns a reference to this paged VMO's backing `VmCowPages`.
    #[inline]
    pub(super) fn cow_pages(&self) -> &VmCowPages {
        &self.cow_pages
    }

    /// Returns the lockdep lock order of this paged VMO's backing `VmCowPages` lock.
    #[inline]
    pub(super) fn lock_order(&self) -> u64 {
        self.cow_pages().lock_order()
    }

    /// See the comments on `PriorityChanger` for how to use this object.
    pub fn make_priority_changer(&self, delta: i64) -> impl PinInit<PriorityChanger<'_>> {
        PriorityChanger::new(self.cow_pages(), delta)
    }

    /// Constructs and returns a `DeferredOps` that can be passed into other methods on this VMO
    /// that require one. Must be constructed, and dropped, without the VMO lock held.
    #[inline]
    pub fn make_deferred_ops(&self) -> impl PinInit<DeferredOps<'_>> {
        DeferredOps::new(self.cow_pages())
    }

    /// Marks the VMO as modified if the VMO tracks modified state (only supported for pager-backed
    /// VMOs).
    ///
    /// # Safety
    ///
    /// The caller must ensure `token` witnesses ownership of `self`'s own VMO lock (not another
    /// VMO's).
    #[inline]
    pub unsafe fn mark_modified_locked(&self, token: &mut LockToken<'_, VmObjectLockClass>) {
        self.cow_pages().mark_modified_locked(token)
    }

    /// Gets a reference to a [`LookupCursor`] for the specified range in the VMO. The returned
    /// cursor and all the items returned by the cursor are only valid as long as the lock is
    /// contiguously held.
    ///
    /// The requested range must be fully inside the VMO, and if a cursor is returned the caller
    /// can assume that all offsets up to `max_len` can be queried. Pages returned by the cursor
    /// itself might be from this VMO or a parent, depending on actual cursor methods used.
    ///
    /// `offset` and `max_len` must be page-aligned, and `max_len` must be non-zero.
    ///
    /// See [`LookupCursor`].
    ///
    /// # Safety
    ///
    /// * The caller must ensure `token` is for the lock of this VMO.
    /// * The cow pages of this VMO must be `LifeCycle::Alive` and must not be a hidden node.
    /// * A method of the cursor may acquire the lock of each ancestor of those cow pages in turn,
    ///   so whenever one is called the conditions for those acquisitions must hold: the thread is
    ///   in a blockable context with no spinlocks held and no active `ChainLockTransaction`, the
    ///   caller holds the lock of none of those ancestors, and (under lockdep) every `VmCowPages`
    ///   lock the caller holds has a lock order below that of each of them.
    #[inline]
    pub unsafe fn get_lookup_cursor_locked<'a>(
        &'a self,
        token: &'a mut LockToken<'_, VmObjectLockClass>,
        offset: u64,
        max_len: u64,
    ) -> impl PinInit<LookupCursor<'a>, Status> {
        let init = move |slot: *mut LookupCursor<'a>| {
            // Move the token out of the closure, so that the cursor borrows it for `'a` rather
            // than reborrowing it for the duration of this call.
            let token = token;
            // SAFETY: Per the contract of `pin_init_from_closure`, `slot` is valid, pinned,
            // uninitialized storage for a `LookupCursor`. Per `# Safety` `token` is for the lock of
            // this VMO, and the callee's other conditions are the last two of `# Safety`.
            unsafe { self.init_lookup_cursor_locked(slot, token, offset, max_len) }
        };
        // SAFETY: `init` initializes `slot` when it returns `Ok`, and leaves it uninitialized when
        // it returns `Err`.
        unsafe { pin_init_from_closure(init) }
    }

    /// Initializes `slot` with the cursor that `get_lookup_cursor_locked` describes. On `Err`,
    /// `slot` is left uninitialized.
    ///
    /// # Safety
    ///
    /// `slot` must be valid, pinned, uninitialized storage for a `LookupCursor`, and `token` must
    /// be for the lock of this VMO. The last two conditions of `get_lookup_cursor_locked` must hold
    /// as well.
    // Out of line so that the initializer returned by `get_lookup_cursor_locked` is a single call
    // that takes its arguments in registers. Otherwise every caller keeps the captured arguments
    // on its stack for an out-of-line copy of the initializer.
    #[inline(never)]
    unsafe fn init_lookup_cursor_locked<'a>(
        &'a self,
        slot: *mut LookupCursor<'a>,
        token: &'a mut LockToken<'_, VmObjectLockClass>,
        offset: u64,
        max_len: u64,
    ) -> Result<(), Status> {
        // The cow range is `offset` and `max_len` translated by the page-aligned offset of this
        // VMO in its cow pages, so it is page aligned as `offset` and `max_len` are.
        let Some(cow_range) = self.get_cow_range(offset, max_len) else {
            core::hint::cold_path();
            return Err(Status::OUT_OF_RANGE);
        };
        // SAFETY: Per `# Safety` `slot` is valid, pinned, uninitialized storage for a
        // `LookupCursor`, and `token` is for the lock of this VMO, which is the lock of its cow
        // pages. The callee's last two conditions are the ones `# Safety` takes over from
        // `get_lookup_cursor_locked`, which states them for the cow pages of this VMO.
        unsafe { self.cow_pages().get_lookup_cursor_locked(token, cow_range).__pinned_init(slot) }
    }

    /// Translate a range in this `VmObject` to a `VmCowRange` in `cow_pages`.
    ///
    /// The translated range might extend beyond the end of the `cow_pages` object. This function
    /// will return `None` if the translated range might have included pages in `cow_pages` that
    /// should not be referenced by this `VmObject` (e.g., if this `VmObject` is a slice
    /// reference).
    #[inline]
    fn get_cow_range(&self, offset: u64, len: u64) -> Option<VmCowRange> {
        if ::range_check::in_range_max(offset, len, self.cow_range.len) {
            Some(VmCowRange::new(offset + self.cow_range.offset, len))
        } else {
            core::hint::cold_path();
            None
        }
    }

    /// Debug helper to fetch backing page pointer.
    pub fn debug_get_page(&self, offset: u64) -> Option<VmPagePtr> {
        // SAFETY: `self.as_raw()` points to a live `VmObjectPaged`.
        let raw = unsafe { bindings::cpp_vm_object_paged_debug_get_page(self.as_raw(), offset) };
        // SAFETY: `raw` is either null or a valid `vm_page_t` pointer.
        unsafe { VmPagePtr::from_ffi(raw) }
    }

    /// Converts a `RefPtr<VmObjectPaged>` into a base `RefPtr<VmObject>`.
    #[inline]
    pub fn into_vm_object(this: RefPtr<Self>) -> RefPtr<VmObject> {
        // SAFETY: `VmObject` is the offset-0 private base subobject of `VmObjectPaged` and shares
        // the exact same `RefCountedUpgradeable` counter (`VmObjectPaged::ref_count` forwards to
        // `VmObject::ref_count`). `VmObject::recycle` dispatches directly to
        // `VmObjectPaged::recycle` when `is_paged()` is true, deleting the derived `VmObjectPaged`.
        // `RefPtr::cast` consumes `this` without dereferencing, preserving the full
        // `VmObjectPaged` allocation provenance.
        unsafe { this.cast::<VmObject>() }
    }

    /// Reads data from the VMO into user vectors.
    pub fn read_user_vector(
        &self,
        user_data: UserOutIovec,
        mut offset: u64,
        mut length: usize,
    ) -> (Result<(), Status>, usize) {
        if length == 0 {
            return (Ok(()), 0);
        }
        if (length as u64) > u64::MAX - offset {
            return (Err(Status::OUT_OF_RANGE), 0);
        }

        let mut total = 0usize;
        let mut status = user_data.for_each(|ptr, mut capacity| {
            if capacity > length {
                capacity = length;
            }

            let (read_status, chunk_actual) =
                self.read_user(ptr, offset, capacity, VmObjectReadWriteOptions::NONE);

            // Always add `chunk_actual` since some bytes may have been transferred, even on error
            total += chunk_actual;
            if let Err(status) = read_status {
                return status;
            }

            debug_assert!(chunk_actual == capacity);

            offset += chunk_actual as u64;
            length -= chunk_actual;
            if length > 0 { Status::NEXT } else { Status::STOP }
        });

        // Return `Status::BUFFER_TOO_SMALL` if all of `length` was not transferred.
        if status.is_ok() && length > 0 {
            status = Err(Status::BUFFER_TOO_SMALL);
        }

        (status, total)
    }

    /// Writes data from user vectors into the VMO.
    pub fn write_user_vector(
        &self,
        user_data: UserInIovec,
        offset: u64,
        length: usize,
    ) -> (Result<(), Status>, usize) {
        self.write_user_vector_impl(user_data, offset, length, None)
    }

    /// Writes data from user vectors into the VMO with progress callback.
    pub fn write_user_vector_with_progress<F: FnMut(u64, usize)>(
        &self,
        user_data: UserInIovec,
        offset: u64,
        length: usize,
        mut on_bytes_transferred: F,
    ) -> (Result<(), Status>, usize) {
        self.write_user_vector_impl(user_data, offset, length, Some(&mut on_bytes_transferred))
    }

    fn write_user_vector_impl(
        &self,
        user_data: UserInIovec,
        mut offset: u64,
        mut length: usize,
        mut on_bytes_transferred: Option<&mut dyn FnMut(u64, usize)>,
    ) -> (Result<(), Status>, usize) {
        if length == 0 {
            return (Ok(()), 0);
        }
        if (length as u64) > u64::MAX - offset {
            return (Err(Status::OUT_OF_RANGE), 0);
        }

        let mut total = 0usize;
        let mut status = user_data.for_each(|ptr, mut capacity| {
            if capacity > length {
                capacity = length;
            }

            let (write_status, chunk_actual) = self.write_user_bytes(
                ptr.reinterpret::<u8>(),
                offset,
                capacity,
                VmObjectReadWriteOptions::NONE,
                on_bytes_transferred.as_mut().map(|cb| &mut **cb as &mut dyn FnMut(u64, usize)),
            );

            // Always add `chunk_actual` since some bytes may have been transferred, even on error
            total += chunk_actual;
            if let Err(status) = write_status {
                return status;
            }

            debug_assert!(chunk_actual == capacity);

            offset += chunk_actual as u64;
            length -= chunk_actual;
            if length > 0 { Status::NEXT } else { Status::STOP }
        });

        // Return `Status::BUFFER_TOO_SMALL` if all of `length` was not transferred.
        if status.is_ok() && length > 0 {
            status = Err(Status::BUFFER_TOO_SMALL);
        }

        (status, total)
    }

    /// Unmaps pages in the given range and invokes `cb` atomically while holding the VMO lock.
    pub fn unmap_pages_and_call<F: FnOnce()>(&self, offset: u64, length: u64, cb: F) {
        struct Ctx<F: FnOnce()> {
            cb: Option<F>,
        }

        /// # Safety
        ///
        /// `ctx` must point to a valid `Ctx<F>` on the caller's stack for the duration of the FFI
        /// call.
        unsafe extern "C" fn trampoline<F: FnOnce()>(ctx: *mut core::ffi::c_void) {
            // SAFETY: `ctx` points to `Ctx<F>` on caller's stack.
            let ctx = unsafe { &mut *ctx.cast::<Ctx<F>>() };
            if let Some(cb) = ctx.cb.take() {
                cb();
            }
        }

        let mut ctx = Ctx { cb: Some(cb) };
        let cookie = (&raw mut ctx).cast::<core::ffi::c_void>();
        // SAFETY: `self.as_raw()` is a valid `VmObjectPaged`, and `cookie` points to `ctx` on the
        // stack for the synchronous call.
        unsafe {
            bindings::cpp_vm_object_paged_unmap_and_call(
                self.as_raw(),
                offset,
                length,
                Some(trampoline::<F>),
                cookie,
            );
        }
    }

    /// Acquires this VMO's lock and queries the user defined stream size.
    pub fn user_stream_size(&self) -> Option<u64> {
        ksync::lock!(let guard = self.lock());
        // SAFETY: `guard` holds `self`'s own VMO lock.
        unsafe { self.user_stream_size_locked(guard.token()) }
    }

    /// Queries the user defined stream size, which is distinct from the VMO size.
    ///
    /// Stream size is byte-aligned and is not guaranteed to be in the range of the VMO. The lock
    /// does not guard the user changing the value via a syscall, so multiple calls under the same
    /// lock acquisition can have different results.
    ///
    /// # Safety
    ///
    /// The caller must ensure `token` witnesses ownership of `self`'s own VMO lock (not another
    /// VMO's).
    #[inline]
    pub unsafe fn user_stream_size_locked(
        &self,
        token: &LockToken<'_, VmObjectLockClass>,
    ) -> Option<u64> {
        // SAFETY: Per `# Safety`, `token` witnesses ownership of `self`'s own VMO lock, which
        // guards `self.user_stream_size`.
        let user_stream_size = unsafe { self.user_stream_size.get(token) }.as_ref()?;
        Some(user_stream_size.get_stream_size())
    }

    /// Returns true if this VMO's lock is currently held by the calling thread.
    #[inline]
    pub(super) fn lock_is_held(&self) -> bool {
        self.cow_pages.lock_is_held()
    }

    /// Acquires this VMO's lock and calculates the minimum of the VMO size and the page-aligned
    /// user stream size.
    pub fn saturating_stream_size(&self) -> Option<u64> {
        ksync::lock!(let guard = self.lock());
        // SAFETY: `guard` holds `self`'s own VMO lock.
        unsafe { self.saturating_stream_size_locked(guard.token()) }
    }

    /// Calculates the minimum of the VMO size and the page-aligned user stream size.
    ///
    /// # Safety
    ///
    /// The caller must ensure `token` witnesses ownership of `self`'s own VMO lock (not another
    /// VMO's).
    #[inline]
    pub unsafe fn saturating_stream_size_locked(
        &self,
        token: &LockToken<'_, VmObjectLockClass>,
    ) -> Option<u64> {
        // SAFETY: Per `# Safety`, `token` witnesses ownership of `self`'s own VMO lock.
        let user_stream_size = unsafe { self.user_stream_size_locked(token) }?;

        // SAFETY: Per `# Safety`, `token` witnesses ownership of `self`'s own VMO lock.
        let vmo_size = unsafe { self.size_locked(token) };

        // If user stream size is larger, trim to the VMO.
        // TODO(https://fxbug.dev/380960681): remove check when stream size <= VMO size invariant is
        // enforced.
        if user_stream_size > vmo_size {
            core::hint::cold_path();
            return Some(vmo_size);
        }

        Some(::page::round_up(user_stream_size as usize) as u64)
    }

    /// Apply the specified operation to all mappings in the given range.
    ///
    /// # Safety
    ///
    /// - The caller must ensure `token` witnesses ownership of `self`'s own VMO lock (shared with
    ///   `self.cow_pages`, not another VMO's).
    /// - `range` must be page-aligned and satisfy `VmObject::range_change_update_mappings_locked`'s
    ///   safety preconditions (in particular, it may not include pages mapped in the kernel
    ///   address space without `VMAR_FLAG_DEBUG_DYNAMIC_KERNEL_MAPPING`).
    ///
    /// # Safety-usable invariant
    ///
    /// Does not call `RefPtr::from_ref` or `RefPtr::add_ref` on `self` (or any reference child),
    /// and does not modify `VmCowPages` page lists, remove pages from `pmm_page_queues()`, or
    /// release `self`'s lock.
    #[inline]
    pub unsafe fn range_change_update_locked(
        &self,
        range: VmCowRange,
        op: RangeChangeOp,
        _token: &LockToken<'_, VmCowPagesLockClass>,
    ) {
        // SAFETY: `self.as_raw()` points to a live `VmObjectPaged`, and per `# Safety`, `_token`
        // witnesses ownership of `self`'s own VMO lock (shared with its `VmCowPages`) and `range`
        // satisfies `RangeChangeUpdateLocked`'s preconditions.
        unsafe {
            bindings::cpp_vm_object_paged_range_change_update_locked(
                self.as_raw(),
                range.offset,
                range.len,
                op,
            )
        }
    }
    /// Slow path of `VmObjectInterface::child_type` for non-slice, non-reference VMOs.
    ///
    /// Outlined so the lock-free `is_slice()` / `is_reference()` fast paths do not allocate a
    /// `GuardSlot` on the stack (or SafeStack) in `child_type`'s prologue.
    #[inline(never)]
    fn cow_clone_or_not_child(&self) -> ChildType {
        ksync::lock!(let guard = self.vmo.child_list_lock().lock());
        // SAFETY: `guard` holds the singleton `VmObject::ChildListLock`, which guards
        // `self.parent`.
        if unsafe { self.parent.get(guard.token()) }.is_some() {
            ChildType::kCowClone
        } else {
            ChildType::kNotChild
        }
    }
}

// SAFETY: `VmObjectPaged` upholds every `VmObjectInterface` contract relied upon by unsafe code.
unsafe impl sealed::Sealed for VmObjectPaged {}

impl VmObjectInterface for VmObjectPaged {
    #[inline]
    fn vmo(&self) -> &VmObject {
        VmObjectPaged::vmo(self)
    }

    #[inline]
    fn lock_ref(&self) -> &VmObjectMutex {
        self.cow_pages().lock_ref()
    }

    #[inline]
    unsafe fn size_locked(&self, token: &LockToken<'_, VmObjectLockClass>) -> u64 {
        // If this `VmObject` has a limit to the pages it references from `cow_pages`, then that
        // limit determines the size of this object rather than the size of the whole `cow_pages`
        // object.
        core::cmp::min(self.cow_pages.size_locked(token), self.cow_range.len)
    }

    #[inline]
    fn is_resizable(&self) -> bool {
        (self.vmo.options() & Self::RESIZABLE) != 0
    }

    #[inline]
    fn is_discardable(&self) -> bool {
        (self.vmo.options() & Self::DISCARDABLE) != 0
    }

    #[inline]
    fn is_contiguous(&self) -> bool {
        (self.vmo.options() & Self::CONTIGUOUS) != 0
    }

    #[inline]
    fn is_stream_compatible(&self) -> bool {
        !self.is_contiguous()
    }

    #[inline]
    fn is_user_pager_backed(&self) -> bool {
        self.cow_pages().is_root_source_user_pager_backed()
    }

    #[inline]
    fn is_dirty_tracked(&self) -> bool {
        self.cow_pages().is_dirty_tracked()
    }

    fn resize(&self, size: u64) -> Result<(), Status> {
        // SAFETY: `self.as_raw()` returns a valid `VmObjectPaged` pointer.
        let status = unsafe { bindings::cpp_vm_object_paged_resize(self.as_raw(), size) };
        Status::ok(status)
    }

    fn commit_range(&self, offset: u64, len: u64) -> Result<(), Status> {
        // SAFETY: `self.as_raw()` returns a valid `VmObjectPaged` pointer.
        let status =
            unsafe { bindings::cpp_vm_object_paged_commit_range(self.as_raw(), offset, len) };
        Status::ok(status)
    }

    fn commit_range_pinned(&self, offset: u64, len: u64, write: bool) -> Result<(), Status> {
        // SAFETY: `self.as_raw()` returns a valid `VmObjectPaged` pointer.
        let status = unsafe {
            bindings::cpp_vm_object_paged_commit_range_pinned(self.as_raw(), offset, len, write)
        };
        Status::ok(status)
    }

    fn prefetch_range(&self, offset: u64, len: u64) -> Result<(), Status> {
        // SAFETY: `self.as_raw()` returns a valid `VmObjectPaged` pointer.
        let status =
            unsafe { bindings::cpp_vm_object_paged_prefetch_range(self.as_raw(), offset, len) };
        Status::ok(status)
    }

    fn decommit_range(&self, offset: u64, len: u64) -> Result<(), Status> {
        // SAFETY: `self.as_raw()` returns a valid `VmObjectPaged` pointer.
        let status =
            unsafe { bindings::cpp_vm_object_paged_decommit_range(self.as_raw(), offset, len) };
        Status::ok(status)
    }

    fn zero_range(&self, offset: u64, len: u64) -> Result<(), Status> {
        // SAFETY: `self.as_raw()` points to a live `VmObjectPaged`.
        let status =
            unsafe { bindings::cpp_vm_object_paged_zero_range(self.as_raw(), offset, len) };
        Status::ok(status)
    }

    fn zero_range_untracked(&self, offset: u64, len: u64) -> Result<(), Status> {
        // SAFETY: `self.as_raw()` points to a live `VmObjectPaged`.
        let status = unsafe {
            bindings::cpp_vm_object_paged_zero_range_untracked(self.as_raw(), offset, len)
        };
        Status::ok(status)
    }

    fn unpin(&self, offset: u64, len: u64) {
        // SAFETY: `self.as_raw()` returns a valid `VmObjectPaged` pointer.
        unsafe {
            bindings::cpp_vm_object_paged_unpin(self.as_raw(), offset, len);
        }
    }

    #[inline]
    fn debug_is_range_pinned(&self, offset: u64, len: u64) -> bool {
        // SAFETY: `self.as_raw()` returns a valid `VmObjectPaged` pointer.
        unsafe { bindings::cpp_vm_object_paged_debug_is_range_pinned(self.as_raw(), offset, len) }
    }

    fn try_lock_range(&self, offset: u64, len: u64) -> Result<(), Status> {
        // SAFETY: `self.as_raw()` points to a live `VmObjectPaged`.
        let status =
            unsafe { bindings::cpp_vm_object_paged_try_lock_range(self.as_raw(), offset, len) };
        Status::ok(status)
    }

    fn lock_range(&self, offset: u64, len: u64) -> Result<zx_vmo_lock_state_t, Status> {
        let mut lock_state = MaybeUninit::uninit();
        // SAFETY: `self.as_raw()` points to a live `VmObjectPaged` and out-pointer is valid for
        // writing.
        let status = unsafe {
            bindings::cpp_vm_object_paged_lock_range(
                self.as_raw(),
                offset,
                len,
                lock_state.as_mut_ptr(),
            )
        };
        Status::ok(status)?;
        // SAFETY: `cpp_vm_object_paged_lock_range` initialized `lock_state` when returning `ZX_OK`.
        Ok(unsafe { lock_state.assume_init() })
    }

    fn unlock_range(&self, offset: u64, len: u64) -> Result<(), Status> {
        // SAFETY: `self.as_raw()` points to a live `VmObjectPaged`.
        let status =
            unsafe { bindings::cpp_vm_object_paged_unlock_range(self.as_raw(), offset, len) };
        Status::ok(status)
    }

    fn read<'a>(
        &self,
        offset: u64,
        data: &'a mut [MaybeUninit<u8>],
    ) -> Result<&'a mut [u8], Status> {
        // `VmObjectPaged::Read` unconditionally checks `is_kernel_address(ptr)` even when
        // `len == 0`, so pass a valid kernel stack pointer for empty slices (whose `as_mut_ptr()`
        // is a dangling non-null sentinel like `0x1`).
        let mut dummy = MaybeUninit::<u8>::uninit();
        let ptr: *mut c_void =
            if data.is_empty() { dummy.as_mut_ptr().cast() } else { data.as_mut_ptr().cast() };
        // SAFETY: `self.as_raw()` points to a live `VmObjectPaged`, and `ptr` is a valid kernel
        // pointer valid for writing `data.len()` bytes (or points to `dummy` when
        // `data.is_empty()`, in which case C++ writes 0 bytes).
        let status =
            unsafe { bindings::cpp_vm_object_paged_read(self.as_raw(), ptr, offset, data.len()) };
        Status::ok(status)?;
        // SAFETY: When `cpp_vm_object_paged_read` returns `ZX_OK`, all `data.len()` bytes in `data`
        // have been initialized by the kernel.
        Ok(unsafe { data.assume_init_mut() })
    }

    fn write(&self, offset: u64, data: &[u8]) -> Result<(), Status> {
        // `VmObjectPaged::Write` unconditionally checks `is_kernel_address(ptr)` even when
        // `len == 0`, so pass a valid kernel stack pointer for empty slices (whose `as_ptr()` is a
        // dangling non-null sentinel like `0x1`).
        let dummy = 0u8;
        let ptr: *const c_void =
            if data.is_empty() { core::ptr::from_ref(&dummy).cast() } else { data.as_ptr().cast() };
        // SAFETY: `self.as_raw()` returns a valid `VmObjectPaged` pointer, and `ptr` is a valid
        // kernel pointer to `data.len()` bytes of valid memory (or points to `dummy` when
        // `data.is_empty()`, in which case C++ reads 0 bytes).
        let status =
            unsafe { bindings::cpp_vm_object_paged_write(self.as_raw(), ptr, offset, data.len()) };
        Status::ok(status)
    }

    fn read_user_bytes(
        &self,
        buffer: UserOutPtr<u8>,
        offset: u64,
        size: usize,
        options: VmObjectReadWriteOptions,
    ) -> (Result<(), Status>, usize) {
        let mut out_actual = 0usize;
        // SAFETY: `self.as_raw()` returns a valid `VmObjectPaged` pointer, and `out_actual` points
        // to stack-allocated memory.
        let status = unsafe {
            bindings::cpp_vm_object_paged_read_user(
                self.as_raw(),
                buffer.as_ptr().cast(),
                offset,
                size,
                options.bits(),
                &mut out_actual,
            )
        };
        (Status::ok(status), out_actual)
    }

    fn write_user_bytes(
        &self,
        buffer: UserInPtr<u8>,
        offset: u64,
        size: usize,
        options: VmObjectReadWriteOptions,
        mut on_bytes_transferred: Option<&mut dyn FnMut(u64, usize)>,
    ) -> (Result<(), Status>, usize) {
        /// # Safety
        ///
        /// `ctx` must be a valid non-null pointer to `&mut dyn FnMut(u64, usize)` on the stack for
        /// the duration of the synchronous FFI call.
        unsafe extern "C" fn progress_trampoline(ctx: *mut c_void, offset: u64, len: usize) {
            // SAFETY: `ctx` points to the live `&mut dyn FnMut(u64, usize)` passed below.
            let cb = unsafe { &mut *ctx.cast::<&mut dyn FnMut(u64, usize)>() };
            (**cb)(offset, len);
        }

        let (progress_cb, ctx): (
            Option<unsafe extern "C" fn(*mut c_void, u64, usize)>,
            *mut c_void,
        ) = match on_bytes_transferred.as_mut() {
            Some(cb) => (Some(progress_trampoline), core::ptr::from_mut(cb).cast()),
            None => (None, core::ptr::null_mut()),
        };

        let mut out_actual = 0usize;
        // SAFETY: `self.as_raw()` is a valid `VmObjectPaged` pointer, `out_actual` points to
        // stack-allocated memory, and `ctx` is null or points to a live callback reference for the
        // synchronous FFI call.
        let status = unsafe {
            bindings::cpp_vm_object_paged_write_user(
                self.as_raw(),
                buffer.as_ptr().cast(),
                offset,
                size,
                options.bits(),
                progress_cb,
                ctx,
                &mut out_actual,
            )
        };
        (Status::ok(status), out_actual)
    }

    fn lookup_pages(
        &self,
        offset: u64,
        len: u64,
        mut lookup_fn: &mut dyn FnMut(u64, PAddr) -> Status,
    ) -> Result<(), Status> {
        /// # Safety
        ///
        /// `ctx` must point to a valid `&mut dyn FnMut(u64, PAddr) -> Status` on the stack for the
        /// duration of the C++ FFI lookup callback.
        unsafe extern "C" fn lookup_callback_shim(
            ctx: *mut c_void,
            offset: u64,
            paddr: u64,
        ) -> zx_status_t {
            // SAFETY: `ctx` is guaranteed by `cpp_vm_object_paged_lookup` to be the non-null
            // `ctx_ptr` passed below, pointing to a live `&mut dyn FnMut(u64, PAddr) -> Status`.
            let cb = unsafe { &mut *ctx.cast::<&mut dyn FnMut(u64, PAddr) -> Status>() };
            (**cb)(offset, paddr.into()).into_raw()
        }

        let ctx_ptr: *mut c_void = core::ptr::from_mut(&mut lookup_fn).cast();
        // SAFETY: `self.as_raw()` points to a live `VmObjectPaged`, and `ctx_ptr` remains valid for
        // the duration of the synchronous FFI call.
        let status = unsafe {
            bindings::cpp_vm_object_paged_lookup(
                self.as_raw(),
                offset,
                len,
                ctx_ptr,
                Some(lookup_callback_shim),
            )
        };
        Status::ok(status)
    }

    fn lookup_contiguous(&self, offset: u64, len: u64) -> Result<PAddr, Status> {
        let mut paddr = 0;
        // SAFETY: `self.as_raw()` points to a live `VmObjectPaged`, and `paddr` points to valid
        // stack storage for writing.
        let status = unsafe {
            bindings::cpp_vm_object_paged_lookup_contiguous(self.as_raw(), offset, len, &mut paddr)
        };
        Status::ok(status)?;
        Ok(PAddr(paddr))
    }

    fn take_pages(
        &self,
        offset: u64,
        len: u64,
        pages: Pin<&mut VmPageSpliceList>,
    ) -> Result<(), Status> {
        // SAFETY: `self.as_raw()` points to a live `VmObjectPaged`, and `pages.as_raw()` points to
        // a live `VmPageSpliceList`.
        let status = unsafe {
            bindings::cpp_vm_object_paged_take_pages(self.as_raw(), offset, len, pages.as_raw())
        };
        Status::ok(status)
    }

    fn supply_pages(
        &self,
        offset: u64,
        len: u64,
        pages: Pin<&mut VmPageSpliceList>,
        options: SupplyOptions,
    ) -> Result<(), Status> {
        // SAFETY: `self.as_raw()` points to a live `VmObjectPaged`, and `pages.as_raw()` points to
        // a live `VmPageSpliceList`.
        let status = unsafe {
            bindings::cpp_vm_object_paged_supply_pages(
                self.as_raw(),
                offset,
                len,
                pages.as_raw(),
                options,
            )
        };
        Status::ok(status)
    }

    fn fail_page_requests(
        &self,
        offset: u64,
        len: u64,
        error_status: Status,
    ) -> Result<(), Status> {
        // SAFETY: `self.as_raw()` points to a live `VmObjectPaged`.
        let status = unsafe {
            bindings::cpp_vm_object_paged_fail_page_requests(
                self.as_raw(),
                offset,
                len,
                error_status.into_raw(),
            )
        };
        Status::ok(status)
    }

    fn dirty_pages(&self, offset: u64, len: u64) -> Result<(), Status> {
        // SAFETY: `self.as_raw()` points to a live `VmObjectPaged`.
        let status =
            unsafe { bindings::cpp_vm_object_paged_dirty_pages(self.as_raw(), offset, len) };
        Status::ok(status)
    }

    fn enumerate_dirty_ranges_raw(
        &self,
        offset: u64,
        len: u64,
        mut dirty_range_fn: &mut dyn FnMut(u64, u64, bool) -> Result<(), Status>,
    ) -> Result<(), Status> {
        /// # Safety
        ///
        /// `ctx` must point to a valid `&mut dyn FnMut(u64, u64, bool) -> Result<(), Status>` on
        /// the stack for the duration of the C++ FFI callback.
        unsafe extern "C" fn dirty_range_callback_shim(
            ctx: *mut c_void,
            range_offset: u64,
            range_len: u64,
            range_is_zero: bool,
        ) -> zx_status_t {
            // SAFETY: `ctx` is guaranteed by `cpp_vm_object_paged_enumerate_dirty_ranges` to be the
            // non-null `ctx_ptr` passed below.
            let cb =
                unsafe { &mut *ctx.cast::<&mut dyn FnMut(u64, u64, bool) -> Result<(), Status>>() };
            Status::result_into_raw((**cb)(range_offset, range_len, range_is_zero))
        }

        let ctx_ptr: *mut c_void = core::ptr::from_mut(&mut dirty_range_fn).cast();
        // SAFETY: `self.as_raw()` points to a live `VmObjectPaged`, and `ctx_ptr` remains valid for
        // the synchronous FFI call.
        let status = unsafe {
            bindings::cpp_vm_object_paged_enumerate_dirty_ranges(
                self.as_raw(),
                offset,
                len,
                ctx_ptr,
                Some(dirty_range_callback_shim),
            )
        };
        Status::ok(status)
    }

    fn query_pager_vmo_stats(&self, reset: bool) -> Result<zx_pager_vmo_stats_t, Status> {
        ksync::lock!(let mut guard = self.cow_pages().lock());
        self.cow_pages().query_pager_vmo_stats_locked(guard.as_mut().token_mut(), reset)
    }

    fn writeback_begin(&self, offset: u64, len: u64, is_zero_range: bool) -> Result<(), Status> {
        // SAFETY: `self.as_raw()` points to a live `VmObjectPaged`.
        let status = unsafe {
            bindings::cpp_vm_object_paged_writeback_begin(self.as_raw(), offset, len, is_zero_range)
        };
        Status::ok(status)
    }

    fn writeback_end(&self, offset: u64, len: u64) -> Result<(), Status> {
        // SAFETY: `self.as_raw()` points to a live `VmObjectPaged`.
        let status =
            unsafe { bindings::cpp_vm_object_paged_writeback_end(self.as_raw(), offset, len) };
        Status::ok(status)
    }

    fn hint_range(&self, offset: u64, len: u64, hint: EvictionHint) -> Result<(), Status> {
        // SAFETY: `self.as_raw()` points to a live `VmObjectPaged`.
        let status =
            unsafe { bindings::cpp_vm_object_paged_hint_range(self.as_raw(), offset, len, hint) };
        Status::ok(status)
    }

    fn commit_high_priority_pages(&self, offset: u64, len: u64) {
        // SAFETY: `self.as_raw()` points to a live `VmObjectPaged`.
        unsafe {
            bindings::cpp_vm_object_paged_commit_high_priority_pages(self.as_raw(), offset, len)
        }
    }

    fn set_user_stream_size(&self, ssm: Option<RefPtr<StreamSizeManager>>) {
        // Drop any replaced `StreamSizeManager` after releasing `self.lock()`.
        let _old = {
            ksync::lock!(let mut guard = self.lock());
            // SAFETY: `guard` holds `self`'s own VMO lock, which guards `self.user_stream_size`.
            core::mem::replace(
                unsafe { self.user_stream_size.get_mut(guard.as_mut().token_mut()) },
                ssm,
            )
        };
    }

    fn parent_user_id(&self) -> u64 {
        ksync::lock!(let guard = self.vmo.child_list_lock().lock());
        // SAFETY: `guard` holds the singleton `VmObject::ChildListLock`, which guards
        // `self.parent`.
        if let Some(parent) = *unsafe { self.parent.get(guard.token()) } {
            // SAFETY: By `VmObjectPaged::parent`'s safety invariant, while
            // `VmObject::ChildListLock` is held, `parent` points to a live, pinned, fully
            // initialized `VmObjectPaged` whose `vmo` base subobject and `user_id` atomic remain
            // valid (parent teardown acquires `ChildListLock` in `RehomeChildrenOnDestroy` before
            // running member destructors or freeing `parent`), with no conflicting mutable
            // borrows.
            return unsafe { parent.as_ref() }.vmo.user_id();
        }
        0
    }

    fn debug_lookup_depth(&self) -> u32 {
        ksync::lock!(let guard = self.cow_pages().lock());
        self.cow_pages().debug_lookup_depth_locked(guard.token())
    }

    fn dump(&self, depth: u32, verbose: bool) {
        // SAFETY: `self.as_raw()` returns a valid `VmObjectPaged` pointer.
        unsafe {
            bindings::cpp_vm_object_paged_dump(self.as_raw(), depth, verbose);
        }
    }

    fn cache_op(&self, offset: u64, len: u64, op: CacheOpType) -> Result<(), Status> {
        // SAFETY: `self.as_raw()` returns a valid `VmObjectPaged` pointer.
        let status =
            unsafe { bindings::cpp_vm_object_paged_cache_op(self.as_raw(), offset, len, op) };
        Status::ok(status)
    }

    unsafe fn set_mapping_cache_policy(&self, cache_policy: ArchMmuFlags) -> Result<(), Status> {
        // SAFETY: `self.as_raw()` returns a valid `VmObjectPaged` pointer, and the caller upholds
        // cache policy appropriateness.
        let status = unsafe {
            bindings::cpp_vm_object_paged_set_mapping_cache_policy(self.as_raw(), cache_policy)
        };
        Status::ok(status)
    }

    fn create_clone(
        &self,
        resizable: Resizability,
        snapshot_type: SnapshotType,
        offset: u64,
        size: u64,
        copy_name: bool,
    ) -> Result<RefPtr<VmObject>, Status> {
        let mut status = 0;
        // SAFETY: `self.as_raw()` returns a valid `VmObjectPaged` pointer and `status` is valid for
        // writing.
        let raw = unsafe {
            bindings::cpp_vm_object_paged_create_clone(
                self.as_raw(),
                resizable,
                snapshot_type,
                offset,
                size,
                copy_name,
                &mut status,
            )
        };
        Status::ok(status)?;
        // SAFETY: On `ZX_OK`, `cpp_vm_object_paged_create_clone` exports a non-null, properly
        // aligned pointer to the offset-0 `VmObject` base subobject of a live heap-allocated
        // `VmObjectPaged` (whose enclosing provenance was exposed at construction) and transfers
        // ownership of one reference count.
        let clone = unsafe { VmObject::from_raw(raw) };
        Ok(clone.expect("clone returned ZX_OK; must be non-null"))
    }

    fn create_child_slice(
        &self,
        offset: u64,
        size: u64,
        copy_name: bool,
    ) -> Result<RefPtr<VmObject>, Status> {
        let mut status = 0;
        // SAFETY: `self.as_raw()` returns a valid `VmObjectPaged` pointer and `status` is valid for
        // writing.
        let raw = unsafe {
            bindings::cpp_vm_object_paged_create_child_slice(
                self.as_raw(),
                offset,
                size,
                copy_name,
                &mut status,
            )
        };
        Status::ok(status)?;
        // SAFETY: On `ZX_OK`, `cpp_vm_object_paged_create_child_slice` exports a non-null,
        // properly aligned pointer to the offset-0 `VmObject` base subobject of a live
        // heap-allocated `VmObjectPaged` (whose enclosing provenance was exposed at construction)
        // and transfers ownership of one reference count.
        let slice = unsafe { VmObject::from_raw(raw) };
        Ok(slice.expect("create_child_slice returned ZX_OK; must be non-null"))
    }

    fn create_child_reference(
        &self,
        resizable: Resizability,
        offset: u64,
        size: u64,
        copy_name: bool,
    ) -> Result<(RefPtr<VmObject>, bool), Status> {
        let mut status = 0;
        let mut first_child = false;
        // SAFETY: `self.as_raw()` points to a live `VmObjectPaged`, and `first_child` and `status`
        // are valid pointers to local stack memory for writing.
        let raw = unsafe {
            bindings::cpp_vm_object_paged_create_child_reference(
                self.as_raw(),
                resizable,
                offset,
                size,
                copy_name,
                &mut first_child,
                &mut status,
            )
        };
        Status::ok(status)?;
        // SAFETY: On `ZX_OK`, `cpp_vm_object_paged_create_child_reference` exports a non-null,
        // properly aligned pointer to the offset-0 `VmObject` base subobject of a live
        // heap-allocated `VmObjectPaged` (whose enclosing provenance was exposed at construction)
        // and transfers ownership of one reference count.
        let child = unsafe { VmObject::from_raw(raw) };
        Ok((child.expect("create_child_reference returned ZX_OK; must be non-null"), first_child))
    }

    fn child_type(&self) -> ChildType {
        // Slices are implemented as references internally so for the purposes of reporting the
        // expected type back to the user the slice check must be done before the plain reference
        // check.
        if self.is_slice() {
            return ChildType::kSlice;
        }
        if self.is_reference() {
            return ChildType::kReference;
        }
        self.cow_clone_or_not_child()
    }

    fn heap_allocation_bytes(&self) -> usize {
        ksync::lock!(let guard = self.cow_pages().lock());
        self.cow_pages().heap_allocation_bytes_locked(guard.token()) as usize
    }

    fn reclamation_event_count(&self) -> u64 {
        ksync::lock!(let guard = self.cow_pages().lock());
        self.cow_pages().reclamation_event_count_locked(guard.token())
    }

    unsafe fn get_page(
        &self,
        offset: u64,
        pf_flags: u32,
        page_request: Option<Pin<&MultiPageRequest>>,
    ) -> Result<(VmPagePtr, PAddr), Status> {
        let req_ptr = match page_request {
            Some(req) => req.as_raw(),
            None => core::ptr::null_mut(),
        };
        let mut page_ptr = core::ptr::null_mut();
        let mut paddr: zx_types::zx_paddr_t = 0;
        // SAFETY: `self.as_raw()` points to a live `VmObjectPaged`, and `page_ptr` and `paddr`
        // point to stack storage valid for writing. By the `VmObjectInterface::get_page` `# Safety`
        // contract, whenever any `FAULT_MASK` bit is set, `req_ptr` is non-null and points to a
        // pinned `MultiPageRequest` holding no conflicting active request.
        let status = unsafe {
            bindings::cpp_vm_object_paged_get_page(
                self.as_raw(),
                offset,
                pf_flags,
                req_ptr,
                &mut page_ptr,
                &mut paddr,
            )
        };
        Status::ok(status)?;
        // SAFETY: `page_ptr` points to a live `vm_page_t` returned by `GetPage` on `ZX_OK`.
        let page = unsafe { VmPagePtr::from_ffi(page_ptr) }.expect("page pointer is non-null");
        Ok((page, PAddr(paddr)))
    }

    fn get_page_blocking(&self, offset: u64, pf_flags: u32) -> Result<(VmPagePtr, PAddr), Status> {
        // TODO(https://fxbug.dev/42175933): Enforce no locks held as this might wait whilst
        // holding a lock.
        pin_init::stack_pin_init!(let page_request = MultiPageRequest::new());
        loop {
            // SAFETY: `page_request` is unconditionally `Some` and points to a stack-pinned
            // `MultiPageRequest` constructed with `early_wake = false` and no active request. The
            // loop only repeats after `Err(Status::SHOULD_WAIT)` and a successful `wait(true)`,
            // which completes and clears the active request when `early_wake` is false. Any other
            // result (including a hypothetical `Status::NEXT`, which `VmObjectPaged::GetPage` /
            // `LookupCursor::require_page` cannot produce because single-page requests are not
            // batched) exits the loop immediately and drops `page_request` (cancelling any active
            // request), so an unfinalized batched request cannot persist across iterations.
            match unsafe { self.get_page(offset, pf_flags, Some(page_request.as_ref())) } {
                Err(Status::SHOULD_WAIT) => {
                    page_request.as_ref().wait(true)?;
                }
                res => return res,
            }
        }
    }

    fn detach_source(&self) {
        self.cow_pages().detach_source();
    }

    fn get_page_source_koid(&self) -> Option<zx_koid_t> {
        if self.is_reference() { None } else { self.cow_pages().get_page_source_koid() }
    }

    fn get_attributed_memory_in_range(&self, offset: u64, len: u64) -> AttributionCounts {
        let mut counts = MaybeUninit::<AttributionCounts>::uninit();
        // SAFETY: `self.as_raw()` points to a live `VmObjectPaged`, and `counts` is valid for
        // writing.
        unsafe {
            bindings::cpp_vm_object_paged_get_attributed_memory_in_range(
                self.as_raw(),
                offset,
                len,
                counts.as_mut_ptr().cast(),
            );
        }
        // SAFETY: `cpp_vm_object_paged_get_attributed_memory_in_range` initialized `counts`.
        unsafe { counts.assume_init() }
    }

    fn get_attributed_memory_in_reference_owner(&self) -> AttributionCounts {
        let mut counts = MaybeUninit::<AttributionCounts>::uninit();
        // SAFETY: `self.as_raw()` points to a live `VmObjectPaged`, and `counts` is valid for
        // writing.
        unsafe {
            bindings::cpp_vm_object_paged_get_attributed_memory_in_reference_owner(
                self.as_raw(),
                counts.as_mut_ptr().cast(),
            );
        }
        // SAFETY: `cpp_vm_object_paged_get_attributed_memory_in_reference_owner` initialized
        // `counts`.
        unsafe { counts.assume_init() }
    }

    fn get_attributed_memory(&self) -> AttributionCounts {
        self.get_attributed_memory_in_range(0, u64::MAX)
    }
}

impl HasRefCount for VmObjectPaged {
    #[inline]
    fn ref_count(&self) -> &fbl::RefCounted {
        self.vmo().ref_count()
    }
}

// SAFETY: `VmObjectPaged` instances are only allocated by C++ `new` (`allocate` always fails, so
// every pointer passed to `recycle` came from C++). `HasRefCount::ref_count` is the single
// `RefCountedUpgradeable` counter of the private `VmObject` base, shared with every
// `RefPtr<VmObject>` to it, so all `RefPtr`s to the object agree on which release is the last and
// `recycle` runs exactly once per object. `cpp_vm_object_paged_free` deletes the complete
// `VmObjectPaged`, which is the same path `VmObject::recycle` dispatches to when the last
// reference is a `RefPtr<VmObject>`.
unsafe impl Recyclable for VmObjectPaged {
    /// Destroys and frees a C++-heap-allocated `VmObjectPaged` whose final reference has been
    /// released.
    ///
    /// Kept cold and out of line so destruction is not inlined into every `RefPtr<VmObjectPaged>`
    /// drop site.
    ///
    /// # Safety
    ///
    /// See [`Recyclable::recycle`]: the final strong reference count on `ptr` was just dropped,
    /// `ptr` points to a live, initialized C++-heap-allocated `VmObjectPaged` whose full enclosing
    /// allocation provenance was exposed via `rust_vm_object_expose_provenance`, and any
    /// concurrent accesses prior to destructor unlinking (such as `ALL_VMOS` enumeration,
    /// `VmCowPages` backlink queries, or sibling `ChildListLock` updates) use only shared
    /// references and synchronized interior-mutable fields without mutating immutable fields
    /// (`vmo.options`, `vmo.canary`, `cow_pages`, `cow_range`, or padding) or calling `AddRef`.
    #[cold]
    #[inline(never)]
    unsafe fn recycle(ptr: NonNull<Self>) {
        // Recover full read/write/dealloc allocation provenance exposed at `VmObjectPaged`
        // construction, in case the final `RefPtr<VmObjectPaged>` was created via
        // `RefPtr::from_ref(&paged)` (whose `NonNull` carries shared/read-only provenance over
        // immutable fields such as `vmo.canary`, `cow_pages`, `cow_range`, and struct padding).
        let raw =
            core::ptr::with_exposed_provenance_mut::<bindings::VmObjectPaged>(ptr.addr().get());
        // SAFETY: Caller guarantees `ptr` is the last reference to a live C++-heap-allocated
        // `VmObjectPaged` whose full enclosing allocation provenance was exposed at construction
        // via `rust_vm_object_expose_provenance`.
        unsafe {
            bindings::cpp_vm_object_paged_free(raw);
        }
    }

    fn allocate(_value: Self) -> Result<NonNull<Self>, AllocError> {
        Err(AllocError)
    }
}

/// Kernel unit tests for native `VmObjectPaged` fields and accessors.
#[cfg(ktest)]
#[unittest::suite(name = "vm_object_paged_tests")]
mod tests {
    use super::{
        ChildType, Resizability, SnapshotType, StreamSizeManager, VmCowRange, VmObject,
        VmObjectInterface, VmObjectInterfaceExt, VmObjectPaged,
    };
    use crate::vm::pmm::ALLOC_FLAG_ANY;
    use crate::vm::scanner::AutoVmScannerDisable;
    use fbl::{HasRefCount, RefPtr};
    use page::SIZE as PAGE_SIZE_USIZE;
    use unittest::{expect_eq, expect_false, expect_true, unwrap_ok, unwrap_some};

    const PAGE_SIZE: u64 = PAGE_SIZE_USIZE as u64;

    /// Tests native `VmObjectPaged` fields and accessors across C++-constructed VMOs.
    #[test]
    fn vm_object_paged_native_fields_test() {
        let _scanner_disable = AutoVmScannerDisable::new();

        // Plain paged VMO: verify `cow_pages`, `cow_range`, `size_locked`, `get_cow_range`,
        // `reference_list`, `parent`, `child_type`, `parent_user_id`, and `lock_is_held`.
        let parent = unwrap_ok!(VmObjectPaged::create(ALLOC_FLAG_ANY, 0, 4 * PAGE_SIZE));
        parent.vmo().set_user_id(0x1111_2222);
        expect_false!(parent.is_slice());
        expect_false!(parent.is_reference());
        expect_eq!(parent.child_type(), ChildType::kNotChild);
        expect_eq!(parent.parent_user_id(), 0);
        expect_true!(parent.children_cannot_access_pages());
        expect_true!(parent.cow_range == VmCowRange::new(0, u64::MAX));
        expect_true!(
            parent.get_cow_range(PAGE_SIZE, 2 * PAGE_SIZE)
                == Some(VmCowRange::new(PAGE_SIZE, 2 * PAGE_SIZE))
        );
        expect_true!(parent.get_cow_range(u64::MAX, 1).is_none());
        expect_false!(parent.lock_is_held());
        {
            ksync::lock!(let guard = parent.lock());
            expect_true!(parent.lock_is_held());
            // SAFETY: `guard` holds `parent`'s own VMO lock.
            expect_eq!(unsafe { parent.size_locked(guard.token()) }, 4 * PAGE_SIZE);
            // SAFETY: `guard` holds `parent`'s own VMO lock.
            expect_true!(unsafe { parent.user_stream_size_locked(guard.token()) }.is_none());
            // SAFETY: `guard` holds `parent`'s own VMO lock.
            expect_true!(unsafe { parent.saturating_stream_size_locked(guard.token()) }.is_none());
            // SAFETY: `guard` holds `parent`'s own VMO lock.
            expect_true!(unsafe { parent.reference_list.get(guard.token()) }.is_empty());
            expect_false!(parent.reference_list_node_state.in_container());
        }
        expect_false!(parent.lock_is_held());
        let parent_cow = unwrap_some!(parent.debug_get_cow_pages());
        expect_true!(core::ptr::eq(&*parent_cow, parent.cow_pages()));

        // CoW clone: verify `parent` pointer, `child_type`, `parent_user_id`,
        // `children_cannot_access_pages`, and re-homing when the parent is dropped.
        let clone_base = unwrap_ok!(parent.create_clone(
            Resizability::NonResizable,
            SnapshotType::Full,
            0,
            2 * PAGE_SIZE,
            false,
        ));
        let clone = unwrap_some!(VmObject::downcast_paged(clone_base));
        clone.vmo().set_user_id(0x3333_4444);
        expect_false!(clone.is_slice());
        expect_false!(clone.is_reference());
        expect_eq!(clone.child_type(), ChildType::kCowClone);
        expect_eq!(clone.parent_user_id(), 0x1111_2222);
        // `SnapshotType::Full` inserts a hidden parent above `parent` and `clone`, so `parent`
        // remains a leaf in the `VmCowPages` tree and `clone` cannot access `parent`'s own pages.
        expect_true!(parent.children_cannot_access_pages());
        {
            ksync::lock!(let guard = clone.vmo.child_list_lock().lock());
            // SAFETY: `guard` holds the singleton `VmObject::ChildListLock`.
            let p = unwrap_some!(*unsafe { clone.parent.get(guard.token()) });
            expect_true!(core::ptr::eq(p.as_ptr(), &*parent));
        }

        // Child slice: verify `is_slice`, `is_reference`, `child_type`, `cow_range`,
        // `get_cow_range`, `size_locked`, `reference_list`, `reference_list_node_state`, and
        // `children_cannot_access_pages`.
        let slice_base = unwrap_ok!(parent.create_child_slice(PAGE_SIZE, 2 * PAGE_SIZE, false));
        let slice = unwrap_some!(VmObject::downcast_paged(slice_base));
        slice.vmo().set_user_id(0x5555_6666);
        expect_true!(slice.is_slice());
        expect_true!(slice.is_reference());
        expect_eq!(slice.child_type(), ChildType::kSlice);
        expect_eq!(slice.parent_user_id(), 0x1111_2222);
        expect_false!(parent.children_cannot_access_pages());
        expect_true!(slice.cow_range == VmCowRange::new(PAGE_SIZE, 2 * PAGE_SIZE));
        expect_true!(
            slice.get_cow_range(PAGE_SIZE, PAGE_SIZE)
                == Some(VmCowRange::new(2 * PAGE_SIZE, PAGE_SIZE))
        );
        expect_true!(slice.get_cow_range(PAGE_SIZE, 2 * PAGE_SIZE).is_none());
        let slice_cow = unwrap_some!(slice.debug_get_cow_pages());
        expect_true!(core::ptr::eq(&*slice_cow, &*parent_cow));
        {
            ksync::lock!(let guard = slice.lock());
            // SAFETY: `guard` holds `slice`'s own VMO lock.
            expect_eq!(unsafe { slice.size_locked(guard.token()) }, 2 * PAGE_SIZE);
            expect_true!(slice.reference_list_node_state.in_container());
            // SAFETY: `guard` holds the shared `VmCowPages` lock guarding `parent.reference_list`.
            let ref_list = unsafe { parent.reference_list.get(guard.token()) };
            expect_false!(ref_list.is_empty());
            let mut count = 0usize;
            for entry in ref_list.iter() {
                expect_true!(core::ptr::eq(entry, &*slice));
                expect_eq!(entry.vmo().user_id(), 0x5555_6666);
                count += 1;
            }
            expect_eq!(count, 1);
        }

        // Plain reference child: verify `child_type` reports `kReference` (not `kSlice`) and that
        // both slice and reference appear in `parent.reference_list`.
        let (ref_base, first_child) =
            unwrap_ok!(parent.create_child_reference(Resizability::NonResizable, 0, 0, false));
        expect_false!(first_child);
        let reference = unwrap_some!(VmObject::downcast_paged(ref_base));
        reference.vmo().set_user_id(0x7777_8888);
        expect_false!(reference.is_slice());
        expect_true!(reference.is_reference());
        expect_eq!(reference.child_type(), ChildType::kReference);
        expect_eq!(reference.parent_user_id(), 0x1111_2222);
        {
            ksync::lock!(let guard = parent.lock());
            expect_true!(reference.reference_list_node_state.in_container());
            // SAFETY: `guard` holds `parent`'s own VMO lock guarding `parent.reference_list`.
            let ref_list = unsafe { parent.reference_list.get(guard.token()) };
            expect_eq!(ref_list.iter().count(), 2);
        }

        // Dropping `slice` and `reference` empties `parent.reference_list` and restores
        // `parent.children_cannot_access_pages()`.
        drop(reference);
        drop(slice);
        {
            ksync::lock!(let guard = parent.lock());
            // SAFETY: `guard` holds `parent`'s own VMO lock guarding `parent.reference_list`.
            expect_true!(unsafe { parent.reference_list.get(guard.token()) }.is_empty());
        }
        expect_true!(parent.children_cannot_access_pages());

        // Pager-backed VMO with a unidirectional `SnapshotType::OnWrite` clone: keeps
        // `reference_list` empty while making `cow_pages.has_no_children_locked()` return false.
        {
            let pager_vmo = unwrap_ok!(
                crate::vm_unittests::test_helper::make_uncommitted_pager_vmo(2, false, false)
            );
            expect_true!(pager_vmo.children_cannot_access_pages());
            let unidirectional = unwrap_ok!(pager_vmo.create_clone(
                Resizability::NonResizable,
                SnapshotType::OnWrite,
                0,
                2 * PAGE_SIZE,
                false,
            ));
            {
                ksync::lock!(let guard = pager_vmo.lock());
                // SAFETY: `guard` holds `pager_vmo`'s own VMO lock.
                expect_true!(unsafe { pager_vmo.reference_list.get(guard.token()) }.is_empty());
            }
            expect_false!(pager_vmo.children_cannot_access_pages());
            drop(unidirectional);
            expect_true!(pager_vmo.children_cannot_access_pages());
        }

        // Verify parent teardown updates `clone.parent` to `None` (`kNotChild`, `parent_user_id ==
        // 0`), and verify `StreamSizeManager` refcount round-trip across Rust
        // `set_user_stream_size` and C++ `~VmObjectPaged()`.
        expect_true!(parent.user_stream_size().is_none());
        expect_true!(parent.saturating_stream_size().is_none());
        let ssm = unwrap_ok!(StreamSizeManager::create(PAGE_SIZE + 123));
        expect_eq!(ssm.ref_count().ref_count_debug(), 1);
        parent.set_user_stream_size(Some(ssm.clone()));
        expect_eq!(ssm.ref_count().ref_count_debug(), 2);
        expect_eq!(unwrap_some!(parent.user_stream_size()), PAGE_SIZE + 123);
        expect_eq!(unwrap_some!(parent.saturating_stream_size()), 2 * PAGE_SIZE);
        {
            ksync::lock!(let guard = parent.lock());
            // SAFETY: `guard` holds `parent`'s own VMO lock.
            expect_eq!(
                unwrap_some!(unsafe { parent.user_stream_size_locked(guard.token()) }),
                PAGE_SIZE + 123
            );
            // SAFETY: `guard` holds `parent`'s own VMO lock.
            expect_eq!(
                unwrap_some!(unsafe { parent.saturating_stream_size_locked(guard.token()) }),
                2 * PAGE_SIZE
            );
        }
        // Verify `saturating_stream_size_locked` clamps `user_stream_size > vmo_size` to
        // `vmo_size` (`4 * PAGE_SIZE`).
        let large_ssm = unwrap_ok!(StreamSizeManager::create(5 * PAGE_SIZE + 1));
        parent.set_user_stream_size(Some(large_ssm));
        expect_eq!(ssm.ref_count().ref_count_debug(), 1);
        {
            ksync::lock!(let guard = parent.lock());
            // SAFETY: `guard` holds `parent`'s own VMO lock.
            expect_eq!(
                unwrap_some!(unsafe { parent.user_stream_size_locked(guard.token()) }),
                5 * PAGE_SIZE + 1
            );
            // SAFETY: `guard` holds `parent`'s own VMO lock.
            expect_eq!(
                unwrap_some!(unsafe { parent.saturating_stream_size_locked(guard.token()) }),
                4 * PAGE_SIZE
            );
        }
        // Replacing with `None` drops the reference, then setting `ssm` again lets C++
        // `~VmObjectPaged()` release it when `parent` is dropped.
        parent.set_user_stream_size(None);
        parent.set_user_stream_size(Some(ssm.clone()));
        expect_eq!(ssm.ref_count().ref_count_debug(), 2);

        // Exercise recycling `VmObjectPaged` via a `RefPtr::from_ref`-derived pointer.
        let parent_from_ref = RefPtr::from_ref(&*parent);
        expect_eq!(parent.ref_count().ref_count_debug(), 2);
        drop(parent);
        expect_eq!(parent_from_ref.ref_count().ref_count_debug(), 1);
        drop(parent_from_ref);

        // C++ `~VmObjectPaged()` released `ssm` and cleared `clone.parent`.
        expect_eq!(ssm.ref_count().ref_count_debug(), 1);
        expect_eq!(clone.child_type(), ChildType::kNotChild);
        expect_eq!(clone.parent_user_id(), 0);
        expect_true!(clone.children_cannot_access_pages());
        drop(clone);
        drop(slice_cow);
        drop(parent_cow);
    }
}
