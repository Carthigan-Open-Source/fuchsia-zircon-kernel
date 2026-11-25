// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::arch_vm_aspace::ArchMmuFlags;
use super::page::VmPagePtr;
use super::page_source::MultiPageRequest;
use super::stream_size_manager::StreamSizeManager;
use super::vm_object::{
    ChildType, VmObject, VmObjectInterface, VmObjectLockClass, VmObjectMutex, sealed,
};
use crate::kernel::types::PAddr;
use crate::ksync_kernel::TrackedCriticalMutex;
use ::page as kernel_page;
use core::pin::Pin;
use core::ptr::NonNull;
use fbl::{HasRefCount, Recyclable, RefPtr};
use kalloc::AllocError;
use ksync::{KCell, KMutex, LockClass, LockToken, guarded};
use pin_init::pin_data;
use vm_constants_rs as constants;
use vm_object_physical_bindings as phys_bindings;
use zr::Opaque;
use zx_status::Status;
use zx_types::{ZX_CACHE_POLICY_MASK, zx_status_t};

// Assert size and alignment of VmObjectPhysicalState matches the generated C++ constants.
::zr::static_assert_size_and_align!(
    VmObjectPhysicalState,
    constants::kVmObjectPhysicalStateSize,
    constants::kVmObjectPhysicalStateAlign,
);

// `VmObjectPhysical::state_ptr()` offsets a pointer to the `VmObjectPhysical` by
// `kVmObjectPhysicalStateOffset`, so the state must lie entirely within the object and be
// properly aligned for `VmObjectPhysicalState`.
::zr::static_assert!(
    constants::kVmObjectPhysicalStateOffset + core::mem::size_of::<VmObjectPhysicalState>()
        <= core::mem::size_of::<phys_bindings::VmObjectPhysical>()
);
::zr::static_assert!(
    constants::kVmObjectPhysicalStateOffset
        .is_multiple_of(core::mem::align_of::<VmObjectPhysicalState>())
);
::zr::static_assert!(
    core::mem::align_of::<VmObjectPhysicalState>()
        <= core::mem::align_of::<phys_bindings::VmObjectPhysical>()
);

// `VmObjectPhysical::lock_ref()` reinterprets the state lock as a `VmObjectMutex`, which is only
// sound while the compile-time flags of both lock classes match.
::zr::static_assert!(
    <VmObjectPhysicalStateLockClass as LockClass>::FLAGS == <VmObjectLockClass as LockClass>::FLAGS
);

#[guarded]
#[repr(C)]
pub struct VmObjectPhysicalState {
    #[mutex(flags = ksync::LOCK_FLAGS_NESTABLE)]
    lock: KMutex<TrackedCriticalMutex>,

    // size and base are immutable after initialization.
    size: u64,
    base: PAddr,
    is_slice: bool,
    parent_user_id: u64,

    // Guarded by `VmObject::ChildListLock` (`ChildListLockClass`). Wrapped in `KCell` (which is
    // `#[repr(transparent)]` over `UnsafeCell`) so creating `&VmObjectPhysicalState` without
    // holding `ChildListLock` does not freeze these bytes and cannot alias concurrent mutations.
    parent: KCell<Option<RefPtr<VmObjectPhysical>>, ChildListLockClass>,
}

impl VmObjectPhysicalState {
    pub fn init(
        base: PAddr,
        size: u64,
        is_slice: bool,
        parent_user_id: u64,
    ) -> impl pin_init::PinInit<Self, core::convert::Infallible> {
        pin_init::pin_init!(Self {
            lock <- KMutex::init(),
            size,
            base,
            is_slice,
            parent_user_id,
            parent: KCell::new(None),
        })
    }

