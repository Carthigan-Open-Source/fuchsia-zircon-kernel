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
    VmObject, VmObjectInterface, VmObjectInterfaceExt, VmObjectLockClass, VmObjectMutex,
    VmObjectReadWriteOptions, sealed, zx_pager_vmo_stats_t, zx_vmo_lock_state_t,
};
use super::vm_page_list::VmPageSpliceList;
use crate::kernel::types::PAddr;
use crate::user_copy::{UserInIovec, UserInPtr, UserOutIovec, UserOutPtr};
use core::ffi::c_void;
use core::marker::PhantomPinned;
use core::mem::MaybeUninit;
use core::pin::Pin;
use core::ptr::NonNull;
use fbl::{HasRefCount, Recyclable, RefPtr};
use kalloc::AllocError;
use ksync::LockToken;
use pin_init::{PinInit, pin_init_from_closure};
use vm_object_paged_bindings as bindings;
use zr::Opaque;
use zx_status::Status;
use zx_types::{zx_koid_t, zx_status_t};

/// VMO representing a paged range of copy-on-write memory.
#[repr(C)]
pub struct VmObjectPaged {
    raw: Opaque<bindings::VmObjectPaged>,
    phantom: PhantomPinned,
}

impl VmObjectPaged {
    // `VmObject::options_` bitmask is extended with:
    pub const RESIZABLE: u32 = bindings::VmObjectPaged_kResizable;
    pub const CONTIGUOUS: u32 = bindings::VmObjectPaged_kContiguous;
    pub const SLICE: u32 = bindings::VmObjectPaged_kSlice;
    pub const DISCARDABLE: u32 = bindings::VmObjectPaged_kDiscardable;
    pub const ALWAYS_PINNED: u32 = bindings::VmObjectPaged_kAlwaysPinned;
    pub const REFERENCE: u32 = bindings::VmObjectPaged_kReference;
    pub const CAN_BLOCK_ON_PAGE_REQUESTS: u32 = bindings::VmObjectPaged_kCanBlockOnPageRequests;

    /// Domain-specific conversion: returns raw FFI pointer for `VmObjectPaged`.
    pub fn as_raw(&self) -> *mut bindings::VmObjectPaged {
        self.raw.get()
    }

    fn cast_raw(ptr: *mut VmObjectPaged) -> *mut bindings::VmObjectPaged {
        ptr.cast()
    }

    /// Domain-specific conversion: constructs a `RefPtr<VmObjectPaged>` from a raw FFI pointer.
    ///
    /// # Safety
    ///
    /// If `ptr` is non-null, the caller must ensure that:
    /// - `ptr` is properly aligned for `VmObjectPaged` and points to a live C++-heap-allocated
    ///   `VmObjectPaged` whose offset-0 allocation provenance was exposed at construction via
    ///   `rust_vm_object_expose_provenance` and that is recyclable via `cpp_vm_object_paged_free`.
    /// - Ownership of one reference count is transferred to the returned `RefPtr` (the caller must
    ///   not release or reuse that reference after calling `from_raw`).
    pub unsafe fn from_raw(ptr: *mut bindings::VmObjectPaged) -> Option<RefPtr<Self>> {
        if ptr.is_null() {
            return None;
        }
        // Recover full allocation provenance exposed at `VmObjectPaged` construction.
        let ptr = core::ptr::with_exposed_provenance_mut::<Self>(ptr.addr());
        // SAFETY: Forwarded from caller; `ptr` is non-null, aligned for `VmObjectPaged`, and
        // points to a live object recyclable via `cpp_vm_object_paged_free` with exposed
        // allocation provenance and one transferred reference count. `VmObjectPaged` is
        // `#[repr(C)]` over `Opaque<bindings::VmObjectPaged>`.
        Some(unsafe { RefPtr::from_raw(ptr) })
    }

    /// Domain-specific conversion: constructs a `&VmObjectPaged` from a raw pointer.
    ///
    /// # Safety
    ///
    /// `ptr` must be non-null, properly aligned for `VmObjectPaged`, carry full
    /// `size_of::<VmObjectPaged>()` allocation provenance, and point to a live, initialized
    /// `VmObjectPaged` that remains live for the lifetime `'a`.
    pub(crate) unsafe fn from_raw_ref<'a>(ptr: *const bindings::VmObjectPaged) -> &'a Self {
        let ptr: *const Self = ptr.cast();
        // SAFETY: `bindings::VmObjectPaged` is layout-compatible with `VmObjectPaged`, and the
        // caller guarantees `ptr` is non-null, aligned, carries full allocation provenance, and
        // points to a live, initialized `VmObjectPaged` for `'a`.
        unsafe { ptr.as_ref_unchecked() }
    }

