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
use core::mem::{align_of, offset_of, size_of};
use core::pin::Pin;
use core::ptr::NonNull;
use fbl::{HasRefCount, Recyclable, RefPtr};
use kalloc::AllocError;
use ksync::{KCell, KMutex, LockClass, LockToken, guarded};
use vm_object_physical_bindings as phys_bindings;
use zr::ToMutPtr;
use zx_status::Status;
use zx_types::{ZX_CACHE_POLICY_MASK, zx_status_t};

const PAGE_SIZE: u64 = kernel_page::SIZE as u64;

const fn in_range(offset: u64, len: u64, size: u64) -> bool {
    if let Some(end) = offset.checked_add(len) { end <= size } else { false }
}

/// FFI-safe result structure returned by `rust_vm_object_physical_validate_child_slice_args`.
#[repr(C)]
struct ValidateChildSliceResult {
    /// The status of the validation operation.
    status: Result<(), Status>,
    /// The physical address retrieved, valid only if `status` is `Ok(())`.
    base: PAddr,
}

enum ChildListLockClass {}

/// RAII guard that manages the acquisition and release of the child list lock.
struct ChildListLockGuard {
    should_clear: bool,
    token: LockToken<'static, ChildListLockClass>,
}

impl ChildListLockGuard {
    /// Acquires `VmObject::ChildListLock`.
    ///
    /// # Safety
    ///
    /// The caller must be in blockable thread context, hold no spinlocks, have no
    /// `ChainLockTransaction` active on the current CPU, and not already hold
    /// `VmObject::ChildListLock`.
    #[inline(always)]
    unsafe fn new() -> Self {
        // TODO(https://fxbug.dev/539633525): Figure out lockdep validation for
        // ChildListLock instead of bypassing it via C++ FFI wrappers.
        // SAFETY: Forwarded from `# Safety` (`CriticalMutex::Acquire` / `Mutex::acquire`).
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
///
/// Same layout as the C++ `VmObjectPhysical` (asserted against `phys_bindings::VmObjectPhysical`
/// below): `vmo` is embedded at offset 0 and constructed/destroyed by C++, while the remaining
/// fields occupy the C++ `opaque_storage_` tail and are initialized/destroyed in place by Rust
/// via `rust_vm_object_physical_init` and `rust_vm_object_physical_destroy`.
// LINT.IfChange(VmObjectPhysicalLayout)
#[guarded]
#[repr(C)]
pub struct VmObjectPhysical {
    /// Embedded base VM object at offset 0, constructed and destroyed by C++.
    #[pin]
    vmo: VmObject,

    /// Lock protecting this VMO's state.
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
    parent: KCell<Option<RefPtr<VmObjectPhysical>>, ChildListLockClass>,
}
// LINT.ThenChange(//zircon/kernel/vm/include/vm/vm_object_physical.h:VmObjectPhysicalLayout)

// Compile-time layout assertions against the C++ `VmObjectPhysical` type via bindgen.
zr::static_assert!(size_of::<VmObjectPhysical>() == size_of::<phys_bindings::VmObjectPhysical>());
zr::static_assert!(align_of::<VmObjectPhysical>() == align_of::<phys_bindings::VmObjectPhysical>());
zr::static_assert!(offset_of!(VmObjectPhysical, vmo) == 0);
zr::static_assert!(offset_of!(VmObjectPhysical, lock) == size_of::<VmObject>());

// `VmObjectPhysical::lock_ref()` reinterprets `self.lock` as a `VmObjectMutex`, which is only
// sound while the compile-time flags of both lock classes match.
zr::static_assert!(
    <VmObjectPhysicalLockClass as LockClass>::FLAGS == <VmObjectLockClass as LockClass>::FLAGS
);

// Manual `Send` and `Sync` impls are required because `vmo: VmObject` contains raw-pointer `KCell`
// fields, and even when `VmObject: Send + Sync`, `parent: KCell<Option<RefPtr<VmObjectPhysical>>,
// ChildListLockClass>` is self-referential through `RefPtr`'s manual `where T: Send + Sync` impls,
// which prevents auto-trait coinduction.
//
// SAFETY: Transferring ownership of, or destroying, a `VmObjectPhysical` (including via
// `RefPtr<VmObjectPhysical>`) across kernel threads is sound because neither the object nor its C++
// heap allocation has thread-local affinity:
// - `vmo`: Embedded at offset 0 of a C++-heap-allocated `VmObjectPhysical`. Its `ref_count`
//   (`fbl::RefCounted`) and `user_id` (`RelaxedAtomicU64`) are atomic, `canary` and `options` are
//   plain data immutable while live, and its intrusive list nodes, raw pointers, metadata, and
//   `deferred_deleter` reference only kernel-global lists and heap allocations with no per-thread
//   state.
// - `lock`: `KMutex<VmObjectPhysicalLockClass, TrackedCriticalMutex>` is `Send`
//   (`TrackedCriticalMutex: Send`), and `Mutex::destroy` (`rust_vm_object_physical_destroy`)
//   requires only unlocked thread context rather than running on the constructing thread.
// - `size`, `base`, `is_slice`, `parent_user_id`: Plain `Copy` metadata (`u64`, `PAddr`, `bool`)
//   with no thread affinity (`Send`).
// - `parent`: `KCell<Option<RefPtr<VmObjectPhysical>>, ChildListLockClass>` holds at most an
//   owning pointer to an ancestor `VmObjectPhysical` on the kernel heap (forming a finite acyclic
//   slice-parent chain); moving or dropping that pointer on another thread has no thread affinity
//   for the same reasons.
// - Atomic refcounting and cross-thread `recycle`: `HasRefCount::ref_count` delegates to
//   `vmo.ref_count()`, whose `RefCounted::release` performs a `Release` atomic decrement paired
//   with an `Acquire` fence on the last reference so all prior accesses on other threads
//   happen-before `VmObjectPhysical::recycle`. `recycle` calls `cpp_vm_object_physical_free`
//   (`delete vmo`), which unlinks under `AllVmosLock` and `ChildListLock`, transfers any `parent`
//   to `VmDeferredDeleter::DoDeferredDelete`, runs `rust_vm_object_physical_destroy` and
//   `~VmObject()`, and frees the C++ kernel heap allocation, all of which are valid on any kernel
//   thread in thread context.
unsafe impl Send for VmObjectPhysical {}

// SAFETY: Sharing `&VmObjectPhysical` concurrently across multiple kernel threads cannot cause data
// races or unsynchronized interior mutation:
// - `vmo`: `canary`, `options`, and struct padding are immutable while live; `ref_count`
//   (`fbl::RefCounted`) and `user_id` (`RelaxedAtomicU64`) use atomic operations; and every
//   remaining field mutated while live (`cache_policy`, `mapping_list_root`, `mapping_list_len`,
//   and `name` under this VMO's `lock`; `child_list_node`, `children_list_head`, and
//   `children_list_len` under the singleton `VmObject::ChildListLock`; `global_list_node` under the
//   singleton `VmObject::AllVmosLock`; `child_observer` under the singleton
//   `VmObject::ChildObserverLock`; and `deferred_deleter` under the singleton
//   `DEFERRED_DELETE_LOCK`) lives inside `KCell` (`UnsafeCell`) and is accessed only while holding
//   its respective mutex.
// - `lock`: `KMutex<VmObjectPhysicalLockClass, TrackedCriticalMutex>` is `Sync`
//   (`TrackedCriticalMutex: Sync`), internally synchronizing concurrent lock acquisitions across
//   Rust and C++.
// - `size`, `base`, `is_slice`, `parent_user_id`: Plain `Copy + Sync` metadata initialized in place
//   by `rust_vm_object_physical_init` before publication and never mutated while live.
// - `parent`: Wrapped in `KCell<Option<RefPtr<VmObjectPhysical>>, ChildListLockClass>`
//   (`UnsafeCell`), with every shared or mutable access (`set_mapping_cache_policy`,
//   `rust_vm_object_physical_set_parent_locked`, `rust_vm_object_physical_take_parent_locked`)
//   serialized exclusively by the singleton `VmObject::ChildListLock`; any stored
//   `RefPtr<VmObjectPhysical>` only shares `&VmObjectPhysical` or updates its atomic `ref_count`.
// - Atomic refcounting and cross-thread `recycle`: Concurrent `RefPtr::from_ref`, `Clone`, and
//   `Drop` operations across threads synchronize via `vmo.ref_count()`'s atomic counter, ensuring
//   `VmObjectPhysical::recycle` runs only after the final reference is released and all shared
//   borrows across threads have ended.
unsafe impl Sync for VmObjectPhysical {}

// Compile-time check that `VmObjectPhysical` and `RefPtr<VmObjectPhysical>` implement `Send + Sync`
// and that every non-`vmo` field of `VmObjectPhysical` satisfies `Send + Sync` (forcing any newly
// added field to be audited against the manual `Send`/`Sync` impls above).
const _: () = {
    const fn assert_send_sync<T: Send + Sync>(_: &T) {}
    const _: fn(&VmObjectPhysical, &RefPtr<VmObjectPhysical>) = |vmo_phys, ref_ptr| {
        assert_send_sync(vmo_phys);
        assert_send_sync(ref_ptr);
        let VmObjectPhysical { vmo: _, lock, size, base, is_slice, parent_user_id, parent } =
            vmo_phys;
        assert_send_sync(lock);
        assert_send_sync(size);
        assert_send_sync(base);
        assert_send_sync(is_slice);
        assert_send_sync(parent_user_id);
        assert_send_sync(parent);
    };
};

impl VmObjectPhysical {
    /// Returns a raw pointer to this `VmObjectPhysical` carrying its full enclosing allocation
    /// provenance.
    #[inline]
    fn as_raw(&self) -> *mut phys_bindings::VmObjectPhysical {
        // Recover the C++ allocation's exposed provenance (exposed at `VmObjectPhysical`
        // construction) so C++ FFI helpers can mutate `UnsafeCell`-backed fields or form
        // `fbl::RefPtr(this)` (e.g., `CreateChildSlice`) without inheriting `&self`'s `Freeze`
        // read-only provenance.
        core::ptr::with_exposed_provenance_mut(core::ptr::from_ref(self).addr())
    }

    /// Returns a reference to the `VmObject` private base subobject.
    #[inline]
    pub fn vmo(&self) -> &VmObject {
        &self.vmo
    }

    /// Create a new physical VMO for the given physical region.
    pub fn create(base: PAddr, size: usize) -> Result<RefPtr<VmObjectPhysical>, Status> {
        let mut status: zx_status_t = 0;
        // SAFETY: The pointer derived from `&mut status` is valid for writing.
        let raw: *mut phys_bindings::VmObjectPhysical =
            unsafe { phys_bindings::cpp_vm_object_physical_create(base.0, size, &mut status) };
        Status::ok(status)?;
        // SAFETY: `VmObjectPhysical` has the exact layout and alignment of
        // `phys_bindings::VmObjectPhysical` (asserted above). On `ZX_OK`,
        // `cpp_vm_object_physical_create` exports a non-null, aligned pointer to a freshly
        // C++-heap-allocated `VmObjectPhysical` carrying one owned, already-adopted reference
        // count compatible with `VmObjectPhysical::recycle`.
        Ok(unsafe { RefPtr::from_raw(raw.cast::<Self>()) })
    }

    /// Converts a `RefPtr<VmObjectPhysical>` into a base `RefPtr<VmObject>`.
    #[inline]
    pub fn into_vm_object(this: RefPtr<Self>) -> RefPtr<VmObject> {
        // SAFETY: `vmo` is at offset 0 of `VmObjectPhysical` (asserted above) and shares the exact
        // same `RefCountedUpgradeable` counter (`VmObjectPhysical::ref_count` forwards to
        // `VmObject::ref_count`). `VmObject::recycle` delegates to `VmObject::fbl_recycle()`,
        // which deletes the derived `VmObjectPhysical` just as `VmObjectPhysical::recycle` does.
        // `RefPtr::cast` consumes `this` without dereferencing, preserving the full
        // `VmObjectPhysical` allocation provenance.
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

    /// Validates child slice arguments and computes the slice's physical base address.
    fn validate_child_slice_args(&self, offset: u64, size: u64) -> Result<PAddr, Status> {
        // `self.size` is immutable after initialization, but we still acquire the VMO lock to
        // uphold lockdep checks consistently with `lookup_contiguous` before dropping the lock
        // prior to child VMO allocation on the C++ side.
        ksync::lock!(let _guard = self.lock_lock());

        // Slice must be wholly contained.
        if !in_range(offset, size, self.size) {
            core::hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }

        Ok(PAddr(self.base.0 + offset as usize))
    }

    #[inline]
    fn has_children_locked(&self, _token: &LockToken<'_, ChildListLockClass>) -> bool {
        // SAFETY: `self.as_raw()` points to a live `VmObjectPhysical` and the singleton child list
        // lock is held.
        unsafe { phys_bindings::cpp_vm_object_physical_has_children_locked(self.as_raw()) }
    }

    /// Updates `vmo.cache_policy` while `self`'s object lock is held.
    ///
    /// # Safety
    ///
    /// `_token` must witness that `self.lock_ref()` (this VMO's own lock) is currently held
    /// exclusively by the calling thread.
    #[inline]
    unsafe fn set_cache_policy_locked(
        &self,
        _token: &mut LockToken<'_, VmObjectLockClass>,
        cache_policy: ArchMmuFlags,
    ) {
        // SAFETY: `self.as_raw()` points to a live `VmObjectPhysical` whose `vmo.cache_policy`
        // lives inside an `UnsafeCell` (`KCell`), and per `# Safety` `self`'s object lock is held
        // exclusively by the current thread.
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
        // SAFETY: `KMutex<Class, TrackedCriticalMutex>` is `#[repr(transparent)]` over
        // `TrackedCriticalMutex`, and the compile-time flags of `VmObjectPhysicalLockClass` and
        // `VmObjectLockClass` are asserted equal above. The runtime lockdep class identity is
        // bound when the mutex is initialized by `KMutex::init` (via
        // `rust_vm_object_physical_init`), so viewing it through a different class type does not
        // change it.
        unsafe { &*(&raw const self.lock).cast::<VmObjectMutex>() }
    }

    #[inline]
    fn size_locked(&self, _token: &LockToken<'_, VmObjectLockClass>) -> u64 {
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
        if cache_policy == self.vmo.get_mapping_cache_policy_locked(guard.token()) {
            return Ok(());
        }

        // SAFETY: Acquiring `self.lock_ref()` above succeeded, so we are in blockable thread
        // context with no spinlocks or active `ChainLockTransaction`, and lock ordering places
        // `VmObject::lock` before `VmObject::ChildListLock`.
        let child_list_guard = unsafe { ChildListLockGuard::new() };
        // SAFETY: `child_list_guard` holds the singleton `VmObject::ChildListLock` that guards
        // `self.parent`.
        let has_parent = unsafe { self.parent.get(child_list_guard.token()) }.is_some();

        // If this VMO is mapped already it is not safe to allow its caching policy to change.
        if self.vmo.num_mappings_locked(guard.token()) != 0
            || self.has_children_locked(child_list_guard.token())
            || has_parent
        {
            core::hint::cold_path();
            return Err(Status::BAD_STATE);
        }

        // SAFETY: `guard` holds `self.lock_ref()` exclusively on the current thread.
        unsafe {
            self.set_cache_policy_locked(guard.as_mut().token_mut(), cache_policy);
        }
        Ok(())
    }

    fn create_child_slice(
        &self,
        offset: u64,
        size: u64,
        copy_name: bool,
    ) -> Result<RefPtr<VmObject>, Status> {
        let mut status: zx_status_t = 0;
        // SAFETY: `self.as_raw()` points to this live, C++-heap-allocated `VmObjectPhysical` with
        // full exposed provenance (needed because `CreateChildSlice` constructs `fbl::RefPtr(this)`
        // and stores it in the child's `parent` field), and `status` is valid for writing.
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
        // properly aligned pointer to the offset-0 `VmObject` base subobject of a live, fully
        // initialized C++-heap-allocated `VmObjectPhysical` (whose enclosing provenance was
        // exposed at construction) and transfers ownership of one already-adopted reference count.
        let slice = unsafe { VmObject::from_raw(raw) };
        Ok(slice.expect("create_child_slice returned ZX_OK; must be non-null"))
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

// SAFETY: `VmObjectPhysical` instances are only allocated by C++ `new` (`allocate` always fails,
// so every pointer passed to `recycle` came from C++). `HasRefCount::ref_count` is the single
// `RefCountedUpgradeable` counter of the private `VmObject` base (`vmo`), shared with every
// `RefPtr<VmObject>` to it, so all `RefPtr`s to the object agree on which release is the last and
// `recycle` runs exactly once per object. `ptr` may only carry read-only provenance on `Freeze`
// fields (e.g., when it came from `RefPtr::from_ref`), so recovering the C++ allocation's exposed
// provenance before calling `cpp_vm_object_physical_free` allows C++ to soundly destroy and
// deallocate the object even under cross-language LTO. `cpp_vm_object_physical_free` deletes the
// complete `VmObjectPhysical`, which is the same object `VmObject::fbl_recycle` deletes when the
// last reference is a `RefPtr<VmObject>`.
unsafe impl Recyclable for VmObjectPhysical {
    unsafe fn recycle(ptr: NonNull<Self>) {
        let raw = core::ptr::with_exposed_provenance_mut::<phys_bindings::VmObjectPhysical>(
            ptr.as_ptr().addr(),
        );
        // SAFETY: Caller guarantees `ptr` is the last reference to a live `VmObjectPhysical`
        // allocated on the C++ heap. Recovering exposed provenance restores full read/write and
        // deallocation provenance for `cpp_vm_object_physical_free`.
        unsafe {
            phys_bindings::cpp_vm_object_physical_free(raw);
        }
    }

    fn allocate(_value: Self) -> Result<NonNull<Self>, AllocError> {
        Err(AllocError)
    }
}

// FFI trampolines for C++ calling into Rust `VmObjectPhysical`.

/// Initializes the Rust-owned fields of a `VmObjectPhysical` whose `vmo` field has already been
/// constructed by C++.
///
/// Upon return, all Rust-owned tail fields (`lock`, `size`, `base`, `is_slice`, `parent_user_id`,
/// `parent`) are initialized in place.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `vmo` is non-null, properly aligned for `VmObjectPhysical`, and points to a single live
///   allocation of at least `size_of::<VmObjectPhysical>()` bytes valid for writes of the
///   Rust-owned tail fields.
/// - `(*vmo).vmo` is already initialized, the remaining tail fields (`lock`, `size`, `base`,
///   `is_slice`, `parent_user_id`, `parent`) are uninitialized (not currently holding an active
///   pinned `lock`), and no other reference or thread accesses those tail fields for the duration
///   of this call.
/// - The allocation remains pinned at its address (never moved, overwritten, repurposed, or
///   deallocated) until [`rust_vm_object_physical_destroy`] completes.
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `vm_object_physical.cc`.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_vm_object_physical_init(
    vmo: *mut VmObjectPhysical,
    base: PAddr,
    size: u64,
    is_slice: bool,
    parent_user_id: u64,
) {
    // Compile-time check that every field of `VmObjectPhysical` is accounted for in
    // `rust_vm_object_physical_init`.
    const _: fn(&VmObjectPhysical) = |x| {
        let VmObjectPhysical {
            vmo: _,
            lock: _,
            size: _,
            base: _,
            is_slice: _,
            parent_user_id: _,
            parent: _,
        } = x;
    };

    // SAFETY: Per `# Safety`, `vmo` points to an aligned, live allocation with uninitialized,
    // exclusively-accessed, write-valid tail fields that stay pinned until
    // `rust_vm_object_physical_destroy` completes, so each non-`vmo` field pointer is valid for
    // writes and pin-initialization in place.
    unsafe {
        let Ok(()) = pin_init::PinInit::__pinned_init(KMutex::init(), &raw mut (*vmo).lock);
        (&raw mut (*vmo).size).write(size);
        (&raw mut (*vmo).base).write(base);
        (&raw mut (*vmo).is_slice).write(is_slice);
        (&raw mut (*vmo).parent_user_id).write(parent_user_id);
        (&raw mut (*vmo).parent).write(KCell::new(None));
    }
}

/// Destroys the Rust-owned fields of a `VmObjectPhysical` without dropping `vmo` (which C++
/// destroys via `~VmObject()` after `~VmObjectPhysical()` returns).
///
/// Upon return, all Rust-owned tail fields are destroyed and `(*vmo).vmo` remains initialized for
/// C++ teardown.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `vmo` is non-null, properly aligned for `VmObjectPhysical`, and points to a single live
///   allocation valid for reads and writes of the Rust-owned tail fields whose tail fields were
///   initialized by [`rust_vm_object_physical_init`] and have not yet been destroyed.
/// - `(*vmo).lock` is unlocked (including not held by the calling thread) and this function runs
///   in thread context (required by `Mutex::destroy`).
/// - The caller has exclusive teardown access to the Rust-owned tail fields (`lock`, `size`,
///   `base`, `is_slice`, `parent_user_id`, `parent`) with no concurrent readers, writers, or
///   retained lock pointers, and does not access or destroy them again after this call returns.
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `vm_object_physical.cc`.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_vm_object_physical_destroy(vmo: *mut VmObjectPhysical) {
    // Compile-time check that every field of `VmObjectPhysical` is either explicitly dropped below
    // (`parent`, `lock`), destroyed by C++ (`vmo`), or has no drop glue.
    const fn assert_no_drop<T>(_: &T) {
        const {
            assert!(!core::mem::needs_drop::<T>());
        }
    }
    const _: fn(&VmObjectPhysical) = |x| {
        let VmObjectPhysical { vmo: _, lock: _, parent: _, size, base, is_slice, parent_user_id } =
            x;
        assert_no_drop(size);
        assert_no_drop(base);
        assert_no_drop(is_slice);
        assert_no_drop(parent_user_id);
    };

    // SAFETY: Per `# Safety`, `vmo` points to initialized, exclusively-owned, read/write-valid
    // Rust tail fields of a `VmObjectPhysical` with `lock` unlocked in thread context. Drop only
    // the fields with drop glue (`parent` and `lock`); C++ runs `~VmObject()` on `vmo`.
    unsafe {
        core::ptr::drop_in_place(&raw mut (*vmo).parent);
        core::ptr::drop_in_place(&raw mut (*vmo).lock);
    }
}

/// Returns a raw pointer to `vmo`'s lock for C++.
///
/// The returned `*mut KMutex` is valid only while `vmo` remains live and pinned (until
/// [`rust_vm_object_physical_destroy`]).
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `vm_object_physical.cc`.
#[unsafe(no_mangle)]
extern "C" fn rust_vm_object_physical_get_lock(
    vmo: &VmObjectPhysical,
) -> *mut KMutex<VmObjectPhysicalLockClass, TrackedCriticalMutex> {
    vmo.lock.to_mut_ptr()
}

/// Returns the size of `vmo` in bytes for C++.
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `vm_object_physical.cc`.
#[unsafe(no_mangle)]
extern "C" fn rust_vm_object_physical_get_size(vmo: &VmObjectPhysical) -> u64 {
    vmo.size
}

/// Returns whether `vmo` is a child slice for C++.
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `vm_object_physical.cc`.
#[unsafe(no_mangle)]
extern "C" fn rust_vm_object_physical_get_is_slice(vmo: &VmObjectPhysical) -> bool {
    vmo.is_slice
}

/// Returns the parent user ID of `vmo` for C++.
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `vm_object_physical.cc`.
#[unsafe(no_mangle)]
extern "C" fn rust_vm_object_physical_get_parent_user_id(vmo: &VmObjectPhysical) -> u64 {
    vmo.parent_user_id
}

/// Takes and clears `vmo`'s parent reference, returning it as an exported raw pointer (or null).
///
/// When non-null, the returned pointer carries full enclosing allocation provenance and transfers
/// ownership of the stored reference count to the caller, which must adopt (e.g., via
/// `fbl::ImportFromRawPtr`) or release it.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - The current thread exclusively holds `VmObject::ChildListLock` for the duration of this call.
/// - No other `&` or `&mut` borrow of `vmo.parent` is live on the current thread during this call.
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `vm_object_physical.cc`.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_vm_object_physical_take_parent_locked(
    vmo: &VmObjectPhysical,
) -> *mut VmObjectPhysical {
    // SAFETY: Per `# Safety`, the current thread exclusively holds the singleton
    // `VmObject::ChildListLock` for the duration of this call with no overlapping borrows of
    // `vmo.parent`.
    let mut token = unsafe { LockToken::<ChildListLockClass>::new() };
    // SAFETY: `token` represents exclusive access to `vmo.parent` with no overlapping borrows.
    let parent = unsafe { vmo.parent.get_mut(&mut token) }.take();
    match parent {
        Some(ref_ptr) => {
            // Recover full enclosing allocation provenance exposed at construction in case
            // `ref_ptr` was created from `&VmObjectPhysical` (e.g., `RefPtr::from_ref`).
            core::ptr::with_exposed_provenance_mut(RefPtr::into_raw(ref_ptr).addr())
        }
        None => core::ptr::null_mut(),
    }
}

/// Sets `vmo`'s parent reference, taking ownership of the reference carried by `parent` (if
/// non-null).
///
/// # Safety
///
/// The caller must ensure that:
///
/// - The current thread exclusively holds `VmObject::ChildListLock` for the duration of this call.
/// - No other `&` or `&mut` borrow of `vmo.parent` is live on the current thread during this call.
/// - `parent` is null or a properly aligned pointer to a live, fully initialized,
///   C++-heap-allocated `VmObjectPhysical` whose allocation provenance was exposed at construction,
///   carrying one owned, already-adopted reference count transferred to this function (the caller
///   must not release or reuse it).
/// - Replacing any previously stored `Some(old_parent)` will not drop the final reference to
///   `old_parent` (because `~VmObjectPhysical()` acquires `VmObject::ChildListLock` and would
///   recursively deadlock).
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `vm_object_physical.cc`.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_vm_object_physical_set_parent_locked(
    vmo: &VmObjectPhysical,
    parent: *mut VmObjectPhysical,
) {
    let parent_ref = if parent.is_null() {
        None
    } else {
        let parent = core::ptr::with_exposed_provenance_mut::<VmObjectPhysical>(parent.addr());
        // SAFETY: Per `# Safety`, `parent` is non-null, aligned, points to a live, fully
        // initialized, C++-heap-allocated `VmObjectPhysical` with exposed allocation provenance,
        // and transfers ownership of one already-adopted reference count.
        Some(unsafe { RefPtr::from_raw(parent) })
    };
    // SAFETY: Per `# Safety`, the current thread exclusively holds `VmObject::ChildListLock` for
    // the duration of this call with no overlapping borrows of `vmo.parent`.
    let mut token = unsafe { LockToken::<ChildListLockClass>::new() };
    // SAFETY: `token` represents exclusive access to `vmo.parent` with no overlapping borrows.
    let old_parent = core::mem::replace(unsafe { vmo.parent.get_mut(&mut token) }, parent_ref);
    // Per `# Safety`, dropping `old_parent` will not release its final reference.
    drop(old_parent);
}

/// Sets the mapping cache policy of `vmo` for C++.
///
/// # Safety
///
/// The caller must ensure that mapping `vmo`'s memory with `cache_policy` satisfies
/// [`VmObjectInterface::set_mapping_cache_policy`]'s `# Safety` contract.
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `vm_object_physical.cc`.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_vm_object_physical_set_mapping_cache_policy(
    vmo: &VmObjectPhysical,
    cache_policy: ArchMmuFlags,
) -> Result<(), Status> {
    // SAFETY: Forwarded from `# Safety`.
    unsafe { vmo.set_mapping_cache_policy(cache_policy) }
}

/// Validates child slice arguments and computes the slice's physical base address.
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `vm_object_physical.cc`.
#[unsafe(no_mangle)]
extern "C" fn rust_vm_object_physical_validate_child_slice_args(
    vmo: &VmObjectPhysical,
    offset: u64,
    size: u64,
) -> ValidateChildSliceResult {
    match vmo.validate_child_slice_args(offset, size) {
        Ok(base) => ValidateChildSliceResult { status: Ok(()), base },
        Err(err) => ValidateChildSliceResult { status: Err(err), base: PAddr(0) },
    }
}