    /// # Safety
    ///
    /// The caller must ensure `ptr` is non-null, properly aligned, and valid for reads of an
    /// initialized `VmObjectPhysicalState` for the duration of the call.
    #[inline]
    unsafe fn lookup_contiguous_locked(
        ptr: *const Self,
        offset: u64,
        len: u64,
    ) -> Result<PAddr, Status> {
        if len == 0 || !kernel_page::is_aligned(offset as usize) {
            core::hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }
        // SAFETY: `ptr` points to an initialized `VmObjectPhysicalState`, and `size` is immutable
        // after initialization.
        let size = unsafe { (*ptr).size };
        if !in_range(offset, len, size) {
            core::hint::cold_path();
            return Err(Status::OUT_OF_RANGE);
        }
        // SAFETY: `ptr` points to an initialized `VmObjectPhysicalState`, and `base` is immutable
        // after initialization.
        let base = unsafe { (*ptr).base };
        Ok(PAddr(base.0 + (offset as usize)))
    }

    fn commit_range_pinned(&self, offset: u64, len: u64) -> Result<(), Status> {
        if len == 0 || !kernel_page::is_aligned(offset as usize) {
            return Err(Status::INVALID_ARGS);
        }
        ksync::lock!(let _guard = self.lock_lock());
        if !in_range(offset, len, self.size) {
            return Err(Status::OUT_OF_RANGE);
        }
        // Physical VMOs are always committed and so are always pinned.
        Ok(())
    }

    fn prefetch_range(&self, offset: u64, len: u64) -> Result<(), Status> {
        if !in_range(offset, len, self.size) {
            return Err(Status::OUT_OF_RANGE);
        }
        Ok(())
    }

    fn lookup_pages(
        &self,
        offset: u64,
        len: u64,
        lookup_fn: &mut dyn FnMut(u64, PAddr) -> Status,
    ) -> Result<(), Status> {
        if len == 0 {
            return Err(Status::INVALID_ARGS);
        }
        ksync::lock!(let _guard = self.lock_lock());
        if !in_range(offset, len, self.size) {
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

    fn dump(&self, depth: u32, vmo_addr: usize, ref_count: i32) {
        ksync::lock!(let _guard = self.lock_lock());

        for _ in 0..depth {
            kprint::kprint!("  ");
        }

        kprint::kprintln!(
            "object {:p} base {:#x} size {:#x} ref {}",
            vmo_addr,
            self.base.0,
            self.size,
            ref_count,
        );
    }
}

const PAGE_SIZE: u64 = kernel_page::SIZE as u64;

const fn in_range(offset: u64, len: u64, size: u64) -> bool {
    if let Some(end) = offset.checked_add(len) { end <= size } else { false }
}

#[repr(C)]
/// FFI-safe result structure returned by `rust_vm_object_physical_validate_child_slice_args`.
pub struct ValidateChildSliceResult {
    /// The status of the validation operation.
    pub status: Result<(), Status>,
    /// The physical address retrieved, valid only if `status` is `Ok(())`.
    pub base: PAddr,
}

enum ChildListLockClass {}

/// RAII guard that manages the acquisition and release of the child list lock.
struct ChildListLockGuard {
    should_clear: bool,
    token: LockToken<'static, ChildListLockClass>,
}

impl ChildListLockGuard {
    #[inline(always)]
    fn new() -> Self {
        // TODO(https://fxbug.dev/539633525): Figure out lockdep validation for
        // ChildListLock instead of bypassing it via C++ FFI wrappers.
        // SAFETY: `cpp_vm_object_physical_child_list_lock_acquire` has no preconditions.
        let should_clear: bool =
            unsafe { phys_bindings::cpp_vm_object_physical_child_list_lock_acquire() };
        // SAFETY: The child list lock is held by the current thread until the guard drops, and
        // the token is only lent out for borrows of the guard.
        let token: LockToken<'static, ChildListLockClass> = unsafe { LockToken::new() };
        Self { should_clear, token }
    }

    #[inline(always)]
    fn token(&self) -> &LockToken<'_, ChildListLockClass> {
        &self.token
    }
}

impl Drop for ChildListLockGuard {
    #[inline(always)]
    fn drop(&mut self) {
        // SAFETY: The child list lock is held by the current thread, and `self.should_clear` is
        // the value its acquisition returned.
        unsafe {
            phys_bindings::cpp_vm_object_physical_child_list_lock_release(self.should_clear);
        }
    }
}

/// VMO representing a physical range of memory.
#[pin_data]
#[repr(C)]
pub struct VmObjectPhysical {
    #[pin]
    raw: Opaque<phys_bindings::VmObjectPhysical>,
}

impl VmObjectPhysical {
    fn cast_raw(ptr: *mut VmObjectPhysical) -> *mut phys_bindings::VmObjectPhysical {
        ptr.cast()
    }