    /// Returns a reference to the `VmObject` private base subobject.
    #[inline]
    pub fn vmo(&self) -> &VmObject {
        // SAFETY: `VmObject` is the offset-0 private non-virtual base subobject of
        // `VmObjectPaged` (statically asserted in `VmObjectPaged::VmObjectPaged`), with
        // `size_of::<VmObject>() <= size_of::<VmObjectPaged>()` and compatible alignment.
        // Projecting through `self.raw.get()` to the offset-0 `VmObject` subobject stays strictly
        // within `self`'s provenance and remains valid for the lifetime of `self`.
        unsafe { self.raw.get().cast::<VmObject>().as_ref_unchecked() }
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

    /// Returns whether this paged VMO is a reference child.
    #[inline]
    pub fn is_reference(&self) -> bool {
        (self.vmo().options() & Self::REFERENCE) != 0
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
        // SAFETY: On `ZX_OK`, `cpp_vm_object_paged_create` exports a non-null, aligned pointer to
        // a freshly heap-allocated `VmObjectPaged` (recyclable via `cpp_vm_object_paged_free`) and
        // transfers ownership of one reference count to `RefPtr::from_raw`.
        Ok(unsafe { RefPtr::from_raw(raw.cast::<Self>()) })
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
        // SAFETY: On `ZX_OK`, `cpp_vm_object_paged_create_contiguous` exports a non-null, aligned
        // pointer to a freshly heap-allocated `VmObjectPaged` (recyclable via
        // `cpp_vm_object_paged_free`) and transfers ownership of one reference count.
        Ok(unsafe { RefPtr::from_raw(raw.cast::<Self>()) })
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
        // SAFETY: On `ZX_OK`, `cpp_vm_object_paged_create_external` exports a non-null, aligned
        // pointer to a freshly heap-allocated `VmObjectPaged` (recyclable via
        // `cpp_vm_object_paged_free`) and transfers ownership of one reference count.
        Ok(unsafe { RefPtr::from_raw(raw.cast::<Self>()) })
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
    pub fn create_from_wired_pages(
        data: &'static [u8],
        exclusive: bool,
    ) -> Result<RefPtr<VmObjectPaged>, Status> {
        // SAFETY: `data` points to `data.len()` bytes of static kernel memory.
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
    /// `data` must point to `size` bytes of wired kernel memory that has not already been wrapped
    /// in a VMO, and if `exclusive` is true (or once the returned VMO is released), the memory
    /// must not be accessed through `data` after it is unmapped or freed.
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
        // aligned pointer to a freshly heap-allocated `VmObjectPaged` (recyclable via
        // `cpp_vm_object_paged_free`) and transfers ownership of one reference count.
        Ok(unsafe { RefPtr::from_raw(raw.cast::<Self>()) })
    }

    /// Exposed for testing.
    pub fn debug_get_cow_pages(&self) -> Option<RefPtr<VmCowPages>> {
        // SAFETY: `self.as_raw()` points to a live `VmObjectPaged`.
        let raw = unsafe { bindings::cpp_vm_object_paged_debug_get_cow_pages(self.as_raw()) };
        // SAFETY: `raw` is either null or an exported `VmCowPages` pointer with one reference.
        unsafe { VmCowPages::from_raw(raw) }
    }

    pub(super) fn cow_pages(&self) -> &VmCowPages {
        // SAFETY: `cow_pages_` is a `const` `RefPtr` owned by `self`, so the pointee outlives
        // `self`.
        unsafe {
            VmCowPages::from_raw_ref(bindings::cpp_vm_object_paged_cow_pages(self.as_raw()).cast())
        }
    }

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
    #[inline]
    pub fn mark_modified_locked(&self, token: &mut LockToken<'_, VmObjectLockClass>) {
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

    /// Translate a range in this `VmObject` to a `VmCowRange` in its cow pages.
    ///
    /// The translated range might extend beyond the end of the cow pages object. This function
    /// will return `None` if the translated range might have included pages in the cow pages that
    /// should not be referenced by this `VmObject` (e.g., if this `VmObject` is a slice
    /// reference).
    #[inline]
    fn get_cow_range(&self, offset: u64, len: u64) -> Option<VmCowRange> {
        let mut cow_range = MaybeUninit::<VmCowRange>::uninit();
        // SAFETY: `self.as_raw()` is a valid `VmObjectPaged`, and `cow_range` is valid for
        // writing a `VmCowRange`, which has the layout of the C++ `VmCowRange`.
        let in_range = unsafe {
            bindings::cpp_vm_object_paged_get_cow_range(
                self.as_raw(),
                offset,
                len,
                cow_range.as_mut_ptr().cast(),
            )
        };
        // SAFETY: `cpp_vm_object_paged_get_cow_range` initializes `cow_range` when it returns
        // true.
        in_range.then(|| unsafe { cow_range.assume_init() })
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

    /// Queries the user defined stream size, which is distinct from the VMO size.
    ///
    /// Stream size is byte-aligned and is not guaranteed to be in the range of the VMO. The lock
    /// does not guard the user changing the value via a syscall, so multiple calls under the same
    /// lock acquisition can have different results.
    pub fn user_stream_size_locked(
        &self,
        _token: &LockToken<'_, VmObjectLockClass>,
    ) -> Option<u64> {
        let mut stream_size = 0u64;
        // SAFETY: `self.as_raw()` is a valid pointer and the VMO lock is held.
        let has_value = unsafe {
            bindings::cpp_vm_object_paged_user_stream_size_locked(self.as_raw(), &mut stream_size)
        };
        if has_value { Some(stream_size) } else { None }
    }

    pub fn lock_is_held(&self) -> bool {
        // SAFETY: `self.as_raw()` is a valid `VmObjectPaged` pointer.
        unsafe { bindings::cpp_vm_object_paged_lock_is_held(self.as_raw()) }
    }

    /// Calculates the minimum of the VMO size and the page-aligned user stream size.
    pub fn saturating_stream_size_locked(
        &self,
        token: &LockToken<'_, VmObjectLockClass>,
    ) -> Option<u64> {
        let user_stream_size = self.user_stream_size_locked(token)?;

        let vmo_size = self.size_locked(token);

        // If user stream size is larger, trim to the VMO.
        // TODO(https://fxbug.dev/380960681): remove check when stream size <= VMO size invariant is
        // enforced.
        if user_stream_size > vmo_size {
            return Some(vmo_size);
        }

        Some(::page::round_up(user_stream_size as usize) as u64)
    }

    /// Apply the specified operation to all mappings in the given range.
    ///
    /// Preconditions
    ///
    /// * This range may not include pages mapped in the kernel address space without the
    ///   VMAR_FLAG_DEBUG_DYNAMIC_KERNEL_MAPPING flag.
    /// * `range` must be page-aligned.
    #[inline]
    pub fn range_change_update_locked(
        &self,
        range: VmCowRange,
        op: RangeChangeOp,
        _token: &LockToken<'_, VmCowPagesLockClass>,
    ) {
        // SAFETY: `self.as_raw()` points to a valid `VmObjectPaged`. The caller holds the
        // `VmCowPages` lock, which is the underlying lock shared by `VmObjectPaged` and its
        // `VmCowPages`.
        unsafe {
            bindings::cpp_vm_object_paged_range_change_update_locked(
                self.as_raw(),
                range.offset,
                range.len,
                op,
            )
        }
    }

    /// Returns whether or not zero pages can be safely deduped from this VMO. Zero pages cannot be
    /// deduped if the VMO is in use for kernel mappings, or if the pages cannot be accessed
    /// from the physmap due to not being cached.
    #[inline]
    pub fn can_dedup_zero_pages_locked(&self, _token: &LockToken<'_, VmCowPagesLockClass>) -> bool {
        // SAFETY: `self.as_raw()` points to a valid `VmObjectPaged`. The caller holds the
        // `VmCowPages` lock, which is the underlying lock shared by `VmObjectPaged` and its
        // `VmCowPages`.
        unsafe { bindings::cpp_vm_object_paged_can_dedup_zero_pages_locked(self.as_raw()) }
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
    fn size_locked(&self, _token: &LockToken<'_, VmObjectLockClass>) -> u64 {
        // SAFETY: `self.as_raw()` is a valid `VmObjectPaged` pointer and the VMO lock is held.
        unsafe { bindings::cpp_vm_object_paged_size_locked(self.as_raw()) }
    }

    #[inline]
    fn is_resizable(&self) -> bool {
        (self.vmo().options() & Self::RESIZABLE) != 0
    }

    #[inline]
    fn is_discardable(&self) -> bool {
        (self.vmo().options() & Self::DISCARDABLE) != 0
    }

    #[inline]
    fn is_contiguous(&self) -> bool {
        (self.vmo().options() & Self::CONTIGUOUS) != 0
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
        let raw_ssm = match ssm {
            Some(ssm) => RefPtr::into_raw(ssm).cast_mut().cast(),
            None => core::ptr::null_mut(),
        };
        // SAFETY: `self.as_raw()` points to a live `VmObjectPaged`, and `raw_ssm` is either null
        // or a non-null, aligned `StreamSizeManager` pointer transferring ownership of one
        // reference count to `cpp_vm_object_paged_set_user_stream_size`.
        unsafe {
            bindings::cpp_vm_object_paged_set_user_stream_size(self.as_raw(), raw_ssm);
        }
    }

    fn parent_user_id(&self) -> u64 {
        // SAFETY: `self.as_raw()` returns a valid `VmObjectPaged` pointer.
        unsafe { bindings::cpp_vm_object_paged_parent_user_id(self.as_raw()) }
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
        // SAFETY: `self.as_raw()` returns a valid `VmObjectPaged` pointer.
        unsafe { bindings::cpp_vm_object_paged_child_type(self.as_raw()) }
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
    unsafe fn recycle(ptr: NonNull<Self>) {
        // SAFETY: Caller guarantees `ptr` is the last reference to a live `VmObjectPaged`.
        unsafe {
            bindings::cpp_vm_object_paged_free(Self::cast_raw(ptr.as_ptr()));
        }
    }

    fn allocate(_value: Self) -> Result<NonNull<Self>, AllocError> {
        Err(AllocError)
    }
}