    fn as_raw(&self) -> *mut phys_bindings::VmObjectPhysical {
        self.raw.get()
    }

    /// Returns a reference to the `VmObject` private base subobject.
    #[inline]
    pub fn vmo(&self) -> &VmObject {
        // SAFETY: `VmObject` is the offset-0 private non-virtual base subobject of
        // `VmObjectPhysical` (statically asserted in `VmObjectPhysical::VmObjectPhysical`), with
        // `size_of::<VmObject>() <= size_of::<VmObjectPhysical>()` and compatible alignment.
        // Projecting through `self.raw.get()` to the offset-0 `VmObject` subobject stays strictly
        // within `self`'s provenance and remains valid for the lifetime of `self`.
        unsafe { self.raw.get().cast::<VmObject>().as_ref_unchecked() }
    }

    #[inline]
    fn state_ptr(&self) -> *const VmObjectPhysicalState {
        // SAFETY: `self.as_raw()` points to a live `VmObjectPhysical` with full
        // `size_of::<VmObjectPhysical>()` provenance, whose `VmObjectPhysicalState` lives at
        // `kVmObjectPhysicalStateOffset` (statically asserted in bounds and properly aligned).
        unsafe { self.as_raw().byte_add(constants::kVmObjectPhysicalStateOffset).cast() }
    }

    /// Create a new physical VMO for the given physical region.
    pub fn create(base: PAddr, size: usize) -> Result<RefPtr<VmObjectPhysical>, Status> {
        let mut status: zx_status_t = 0;
        // SAFETY: The pointer derived from `&mut status` is valid.
        let raw: *mut phys_bindings::VmObjectPhysical =
            unsafe { phys_bindings::cpp_vm_object_physical_create(base.0, size, &mut status) };
        Status::ok(status)?;
        // SAFETY: On `ZX_OK`, `cpp_vm_object_physical_create` exports a non-null, aligned pointer
        // to a freshly heap-allocated `VmObjectPhysical` (recyclable via
        // `cpp_vm_object_physical_free`) and transfers ownership of one reference count.
        Ok(unsafe { RefPtr::from_raw(raw.cast::<Self>()) })
    }

    /// Converts a `RefPtr<VmObjectPhysical>` into a base `RefPtr<VmObject>`.
    #[inline]
    pub fn into_vm_object(this: RefPtr<Self>) -> RefPtr<VmObject> {
        // SAFETY: `VmObject` is the offset-0 private base subobject of `VmObjectPhysical` and
        // shares the exact same `RefCountedUpgradeable` counter (`VmObjectPhysical::ref_count`
        // forwards to `VmObject::ref_count`). `VmObject::recycle` delegates to
        // `VmObject::fbl_recycle()`, which deletes the derived `VmObjectPhysical` just as
        // `VmObjectPhysical::recycle` does. `RefPtr::cast` consumes `this` without dereferencing,
        // preserving the full `VmObjectPhysical` allocation provenance.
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
        // SAFETY: `self.state_ptr()` is non-null, properly aligned, and valid for reads of this
        // VMO's initialized `VmObjectPhysicalState` for the duration of the call.
        unsafe { VmObjectPhysicalState::lookup_contiguous_locked(self.state_ptr(), offset, len) }
    }

    #[inline]
    fn has_children_locked(&self, _token: &LockToken<'_, ChildListLockClass>) -> bool {
        // SAFETY: `self.as_raw()` points to a live `VmObjectPhysical` and the child list lock is
        // held.
        unsafe { phys_bindings::cpp_vm_object_physical_has_children_locked(self.as_raw()) }
    }

    #[inline]
    fn set_cache_policy_locked(
        &self,
        _token: &mut LockToken<'_, VmObjectLockClass>,
        cache_policy: ArchMmuFlags,
    ) {
        // SAFETY: `self.as_raw()` points to a live `VmObjectPhysical` and the object lock is held.
        unsafe {
            phys_bindings::cpp_vm_object_physical_set_cache_policy_locked(
                self.as_raw(),
                cache_policy,
            )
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
        // SAFETY: `self.state_ptr()` points to an initialized `VmObjectPhysicalState` valid for the
        // lifetime of `self`. `KMutex<Class, TrackedCriticalMutex>` is `#[repr(transparent)]` over
        // `TrackedCriticalMutex`, and the compile-time flags of `VmObjectPhysicalStateLockClass`
        // and `VmObjectLockClass` are asserted equal above. The runtime lockdep class identity is
        // bound when the mutex is initialized by `KMutex::init` (via
        // `VmObjectPhysicalState::init`), so viewing it through a different class type does not
        // change it.
        unsafe { &*(&raw const (*self.state_ptr()).lock).cast::<VmObjectMutex>() }
    }

    #[inline]
    fn size_locked(&self, _token: &LockToken<'_, VmObjectLockClass>) -> u64 {
        // SAFETY: `self.state_ptr()` is valid for reads for the lifetime of `self`.
        unsafe { (*self.state_ptr()).size }
    }

    #[inline]
    fn is_contiguous(&self) -> bool {
        true
    }

    fn commit_range_pinned(&self, offset: u64, len: u64, _write: bool) -> Result<(), Status> {
        self.vmo().assert_canary();
        // SAFETY: `self.state_ptr()` points to an initialized `VmObjectPhysicalState`.
        unsafe { (*self.state_ptr()).commit_range_pinned(offset, len) }
    }

    fn prefetch_range(&self, offset: u64, len: u64) -> Result<(), Status> {
        self.vmo().assert_canary();
        // SAFETY: `self.state_ptr()` points to an initialized `VmObjectPhysicalState`.
        unsafe { (*self.state_ptr()).prefetch_range(offset, len) }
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
        self.vmo().assert_canary();
        // SAFETY: `self.state_ptr()` points to an initialized `VmObjectPhysicalState`.
        unsafe { (*self.state_ptr()).lookup_pages(offset, len, lookup_fn) }
    }

    fn lookup_contiguous(&self, offset: u64, len: u64) -> Result<PAddr, Status> {
        // `size` and `base` are immutable after initialization, but we still acquire the VMO lock
        // so `lookup_contiguous` upholds the trait's locking contract and lockdep checks consistently
        // with paged VMOs.
        ksync::lock!(let guard = self.lock_ref().lock());
        self.vmo().assert_canary();
        self.lookup_contiguous_locked(guard.token(), offset, len)
    }

    fn set_user_stream_size(&self, _ssm: Option<RefPtr<StreamSizeManager>>) {
        // Physical VMOs have no operations that can be told to use the user stream size, so can
        // safely just ignore this request.
    }

    fn parent_user_id(&self) -> u64 {
        // SAFETY: `self.state_ptr()` points to an initialized `VmObjectPhysicalState`.
        unsafe { (*self.state_ptr()).parent_user_id }
    }

    fn dump(&self, depth: u32, _verbose: bool) {
        self.vmo().assert_canary();
        // SAFETY: `self.state_ptr()` points to an initialized `VmObjectPhysicalState`.
        let state = unsafe { &*self.state_ptr() };
        state.dump(depth, self.as_raw().addr(), self.ref_count().ref_count_debug());
    }

    #[inline]
    unsafe fn set_mapping_cache_policy(&self, cache_policy: ArchMmuFlags) -> Result<(), Status> {
        if (cache_policy & !(ZX_CACHE_POLICY_MASK as ArchMmuFlags)) != 0 {
            return Err(Status::INVALID_ARGS);
        }

        ksync::lock!(let mut guard = self.lock_ref().lock());

        // If the cache policy is already configured on this VMO and matches
        // the requested policy then this is a no-op. This is a common practice
        // in the serialio and magma drivers, but may change.
        // TODO: revisit this when we shake out more of the future DDK protocol.
        if cache_policy == self.vmo().get_mapping_cache_policy_locked(guard.token()) {
            return Ok(());
        }

        let child_list_guard = ChildListLockGuard::new();

        // SAFETY: `self.state_ptr()` points to an initialized `VmObjectPhysicalState` valid for the
        // lifetime of `self`, and `child_list_guard` holds the singleton `VmObject::ChildListLock`
        // guarding `parent`.
        let has_parent =
            unsafe { (*self.state_ptr()).parent.get(child_list_guard.token()) }.is_some();

        // If this VMO is mapped already it is not safe to allow its caching policy to change.
        if self.vmo().num_mappings_locked(guard.token()) != 0
            || self.has_children_locked(child_list_guard.token())
            || has_parent
        {
            return Err(Status::BAD_STATE);
        }

        self.set_cache_policy_locked(guard.as_mut().token_mut(), cache_policy);
        Ok(())
    }

    fn create_child_slice(
        &self,
        offset: u64,
        size: u64,
        copy_name: bool,
    ) -> Result<RefPtr<VmObject>, Status> {
        let mut status: zx_status_t = 0;
        // SAFETY: `self.as_raw()` points to a live `VmObjectPhysical` and `status` is valid for
        // writing.
        let raw = unsafe {
            phys_bindings::cpp_vm_object_physical_create_child_slice(
                self.as_raw(),
                offset,
                size,
                copy_name,
                &mut status,
            )
        };
        Status::ok(status)?;
        // SAFETY: On `ZX_OK`, `cpp_vm_object_physical_create_child_slice` exports a non-null,
        // properly aligned pointer to the offset-0 `VmObject` base subobject of a live
        // heap-allocated `VmObjectPhysical` (whose enclosing provenance was exposed at
        // construction) and transfers ownership of one reference count.
        let slice = unsafe { VmObject::from_raw(raw) };
        Ok(slice.expect("create_child_slice returned ZX_OK; must be non-null"))
    }

    fn child_type(&self) -> ChildType {
        // SAFETY: `self.state_ptr()` points to an initialized `VmObjectPhysicalState`.
        if unsafe { (*self.state_ptr()).is_slice } {
            ChildType::kSlice
        } else {
            ChildType::kNotChild
        }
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
        self.vmo().ref_count()
    }
}

// SAFETY: `VmObjectPhysical` instances are only allocated by C++ `new` (`allocate` always fails,
// so every pointer passed to `recycle` came from C++). `HasRefCount::ref_count` is the single
// `RefCountedUpgradeable` counter of the private `VmObject` base, shared with every
// `RefPtr<VmObject>` to it, so all `RefPtr`s to the object agree on which release is the last and
// `recycle` runs exactly once per object. `cpp_vm_object_physical_free` deletes the complete
// `VmObjectPhysical`, which is the same object `VmObject::fbl_recycle` deletes when the last
// reference is a `RefPtr<VmObject>`.
unsafe impl Recyclable for VmObjectPhysical {
    unsafe fn recycle(ptr: NonNull<Self>) {
        // SAFETY: Caller guarantees `ptr` is the last reference to a live `VmObjectPhysical`.
        unsafe {
            phys_bindings::cpp_vm_object_physical_free(Self::cast_raw(ptr.as_ptr()));
        }
    }

    fn allocate(_value: Self) -> Result<NonNull<Self>, AllocError> {
        Err(AllocError)
    }
}

// FFI trampolines for C++ calling into Rust `VmObjectPhysicalState`.
//
// Invariant: Rust callers must widen provenance before crossing FFI for any `VmObject*` operation
// that downcasts to a concrete subtype (via `VmObject::as_raw`, `VmObject::into_raw`,
// `VmObject::widen_ref_ptr`, or `VmObject::recycle`), because passing a narrowed `VmObject*` into
// C++ would already cause UB on `VmObjectPaged` field accesses, `operator delete`, and C++ callers
// touching `VmObjectPhysical` directly. The `recover_state_ptr[_mut]` helpers below widen
// `&opaque_storage_` pointers using the provenance exposed at construction as defense-in-depth at
// the Rust FFI boundary.

#[inline]
fn recover_state_ptr(ptr: *const VmObjectPhysicalState) -> *const VmObjectPhysicalState {
    core::ptr::with_exposed_provenance(ptr.addr())
}

#[inline]
fn recover_state_ptr_mut(ptr: *mut VmObjectPhysicalState) -> *mut VmObjectPhysicalState {
    core::ptr::with_exposed_provenance_mut(ptr.addr())
}

/// Initializes a `VmObjectPhysicalState` in place.
///
/// # Safety
///
/// The caller must ensure that:
/// - `ptr` is non-null, properly aligned for `VmObjectPhysicalState`, and points to uninitialized
///   memory of at least `size_of::<VmObjectPhysicalState>()` bytes with exclusive write access for
///   the duration of the call.
/// - Once initialized, the storage at `ptr` remains pinned (never moved) until torn down via
///   [`rust_vm_object_physical_state_destroy`].
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `vm_object_physical.cc`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_vm_object_physical_state_init(
    ptr: *mut VmObjectPhysicalState,
    base: PAddr,
    size: u64,
    is_slice: bool,
    parent_user_id: u64,
) {
    // SAFETY: Caller guarantees `ptr` is non-null, properly aligned, points to uninitialized
    // storage of at least `size_of::<VmObjectPhysicalState>()` bytes with exclusive write access,
    // and remains pinned until `rust_vm_object_physical_state_destroy`.
    unsafe {
        let _ = pin_init::PinInit::__pinned_init(
            VmObjectPhysicalState::init(base, size, is_slice, parent_user_id),
            ptr,
        );
    }
}

/// Destroys a `VmObjectPhysicalState` in place.
///
/// # Safety
///
/// The caller must ensure that:
/// - `ptr` is non-null, properly aligned for `VmObjectPhysicalState`, and points to an initialized
///   `VmObjectPhysicalState` inside a `VmObjectPhysical` whose allocation provenance was exposed
///   at construction.
/// - The caller has exclusive teardown access to `*ptr` (no concurrent readers, writers, or
///   retained lock pointers).
/// - `*ptr` is not accessed or destroyed again after this call returns.
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `vm_object_physical.cc`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_vm_object_physical_state_destroy(ptr: *mut VmObjectPhysicalState) {
    let ptr = recover_state_ptr_mut(ptr);
    // SAFETY: Caller guarantees `ptr` is non-null, properly aligned, and points to an initialized
    // `VmObjectPhysicalState` with exclusive teardown access that will not be used or destroyed
    // again; `recover_state_ptr_mut` recovers the full `VmObjectPhysical` allocation provenance.
    unsafe {
        core::ptr::drop_in_place(ptr);
    }
}

/// Returns a raw pointer to the embedded mutex inside `VmObjectPhysicalState`.
///
/// The returned `*mut KMutex` is valid only while `*ptr` remains live and pinned (until
/// [`rust_vm_object_physical_state_destroy`]).
///
/// # Safety
///
/// The caller must ensure that `ptr` is non-null, properly aligned for `VmObjectPhysicalState`,
/// and points to a live, initialized, pinned `VmObjectPhysicalState` inside a `VmObjectPhysical`
/// whose allocation provenance was exposed at construction.
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `vm_object_physical.cc`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_vm_object_physical_state_get_lock(
    ptr: *const VmObjectPhysicalState,
) -> *mut KMutex<VmObjectPhysicalStateLockClass, TrackedCriticalMutex> {
    let ptr = recover_state_ptr_mut(ptr.cast_mut());
    // SAFETY: Caller guarantees `ptr` is non-null, aligned, and points to a live, initialized
    // `VmObjectPhysicalState`; `recover_state_ptr_mut` recovers the full `VmObjectPhysical`
    // allocation provenance, and `&raw mut (*ptr).lock` projects without creating an intermediate
    // shared reference.
    unsafe { &raw mut (*ptr).lock }
}

/// # Safety
///
/// The caller must ensure `ptr` is non-null, properly aligned, and points to a live, initialized
/// `VmObjectPhysicalState` inside a `VmObjectPhysical` whose allocation provenance was exposed at
/// construction.
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `vm_object_physical.cc`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_vm_object_physical_state_get_size(
    ptr: *const VmObjectPhysicalState,
) -> u64 {
    let ptr = recover_state_ptr(ptr);
    // SAFETY: Caller guarantees `ptr` is non-null, aligned, and points to a live, initialized
    // `VmObjectPhysicalState`, `size` is immutable after initialization, and `recover_state_ptr`
    // recovers the full `VmObjectPhysical` allocation provenance.
    unsafe { (*ptr).size }
}

/// # Safety
///
/// The caller must ensure `ptr` is non-null, properly aligned, and points to a live, initialized
/// `VmObjectPhysicalState` inside a `VmObjectPhysical` whose allocation provenance was exposed at
/// construction.
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `vm_object_physical.cc`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_vm_object_physical_state_get_is_slice(
    ptr: *const VmObjectPhysicalState,
) -> bool {
    let ptr = recover_state_ptr(ptr);
    // SAFETY: Caller guarantees `ptr` is non-null, aligned, and points to a live, initialized
    // `VmObjectPhysicalState`, `is_slice` is immutable after initialization, and
    // `recover_state_ptr` recovers the full `VmObjectPhysical` allocation provenance.
    unsafe { (*ptr).is_slice }
}

/// # Safety
///
/// The caller must ensure `ptr` is non-null, properly aligned, and points to a live, initialized
/// `VmObjectPhysicalState` inside a `VmObjectPhysical` whose allocation provenance was exposed at
/// construction.
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `vm_object_physical.cc`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_vm_object_physical_state_get_parent_user_id(
    ptr: *const VmObjectPhysicalState,
) -> u64 {
    let ptr = recover_state_ptr(ptr);
    // SAFETY: Caller guarantees `ptr` is non-null, aligned, and points to a live, initialized
    // `VmObjectPhysicalState`, `parent_user_id` is immutable after initialization, and
    // `recover_state_ptr` recovers the full `VmObjectPhysical` allocation provenance.
    unsafe { (*ptr).parent_user_id }
}

/// Returns a raw pointer to the parent `VmObjectPhysical`, or null if none.
///
/// When non-null, the returned pointer carries a newly incremented owned reference count that the
/// caller must adopt (e.g. via `fbl::ImportFromRawPtr`) or release.
///
/// # Safety
///
/// The caller must ensure that:
/// - `ptr` is non-null, properly aligned, and points to a live, initialized
///   `VmObjectPhysicalState` inside a `VmObjectPhysical` whose allocation provenance was exposed
///   at construction.
/// - `VmObject::ChildListLock` is held by the current thread for the duration of the call.
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `vm_object_physical.cc`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_vm_object_physical_state_get_parent_locked(
    ptr: *const VmObjectPhysicalState,
) -> *mut VmObjectPhysical {
    let ptr = recover_state_ptr(ptr);
    // SAFETY: Caller guarantees `VmObject::ChildListLock` is held for the duration of this call.
    let token = unsafe { LockToken::<ChildListLockClass>::new() };
    // SAFETY: Caller guarantees `ptr` is non-null, aligned, and points to a live, initialized
    // `VmObjectPhysicalState`, `recover_state_ptr` recovers full allocation provenance, and
    // `token` represents the held singleton `VmObject::ChildListLock` guarding `parent`.
    let parent = unsafe { (*ptr).parent.get(&token) };
    match parent {
        Some(ref_ptr) => RefPtr::into_raw(ref_ptr.clone()).cast_mut(),
        None => core::ptr::null_mut(),
    }
}

/// Replaces the parent `VmObjectPhysical` reference stored in `VmObjectPhysicalState`.
///
/// # Safety
///
/// The caller must ensure that:
/// - `ptr` is non-null, properly aligned, and points to a live, initialized
///   `VmObjectPhysicalState` inside a `VmObjectPhysical` whose allocation provenance was exposed
///   at construction.
/// - `VmObject::ChildListLock` is held by the current thread for the duration of the call.
/// - `parent` is null or a properly aligned pointer to a live C++-heap-allocated
///   `VmObjectPhysical` whose allocation provenance was exposed at construction, with ownership of
///   one reference count transferred to this function (the caller must not release or reuse it).
/// - Replacing any previously stored `Some(old_parent)` will not drop the final reference to
///   `old_parent` (because `~VmObjectPhysical()` acquires `VmObject::ChildListLock` and would
///   recursively deadlock).
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `vm_object_physical.cc`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_vm_object_physical_state_set_parent_locked(
    ptr: *mut VmObjectPhysicalState,
    parent: *mut VmObjectPhysical,
) {
    let ptr = recover_state_ptr_mut(ptr);
    let parent_ref = if parent.is_null() {
        None
    } else {
        let parent = core::ptr::with_exposed_provenance_mut::<VmObjectPhysical>(parent.addr());
        // SAFETY: Caller guarantees `parent` is non-null, aligned, points to a live
        // `VmObjectPhysical` with exposed allocation provenance, and transfers ownership of one
        // reference count.
        Some(unsafe { RefPtr::from_raw(parent) })
    };
    // SAFETY: Caller guarantees `VmObject::ChildListLock` is held for the duration of this call.
    let mut token = unsafe { LockToken::<ChildListLockClass>::new() };
    // SAFETY: Caller guarantees `ptr` is non-null, aligned, and points to a live, initialized
    // `VmObjectPhysicalState`, `recover_state_ptr_mut` recovers full allocation provenance,
    // `token` represents the held singleton `VmObject::ChildListLock` guarding `parent`, and
    // dropping any prior `old_parent` will not release its final reference.
    *unsafe { (*ptr).parent.get_mut(&mut token) } = parent_ref;
}

/// # Safety
///
/// The caller must ensure that:
/// - `vmo` is non-null, aligned, and points to a live `VmObjectPhysical` whose allocation
///   provenance was exposed at construction and that remains live for the duration of the call.
/// - Mapping `vmo`'s memory with `cache_policy` satisfies
///   [`VmObjectInterface::set_mapping_cache_policy`]'s `# Safety` contract.
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `vm_object_physical.cc`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_vm_object_physical_set_mapping_cache_policy(
    vmo: *const VmObjectPhysical,
    cache_policy: ArchMmuFlags,
) -> Result<(), Status> {
    let vmo = core::ptr::with_exposed_provenance::<VmObjectPhysical>(vmo.addr());
    // SAFETY: Caller guarantees `vmo` is non-null, aligned, and points to a live
    // `VmObjectPhysical` for the call duration, and `with_exposed_provenance` recovers full
    // enclosing allocation provenance. `VmObjectPhysical` wraps its entire storage in `Opaque`.
    let vmo = unsafe { vmo.as_ref_unchecked() };
    // SAFETY: Caller upholds `VmObjectInterface::set_mapping_cache_policy`'s `# Safety` contract.
    unsafe { vmo.set_mapping_cache_policy(cache_policy) }
}

/// # Safety
///
/// The caller must ensure `state_ptr` is non-null, properly aligned for `VmObjectPhysicalState`,
/// and points to a live, initialized `VmObjectPhysicalState` inside a `VmObjectPhysical` whose
/// allocation provenance was exposed at construction and that remains live for the duration of the
/// call.
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `vm_object_physical.cc`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_vm_object_physical_validate_child_slice_args(
    state_ptr: *const VmObjectPhysicalState,
    offset: u64,
    size: u64,
) -> ValidateChildSliceResult {
    let state_ptr = recover_state_ptr(state_ptr);
    // SAFETY: Caller guarantees `state_ptr` is non-null, properly aligned, and points to a live,
    // initialized `VmObjectPhysicalState` for the duration of the call, and `recover_state_ptr`
    // recovers the full `VmObjectPhysical` allocation provenance. `VmObjectPhysicalState`'s
    // mutable fields (`lock` and `parent`) are interior-mutable (`UnsafeCell`), so forming
    // `&VmObjectPhysicalState` does not conflict with concurrent lock or `parent` accesses.
    let state = unsafe { &*state_ptr };
    ksync::lock!(let _guard = state.lock_lock());

    // Slice must be wholly contained.
    // state.size is not an atomic variable and although it should not be changing, as we are not
    // allowing this operation on resizable VMOs, we should still be holding the lock to
    // correctly read state.size. We drop the lock when returning from this function before
    // performing the child VMO allocation on the C++ side.
    if !in_range(offset, size, state.size) {
        return ValidateChildSliceResult { status: Err(Status::INVALID_ARGS), base: PAddr(0) };
    }

    ValidateChildSliceResult { status: Ok(()), base: PAddr(state.base.0 + offset as usize) }
}
