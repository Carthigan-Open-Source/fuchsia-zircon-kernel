// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::arch_vm_aspace::{
    ARCH_UNMAP_OPTION_ENLARGE, ARCH_UNMAP_OPTION_HARVEST, ARCH_UNMAP_OPTION_NONE, ArchMmuFlags,
    ArchVmAspace, CachePolicy, ExistingEntryAction,
};
use super::attribution::AttributionCounts;
use super::fault::{self, flag as pf_flag};
use super::page_source::MultiPageRequest;
use super::stream_size_manager::StreamSizeManager;
use super::vm::{vm_get_zero_page_paddr, vm_ktrace_duration};
use super::vm_address_region::{
    LifeCycleState, MemoryPriority, RegionCursorMut, RegionOrMappingCommon, RegionOwner,
    VmAddressRegion, VmAddressRegionOrMapping, VmAspaceGuard, allocate_exposed, flag, free_exposed,
};
use super::vm_aspace::{VmAspace, VmAspaceLockClass, VmAspaceRegionLockClass};
use super::vm_cow_pages::DeferredOps;
use super::vm_object::{
    Resizability, SnapshotType, VmObject, VmObjectInterface, VmObjectLockClass,
};
use super::vm_object_paged::VmObjectPaged;
use super::vm_object_physical::VmObjectPhysical;
use crate::btree::{
    BTree, Cursor as BTreeCursor, CursorMut as BTreeCursorMut, GlobalSlabAllocator, InsertError,
};
use crate::counters::define_kcounter;
use crate::kernel::types::{PAddr, VAddr};
use crate::ksync_kernel::CriticalMutexOrderedPolicy;
use crate::ktrace::ArgValue;
use ::page as kernel_page;
use core::cell::{Cell, UnsafeCell};
use core::cmp::{max, min};
use core::fmt::Write;
use core::hint;
use core::marker::PhantomPinned;
use core::mem::{self, ManuallyDrop, MaybeUninit, offset_of};
use core::ops::Deref;
use core::pin::Pin;
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicBool, Ordering};
use debug::dprintf::KernelConsoleWriter;
use debug::{ltracef, tracef};
use fbl::{BoundedVec, Canary, HasRefCount, Recyclable, RefCounted, RefPtr, UninitRecyclable};
use kalloc::AllocError;
use ksync::{KCell, LockToken};
use libarch::store_memory_barrier;
use pin_init::{PinInit, pin_data, pin_init, pinned_drop, stack_pin_init, stack_try_pin_init};
use zx_status::Status;

define_kcounter!(VM_MAPPING_ATTRIBUTION_QUERIES, "vm.attributed_memory.mapping.queries", Sum);
define_kcounter!(VM_MAPPINGS_STATE_DEAD, "vm.aspace.mapping.state.dead", Sum);
define_kcounter!(VM_MAPPINGS_PROTECT_NO_WRITE, "vm.aspace.mapping.protect_without_write", Sum);
define_kcounter!(VM_MAPPINGS_MERGED, "vm.aspace.mapping.merged_neighbors", Sum);

const LOCAL_TRACE: u32 = 0;

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mergeable {
    No = 0,
    Yes = 1,
}

/// The MMU flags of a protection region and where it ends.
#[derive(Debug, Clone, Copy)]
pub struct FlagsRange {
    /// The MMU flags of the region.
    pub mmu_flags: ArchMmuFlags,
    /// The end of the region.
    pub region_top: u64,
}

/// Whether `VmMapping::destroy_locked_object` unmaps the mapping from the arch aspace.
#[derive(Copy, Clone, Eq, PartialEq)]
enum DestroyUnmap {
    No,
    Yes,
}

/// Whether `VmMapping::destroy_locked_object` removes the mapping from its parent's subregions.
enum DestroyRemoveFromParent<'a, 'c> {
    No,
    Yes,
    YesAt(&'a mut RegionCursorMut<'c>),
}

/// Whether `VmMapping::activate_locked` inserts the mapping into its parent's subregions and the
/// VMO's mapping list.
#[derive(Copy, Clone, Eq, PartialEq)]
enum ActivateInsertRegions {
    No,
    Yes,
}

/// A representation of the mapping of a VMO into the address space
///
/// # Pinning
///
/// A `VmMapping` is address-sensitive: the mapping list of its `object` and the `last_fault` of its
/// aspace point to it. It is `!Unpin` and only created by a pin-initializer, so every `VmMapping`
/// is pinned from its initialization until it is dropped.
#[pin_data(PinnedDrop)]
#[repr(C)]
pub struct VmMapping {
    common: RegionOrMappingCommon,
    canary: ManuallyDrop<Canary<{ fbl::magic(b"VMAP") }>>,
    /// Whether this mapping may be merged with other adjacent mappings. A mergeable mapping is just
    /// a region that can be represented by any `VmMapping` object, not specifically this one.
    mergeable: KCell<Mergeable, VmAspaceLockClass>,
    /// TODO(https://fxbug.dev/42106188): Tracks whether this mapping has been transitioned into a
    /// private clone to allow for writes to safely be done without modifying a VMO that the mapping
    /// does not have permission to.
    private_clone: bool,
    /// Tracks whether the `object` has been reset (i.e. is `None`) or not. `object` is always
    /// `Some` at construction and only ever performs a single transition, which is to `None`, prior
    /// to destruction. The reset of `object`, and hence the modification of this value, happens
    /// under both the aspace lock and the `object` lock. See `page_fault` for usage of this.
    object_reset: AtomicBool,
    /// The protection flags of this mapping are tracked as a series of contiguous
    /// virtual address ranges. Since the base address of the mapping is known (`base`),
    /// we only need to store the flags for the first range, and then the start address
    /// and flags for any subsequent ranges where the protections change.
    ///
    /// `first_region_arch_mmu_flags` holds the MMU flags for the interval starting
    /// exactly at `base`. If the protection ranges are empty, these flags apply to the
    /// entire mapping: `[base, base + size)`.
    ///
    /// This can be read with either lock held, but requires both locks to write it.
    first_region_arch_mmu_flags: UnsafeCell<ArchMmuFlags>,
    /// pointer and region of the object we are mapping.
    /// The `object` cannot be immutable, as it gets reset, but logically it is a constant value
    /// from construction until it gets reset, and then it stays `None` until the mapping is
    /// destructed.
    ///
    /// # Safety
    ///
    /// `Some` while the mapping's state is `LifeCycleState::NotReady` or `LifeCycleState::Alive`.
    object: ManuallyDrop<UnsafeCell<Option<RefPtr<VmObject>>>>,
    object_offset: u64,
    /// This can be read with either lock held, but requires both locks to write it.
    rest_protection_ranges: UnsafeCell<ProtectionRanges>,
    /// Makes `VmMapping` `!Unpin`, as no other field does.
    #[pin]
    _pin: PhantomPinned,
}

zr::static_assert!(offset_of!(VmMapping, common) == 0);

// Compile-time check that `VmMapping` stays `!Unpin`: its VMO's mapping list points to it, so it
// must never be moved. If `VmMapping` were `Unpin` both impls would apply and the call to
// `check_not_unpin` would be ambiguous.
const _: () = {
    trait AssertNotUnpin<const N: usize> {}
    impl<T: ?Sized> AssertNotUnpin<0> for T {}
    impl<T: ?Sized + Unpin> AssertNotUnpin<1> for T {}

    const fn check_not_unpin<T: ?Sized + AssertNotUnpin<N>, const N: usize>() {}
    check_not_unpin::<VmMapping, _>();
};

#[pinned_drop]
impl PinnedDrop for VmMapping {
    #[inline]
    fn drop(self: Pin<&mut Self>) {
        // `canary` and `object` are `ManuallyDrop` and dropped here, before the compiler drops
        // `common`, so that `common` and its `RefPtr<VmAspace>` outlive them, as C++ destroys a
        // derived class before its base. The compiler drops `rest_protection_ranges` after
        // `common`, which is fine as freeing its nodes does not use `common` or the aspace.
        let this = self.project();
        // SAFETY: `canary` was initialized by this mapping's pin-initializer, this is its only
        // drop as `PinnedDrop::drop` runs once, and it is not used after this.
        unsafe { ManuallyDrop::drop(this.canary) };
        ltracef!(
            "{:p} aspace {:p} base {:#x} size {:#x}\n",
            this.common,
            &**this.common.aspace(),
            this.common.base().0,
            this.common.size()
        );
        if this.common.is_dead_mut() {
            VM_MAPPINGS_STATE_DEAD.add(-1);
        }
        // SAFETY: `object` was initialized by this mapping's pin-initializer, this is its only
        // drop as `PinnedDrop::drop` runs once, and it is not used after this.
        unsafe { ManuallyDrop::drop(this.object) };
    }
}

type ProtectionRangesTree = BTree<usize, ArchMmuFlags>;
type ProtectionRangesCursor<'a> = BTreeCursor<'a, usize, ArchMmuFlags>;

/// A B-Tree that records any transitions in protection. Each entry consists of a `usize` key and
/// an `ArchMmuFlags` value. A node (addr, flags) means that the range starting at `addr` has the
/// protections `flags`, up until the address of the next node in the tree, or `base() + size()` if
/// it is the last node.
struct ProtectionRanges(ProtectionRangesTree);

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<ProtectionRanges>()
};

impl ProtectionRanges {
    #[inline]
    const fn new() -> Self {
        Self(ProtectionRangesTree::new(GlobalSlabAllocator))
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    #[inline]
    fn clear(&mut self) {
        self.0.clear();
    }

    #[inline]
    fn first(&self) -> ProtectionRangesCursor<'_> {
        self.0.first()
    }

    #[inline]
    fn first_mut(&mut self) -> ProtectionRangesCursorMut<'_> {
        ProtectionRangesCursorMut(self.0.first_mut())
    }

    /// Returns a cursor at the last transition at or before `key`, or before the first transition
    /// if there is none.
    #[inline(never)]
    fn find_le(&self, key: usize) -> ProtectionRangesCursor<'_> {
        self.0.find_le(&key)
    }

    #[inline(never)]
    fn lower_bound_mut(&mut self, key: usize) -> ProtectionRangesCursorMut<'_> {
        ProtectionRangesCursorMut(self.0.lower_bound_mut(&key))
    }

    #[inline]
    fn last(&self) -> ProtectionRangesCursor<'_> {
        self.0.last()
    }

    #[inline]
    fn last_mut(&mut self) -> ProtectionRangesCursorMut<'_> {
        ProtectionRangesCursorMut(self.0.last_mut())
    }

    /// Inserts `flags` at `key`. It is an error to insert a duplicate key.
    ///
    /// Fails with `Status::NO_MEMORY` if internal nodes needed to, but could not be, allocated, in
    /// which case the tree is left in an unmodified state.
    #[inline]
    fn insert_range(&mut self, key: usize, flags: ArchMmuFlags) -> Result<(), Status> {
        self.0.insert_value(key, flags).map_err(map_insert_error)
    }

    /// Removes the transition at `key`, which must exist.
    #[inline]
    fn remove_range(&mut self, key: usize) {
        let removed = self.0.remove_key(key);
        debug_assert!(removed);
    }

    /// Replaces the flags of the existing transition at `key`. Panics if there is none.
    // Only a protect that starts after the base of the mapping needs this lookup.
    #[inline(never)]
    fn replace_range(&mut self, key: usize, flags: ArchMmuFlags) {
        // Only a broken mapping reaches this panic.
        #[cold]
        #[inline(never)]
        fn missing_protection_range() -> ! {
            panic!("no protection range at the key");
        }

        let Some(slot) = self.0.get_mut(&key) else {
            missing_protection_range();
        };
        *slot = flags;
    }
}

/// An exclusive cursor into a mapping's protection ranges.
struct ProtectionRangesCursorMut<'a>(BTreeCursorMut<'a, usize, ArchMmuFlags>);

impl ProtectionRangesCursorMut<'_> {
    #[inline]
    fn get(&self) -> Option<(usize, &ArchMmuFlags)> {
        self.0.get()
    }

    /// Like `ProtectionRanges::insert_range`, but uses the cursor as a hint of an item to insert
    /// near, and moves the cursor to the new item. The cursor can be to an invalid location (i.e.
    /// `last_mut()` of an empty tree). On failure the cursor is unchanged.
    #[inline]
    fn insert_range_hint(&mut self, key: usize, flags: ArchMmuFlags) -> Result<(), Status> {
        self.0.insert(key, flags).map_err(map_insert_error)
    }

    /// Removes the item at the cursor, which must be valid, and moves the cursor to the item that
    /// followed it.
    #[inline]
    fn erase_range(&mut self) {
        let removed = self.0.remove();
        debug_assert!(removed.is_some());
    }
}

#[inline]
fn map_insert_error(err: InsertError) -> Status {
    hint::cold_path();
    debug_assert!(matches!(err, InsertError::OutOfMemory));
    Status::NO_MEMORY
}

// SAFETY: `allocate_uninit` allocates with `allocate_exposed`, `recycle_uninit` frees with
// `kalloc::Box` through the pointer `allocate_uninit` returned, and `recycle` frees with
// `free_exposed`, so through any pointer to the mapping, whatever its provenance. Every `VmMapping`
// is constructed in place by `RefPtr::pin_init` in storage that `allocate_uninit` returned.
unsafe impl Recyclable for VmMapping {
    // Cold and out of line, so the destructor is not inlined into every `RefPtr` drop.
    #[cold]
    #[inline(never)]
    unsafe fn recycle(ptr: NonNull<Self>) {
        // SAFETY: `ptr` points to an initialized `VmMapping`, which is in storage that
        // `allocate_exposed` returned, has no references left and is not used afterwards.
        unsafe { free_exposed(ptr) }
    }
}

// SAFETY: As for `Recyclable` above.
unsafe impl UninitRecyclable for VmMapping {
    fn allocate_uninit() -> Result<NonNull<MaybeUninit<Self>>, AllocError> {
        allocate_exposed()
    }

    unsafe fn recycle_uninit(ptr: NonNull<MaybeUninit<Self>>) {
        // SAFETY: `ptr` was allocated as a `kalloc::Box`, has no references left and is not used
        // afterwards.
        drop(unsafe { kalloc::Box::from_non_null(ptr) });
    }
}

impl HasRefCount for VmMapping {
    #[inline]
    fn ref_count(&self) -> &RefCounted {
        (**self).ref_count()
    }
}

impl Deref for VmMapping {
    type Target = RegionOrMappingCommon;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.common
    }
}

// SAFETY: `VmMapping` is not tied to the thread that created it, and its `ProtectionRanges` is
// `Send` (asserted above).
unsafe impl Send for VmMapping {}
// SAFETY: Mutable state of `VmMapping` is only accessed with the aspace lock or the object lock
// held, or atomically, and its `ProtectionRanges`, which readers under either lock share, is
// `Sync` (asserted above).
unsafe impl Sync for VmMapping {}

impl VmMapping {
    /// The maximum number of pages that a page fault can optimistically extend the fault to
    /// include. This is defined and exposed here for the purposes of unittests.
    pub const PAGE_FAULT_MAX_OPTIMISTIC_PAGES: usize = 16;

    /// private constructor, use `VmAddressRegion::create...()` instead
    ///
    /// `ranges` makes the protection ranges inside the new mapping's initializer, so a caller that
    /// passes `ProtectionRanges::new` has no tree to carry, or to drop on failure, before the
    /// allocation.
    #[expect(clippy::too_many_arguments)]
    fn new_with_ranges(
        parent: &VmAddressRegion,
        private_clone: bool,
        base: usize,
        size: usize,
        vmar_flags: u32,
        vmo: RefPtr<VmObject>,
        vmo_offset: u64,
        first_mmu_flags: ArchMmuFlags,
        ranges: impl FnOnce() -> ProtectionRanges,
        mergeable: Mergeable,
    ) -> impl PinInit<Self> {
        pin_init!(Self {
            // SAFETY: The result is stored as the `common` field of this `VmMapping`, and
            // `is_mapping` is `true`.
            common: unsafe {
                RegionOrMappingCommon::new(base, size, vmar_flags, RegionOwner::Child(parent), true)
            },
            canary: ManuallyDrop::new(Canary::new()),
            mergeable: KCell::new(mergeable),
            private_clone,
            object_reset: AtomicBool::new(false),
            first_region_arch_mmu_flags: UnsafeCell::new(first_mmu_flags),
            // A new mapping is `NotReady` and has an object.
            object: ManuallyDrop::new(UnsafeCell::new(Some(vmo))),
            object_offset: vmo_offset,
            rest_protection_ranges: UnsafeCell::new(ranges()),
            _pin: PhantomPinned,
        })
    }

    fn trace_new(&self, vmo_offset: u64) {
        ltracef!("{:p}\n", self);
        ltracef!(
            "{:p} aspace {:p} base {:#x} size {:#x} offset {:#x}\n",
            self,
            &**self.aspace(),
            self.base().0,
            self.size(),
            vmo_offset
        );
    }

    /// Marks this mapping as being a candidate for merging, and will immediately attempt to merge
    /// with any neighboring mappings. Making a mapping mergeable essentially indicates that you
    /// will no longer use this specific `VmMapping` instance to refer to the referenced region, and
    /// will access the region via the parent vmar in the future, and so the region merely needs to
    /// remain valid through some `VmMapping`.
    /// For this the function requires you to hand in your last remaining `RefPtr` to the mapping.
    pub fn mark_mergeable(mapping: RefPtr<VmMapping>) {
        ksync::lock!(let mut region_guard = mapping.region_lock().lock());
        ksync::lock!(let mut guard = mapping.lock().lock());
        // Now that we have the lock check this mapping is still alive and we haven't raced with
        // some kind of destruction.
        if mapping.state_locked(guard.token()) != LifeCycleState::Alive {
            hint::cold_path();
            return;
        }
        // Skip marking any vdso segments mergeable. Although there is currently only one vdso
        // segment and so it would never actually get merged, marking it mergeable is technically
        // incorrect.
        if mapping
            .aspace()
            .vdso_code_mapping_locked(guard.token())
            .is_some_and(|m| ptr::eq(m, RefPtr::as_ptr(&mapping)))
        {
            hint::cold_path();
            return;
        }
        mapping.set_mergeable_locked(guard.as_mut().token_mut(), Mergeable::Yes);
        Self::try_merge_neighbors_locked(
            &mapping,
            region_guard.as_mut().token_mut(),
            guard.as_mut().token_mut(),
        );
    }

    /// Returns the offset into the underlying VMO for this mapping.
    pub fn object_offset(&self) -> u64 {
        self.object_offset
    }

    fn first_region_arch_mmu_flags_locked(
        &self,
        _aspace_token: &LockToken<'_, VmAspaceLockClass>,
    ) -> ArchMmuFlags {
        // SAFETY: The aspace lock is held.
        unsafe { *self.first_region_arch_mmu_flags.get() }
    }

    fn first_region_arch_mmu_flags_locked_object(
        &self,
        _object_token: &LockToken<'_, VmObjectLockClass>,
    ) -> ArchMmuFlags {
        // SAFETY: The object lock is held.
        unsafe { *self.first_region_arch_mmu_flags.get() }
    }

    fn set_first_region_arch_mmu_flags_locked(
        &self,
        _aspace_token: &LockToken<'_, VmAspaceLockClass>,
        _object_token: &mut LockToken<'_, VmObjectLockClass>,
        flags: ArchMmuFlags,
    ) {
        // SAFETY: Both guarding locks are held.
        unsafe {
            *self.first_region_arch_mmu_flags.get() = flags;
        }
    }

    fn mergeable_locked(&self, token: &LockToken<'_, VmAspaceLockClass>) -> Mergeable {
        // SAFETY: The aspace lock is held.
        *unsafe { self.mergeable.get(token) }
    }

    fn set_mergeable_locked(
        &self,
        token: &mut LockToken<'_, VmAspaceLockClass>,
        mergeable: Mergeable,
    ) {
        // SAFETY: The aspace lock is held.
        *unsafe { self.mergeable.get_mut(token) } = mergeable;
    }

    #[inline]
    fn rest_protection_ranges_locked<'a>(
        &'a self,
        _token: &'a LockToken<'_, VmAspaceLockClass>,
    ) -> &'a ProtectionRanges {
        // SAFETY: The aspace lock is held, so the tree is not written concurrently, and the token
        // is borrowed for `'a`, so `rest_protection_ranges_mut_locked` cannot be called while the
        // result is live.
        unsafe { &*self.rest_protection_ranges.get() }
    }

    #[inline]
    fn rest_protection_ranges_locked_object<'a>(
        &'a self,
        _token: &'a LockToken<'_, VmObjectLockClass>,
    ) -> &'a ProtectionRanges {
        // SAFETY: The object lock is held, so the tree is not written concurrently, and the token
        // is borrowed for `'a`, so `rest_protection_ranges_mut_locked` cannot be called while the
        // result is live.
        unsafe { &*self.rest_protection_ranges.get() }
    }

    #[inline]
    fn rest_protection_ranges_mut_locked<'a>(
        &'a self,
        _aspace_token: &'a mut LockToken<'_, VmAspaceLockClass>,
        _object_token: &'a mut LockToken<'_, VmObjectLockClass>,
    ) -> &'a mut ProtectionRanges {
        // SAFETY: Both locks are held and their tokens are borrowed exclusively for `'a`, so
        // nothing else accesses `self.rest_protection_ranges` during `'a`.
        unsafe { &mut *self.rest_protection_ranges.get() }
    }

    /// Returns the protection ranges of both `self` and `other`, mutably, under a single borrow of
    /// the lock tokens.
    ///
    /// # Safety
    ///
    /// `other` is not `self`.
    #[inline]
    unsafe fn rest_protection_ranges_pair_mut_locked<'a>(
        &'a self,
        other: &'a VmMapping,
        _aspace_token: &'a mut LockToken<'_, VmAspaceLockClass>,
        _object_token: &'a mut LockToken<'_, VmObjectLockClass>,
    ) -> (&'a mut ProtectionRanges, &'a mut ProtectionRanges) {
        // SAFETY: `self` and `other` are distinct, and both locks are held and their tokens are
        // borrowed exclusively for `'a`, so nothing else accesses their protection ranges during
        // `'a`.
        unsafe {
            (&mut *self.rest_protection_ranges.get(), &mut *other.rest_protection_ranges.get())
        }
    }

    fn object_locked<'a>(
        &'a self,
        _token: &'a LockToken<'_, VmAspaceLockClass>,
    ) -> &'a Option<RefPtr<VmObject>> {
        // SAFETY: The aspace lock is held.
        unsafe { &*self.object.get() }
    }

    /// Returns the address of the object, or null if there is none.
    ///
    /// # Safety-usable invariant
    ///
    /// Two mappings have the same object if and only if this returns the same non-null address for
    /// both.
    #[inline]
    fn object_addr_locked(&self, token: &LockToken<'_, VmAspaceLockClass>) -> *const VmObject {
        self.object_locked(token).as_ref().map_or(ptr::null(), RefPtr::as_ptr)
    }

    /// Returns the object.
    ///
    /// Panics if the mapping is `LifeCycleState::Dead`.
    #[inline]
    pub fn live_object_locked<'a>(
        &'a self,
        token: &'a LockToken<'_, VmAspaceLockClass>,
    ) -> &'a RefPtr<VmObject> {
        assert!(
            matches!(self.state_locked(token), LifeCycleState::NotReady | LifeCycleState::Alive),
            "mapping must be live"
        );
        // SAFETY: The assert above establishes that the mapping is `NotReady` or `Alive`.
        unsafe { self.live_object_locked_unchecked(token) }
    }

    /// Returns the object without checking that there is one.
    ///
    /// # Safety
    ///
    /// The mapping's state is `LifeCycleState::NotReady` or `LifeCycleState::Alive`.
    #[inline]
    unsafe fn live_object_locked_unchecked<'a>(
        &'a self,
        token: &'a LockToken<'_, VmAspaceLockClass>,
    ) -> &'a RefPtr<VmObject> {
        // SAFETY: The mapping is `NotReady` or `Alive`, so its `object` is `Some`.
        unsafe { self.object_locked(token).as_ref().unwrap_unchecked() }
    }

    #[inline]
    fn object_lock_is_held(&self, token: &LockToken<'_, VmAspaceLockClass>) -> bool {
        self.object_locked(token).as_ref().unwrap().lock_ref().raw_mutex().is_held()
    }

    /// Detaches from the object, clears the parent and transitions to `LifeCycleState::Dead`.
    ///
    /// # Safety
    ///
    /// `self` is not in the subregions of its parent, and `object_token` is for the object lock of
    /// its `object`.
    unsafe fn mark_dead_locked(
        &self,
        region_token: &mut LockToken<'_, VmAspaceRegionLockClass>,
        aspace_token: &mut LockToken<'_, VmAspaceLockClass>,
        _object_token: &mut LockToken<'_, VmObjectLockClass>,
    ) {
        // detach from any object we have mapped. Note that we are holding the `aspace.lock()`
        // so we will not race with other threads calling `vmo()`
        // SAFETY: Both the aspace lock and the object lock are held. The mapping is made `Dead`
        // below, before the aspace lock is released, so no one sees a live mapping without an
        // object.
        unsafe { *self.object.get() = None };
        self.object_reset.store(true, Ordering::Relaxed);

        // mark ourself as dead
        // SAFETY: `self` is not in the subregions of its parent, its `object` is `None`, and the
        // object lock of the object it had is held.
        unsafe { self.common.mark_dead_locked(region_token, aspace_token) };
    }

    fn object_reset(&self) -> bool {
        self.object_reset.load(Ordering::Relaxed)
    }

    /// Returns the underlying VMO backing this mapping while the `aspace` lock is held, or `None`
    /// if the mapping is `LifeCycleState::Dead`.
    pub(super) fn vmo_locked(
        &self,
        token: &LockToken<'_, VmAspaceLockClass>,
    ) -> Option<RefPtr<VmObject>> {
        self.object_locked(token).clone()
    }

    /// Returns the underlying VMO backing this mapping.
    pub fn vmo(&self) -> Option<RefPtr<VmObject>> {
        ksync::lock!(let guard = self.lock().lock());
        self.vmo_locked(guard.token())
    }

    /// Returns the memory attributed to this mapping. `guard` is temporarily dropped while the VMO
    /// is queried.
    ///
    /// `guard` must be the guard of this mapping's aspace lock.
    pub(super) fn get_attributed_memory_locked(
        &self,
        guard: Pin<&mut VmAspaceGuard<'_>>,
    ) -> AttributionCounts {
        self.canary.assert();

        if !self.is_alive_locked(guard.token()) {
            return AttributionCounts::default();
        }

        VM_MAPPING_ATTRIBUTION_QUERIES.add(1);

        let vmo = self.live_object_locked(guard.token()).clone();
        let object_offset = self.object_offset();
        let size = self.size() as u64;
        guard.call_unlocked(move || {
            let counts = vmo.get_attributed_memory_in_range(object_offset, size);
            drop(vmo);
            counts
        })
    }

    pub fn get_attributed_memory(&self) -> AttributionCounts {
        self.canary.assert();

        ksync::lock!(let mut guard = self.lock().lock());
        self.get_attributed_memory_locked(guard.as_mut())
    }

    /// Convenience wrapper for `vmo().decommit_range()` with the necessary
    /// offset modification and locking.
    pub fn decommit_range(&self, offset: usize, len: usize) -> Result<(), Status> {
        self.canary.assert();
        ltracef!(
            "{:p} [{:#x}+{:#x}], offset {:#x}, len {:#x}\n",
            self as *const _,
            self.base().0,
            self.size(),
            offset,
            len
        );

        ksync::lock!(let guard = self.lock().lock());
        let token = guard.token();
        if self.state_locked(token) != LifeCycleState::Alive {
            return Err(Status::BAD_STATE);
        }
        let end = offset.checked_add(len).ok_or(Status::OUT_OF_RANGE)?;
        if end > self.size() {
            return Err(Status::OUT_OF_RANGE);
        }
        // `VmObjectInterface::decommit_range` will typically call back into our instance's
        // `VmMapping::aspace_unmap_locked_object`.
        let object = self.live_object_locked(token);
        object.decommit_range(self.object_offset() + offset as u64, len as u64)
    }

    /// Takes a range relative to the vmo and converts it into a virtual address range
    /// relative to `aspace()`. Returns `Some((base, virtual_len))` if a non zero sized intersection
    /// was found, `None` otherwise.
    fn object_range_to_vaddr_range(
        &self,
        _token: &LockToken<'_, VmObjectLockClass>,
        offset: u64,
        len: u64,
    ) -> Option<(VAddr, u64)> {
        debug_assert!(kernel_page::is_aligned(offset as usize));
        debug_assert!(kernel_page::is_aligned(len as usize));

        // Zero sized ranges are considered to have no overlap.
        if len == 0 {
            return None;
        }

        // compute the intersection of the passed in vmo range and our mapping
        let (offset_new, virtual_len) = range_check::get_intersect_offset_len(
            self.object_offset(),
            self.size() as u64,
            offset,
            len,
        )?;

        debug_assert!(virtual_len > 0 && virtual_len <= usize::MAX as u64);
        debug_assert!(offset_new >= self.object_offset());

        ltracef!("intersection offset {:#x}, len {:#x}\n", offset_new, virtual_len);

        // make sure the `base` + `offset` is within our address space
        // should be, according to the range stored in `base()` + `size()`
        let base = self
            .base()
            .0
            .checked_add((offset_new - self.object_offset()) as usize)
            .expect("mapping address overflows");

        // make sure we're only operating within our window
        assert!(base >= self.base().0);
        // `base + virtual_len` is not a `usize` for a range that ends at the top of the address
        // space, so compare `virtual_len` with the part of the mapping at and after `base`.
        assert!(self.size() - (base - self.base().0) >= virtual_len as usize);

        Some((VAddr(base), virtual_len))
    }

    /// The checks of `aspace_unmap_locked_object`, for a mapping that skips the unmap. They are
    /// only for debug builds, the canary too, so that the skip adds no code to a release build.
    #[inline(always)]
    pub(super) fn debug_assert_unmap_skipped_locked_object(
        &self,
        token: &LockToken<'_, VmObjectLockClass>,
    ) {
        debug_assert!(self.canary.valid());
        debug_assert!(self.state_locked_object(token) == LifeCycleState::Alive);
        // SAFETY: The object lock is held, so the pointer is not modified.
        debug_assert!(unsafe { (*self.object.get()).is_some() });
    }

    /// Unmap any pages that map the passed in vmo range from the arch aspace.
    /// May not intersect with this range.
    ///
    /// # Safety
    ///
    /// This mapping is in its VMO's mapping list, `offset` and `len` are page aligned, and nothing
    /// may access the pages that map `[offset, offset + len)` of the VMO in this mapping, or the
    /// rest of any large page they partly cover, in a way that relies on them staying mapped, and
    /// no Rust reference into that memory may be live. If `harvest` is true, any pages mapped in
    /// that range are valid PMM-managed `VmPage`s eligible for `PageQueues::mark_accessed`.
    pub(super) unsafe fn aspace_unmap_locked_object(
        &self,
        token: &LockToken<'_, VmObjectLockClass>,
        offset: u64,
        len: u64,
        harvest: bool,
    ) {
        self.canary.assert();

        // NOTE: must be acquired with the vmo lock held, but doesn't need to take
        // the address space lock, since it will not manipulate its location in the
        // vmar tree. However, it must be held in the `Alive` state across this call.
        //
        // Avoids a race with `destroy_locked` since it removes ourself from the VMO's
        // mapping list with the VMO lock held before dropping this state to `Dead`. The
        // VMO can't call back to us once we're out of their list.
        debug_assert!(self.state_locked_object(token) == LifeCycleState::Alive);

        // The object pointer itself is not accessed in this method, and we do not hold the correct
        // lock for it, but we know the object lock is held and so therefore the pointer is valid
        // and will not be modified. Therefore it's correct to read it here for the purposes of an
        // assert, but cannot be expressed nicely with regular annotations.
        // SAFETY: The object lock is held.
        debug_assert!(unsafe { (*self.object.get()).is_some() });

        ltracef!(
            "region {:p} obj_offset {:#x} size {}, offset {:#x} len {:#x}\n",
            self,
            self.object_offset(),
            self.size(),
            offset,
            len
        );

        // See if there's an intersect.
        let Some((base, new_len)) = self.object_range_to_vaddr_range(token, offset, len) else {
            return;
        };

        // If this is a kernel mapping then we should not be removing mappings out of the arch
        // aspace, unless this mapping has explicitly opted out of this check.
        let aspace = self.aspace();
        debug_assert!(self.is_faultable_or_dynamic());

        let mut aspace_op = aspace.enlarge_arch_unmap();
        if harvest {
            aspace_op |= ARCH_UNMAP_OPTION_HARVEST;
        }

        // SAFETY: `[base, base + new_len)` is part of this mapping and lies within its aspace,
        // nothing relies on it, or on the rest of any large page it partly covers, staying
        // mapped, and no Rust reference into that memory is live. `aspace_op` has
        // `ARCH_UNMAP_OPTION_HARVEST` only if `harvest` is true, and then any
        // pages mapped in that range are valid PMM-managed `VmPage`s eligible for
        // `PageQueues::mark_accessed`.
        let status = unsafe {
            aspace.arch_aspace().unmap(base.0, new_len as usize / kernel_page::SIZE, aspace_op)
        };
        assert!(status.is_ok());
    }

    /// Removes any writeable mappings for the passed in vmo range from the arch aspace.
    /// May fall back to unmapping pages from the arch aspace if necessary.
    ///
    /// # Safety
    ///
    /// This mapping is in its VMO's mapping list, `offset` and `len` are page aligned, and the
    /// pages that map `[offset, offset + len)` of the VMO in this mapping may have write permission
    /// removed. Nothing may access those pages, or the rest of any large page they partly cover, in
    /// a way that relies on them staying mapped, and no Rust reference into that memory may be
    /// live.
    #[inline(never)]
    pub(super) unsafe fn aspace_remove_write_locked_object(
        &self,
        token: &LockToken<'_, VmObjectLockClass>,
        offset: u64,
        len: u64,
    ) {
        ltracef!(
            "region {:p} obj_offset {:#x} size {}, offset {:#x} len {:#x}\n",
            self,
            self.object_offset(),
            self.size(),
            offset,
            len
        );

        self.canary.assert();

        // NOTE: must be acquired with the vmo lock held, but doesn't need to take
        // the address space lock, since it will not manipulate its location in the
        // vmar tree. However, it must be held in the `Alive` state across this call.
        //
        // Avoids a race with `destroy_locked` since it removes ourself from the VMO's
        // mapping list with the VMO lock held before dropping this state to `Dead`. The
        // VMO can't call back to us once we're out of their list.
        debug_assert!(self.state_locked_object(token) == LifeCycleState::Alive);

        // The object pointer itself is not accessed in this method, and we do not hold the correct
        // lock for it, but we know the object lock is held and so therefore the pointer is valid
        // and will not be modified. Therefore it's correct to read it here for the purposes of an
        // assert, but cannot be expressed nicely with regular annotations.
        // SAFETY: The object lock is held.
        debug_assert!(unsafe { (*self.object.get()).is_some() });

        // If this doesn't support writing then nothing to be done, as we know we have no write
        // mappings.
        if (self.flags() & flag::CAN_MAP_WRITE) == 0 {
            return;
        }

        // See if there's an intersect.
        let Some((base, new_len)) = self.object_range_to_vaddr_range(token, offset, len) else {
            return;
        };

        // If this is a kernel mapping then we should not modify mappings in the arch aspace,
        // unless this mapping has explicitly opted out of this check.
        debug_assert!(
            self.is_faultable_or_dynamic(),
            "region {:p} obj_offset {:#x} size {}, offset {:#x} len {:#x}",
            self,
            self.object_offset(),
            self.size(),
            offset,
            len
        );

        let status = self.enumerate_protection_ranges_locked_object(
            token,
            base.0,
            new_len as usize,
            |region_base, region_len, mut mmu_flags| {
                // If this range doesn't currently support being writable then we can skip.
                if !mmu_flags.write {
                    return Err(Status::NEXT);
                }

                // Build new mmu flags without writing.
                mmu_flags.write = false;

                // SAFETY: `region_base` and `region_len` are page aligned, and
                // `[region_base, region_base + region_len)` is part of this mapping and its
                // permissions may be changed to `mmu_flags`. Nothing relies on that range, or on
                // the rest of any large page it partly covers, staying mapped, and no Rust
                // reference into that memory is live.
                let result = unsafe {
                    Self::protect_or_unmap(self.aspace(), region_base, region_len, mmu_flags)
                };
                if result.is_ok() {
                    return Err(Status::NEXT);
                }
                result
            },
        );
        assert!(status.is_ok());
    }

    /// Checks if this is a kernel mapping within the given VMO range, which would be an error to be
    /// unpinning.
    #[cold]
    #[inline(never)]
    pub(super) fn aspace_debug_unpin_locked_object(
        &self,
        token: &LockToken<'_, VmObjectLockClass>,
        offset: u64,
        len: u64,
    ) {
        ltracef!(
            "region {:p} obj_offset {:#x} size {}, offset {:#x} len {:#x}\n",
            self,
            self.object_offset(),
            self.size(),
            offset,
            len
        );

        self.canary.assert();

        // NOTE: must be acquired with the vmo lock held, but doesn't need to take
        // the address space lock, since it will not manipulate its location in the
        // vmar tree. However, it must be held in the `Alive` state across this call.
        //
        // Avoids a race with `destroy_locked` since it removes ourself from the VMO's
        // mapping list with the VMO lock held before dropping this state to `Dead`. The
        // VMO can't call back to us once we're out of their list.
        debug_assert!(self.state_locked_object(token) == LifeCycleState::Alive);

        // See if there's an intersect.
        if self.object_range_to_vaddr_range(token, offset, len).is_none() {
            return;
        }

        // This unpin is not allowed for kernel mappings, unless the mapping has specifically opted
        // out of this debug check due to it performing its own dynamic management.
        debug_assert!(self.is_faultable_or_dynamic());
    }

    /// Returns the minimum of the requested map length, the size of the VMO or, if
    /// `FAULT_BEYOND_STREAM_SIZE` is set, the page containing the stream size. `map_range` can be
    /// trimmed to these lengths as it should not be considered an error to call `map_range` past
    /// the VMO size in a resizable VMO or past the page containing the stream size in a
    /// `FAULT_BEYOND_STREAM_SIZE` VMO.
    ///
    /// # Safety
    ///
    /// `self` is `Alive`, and the caller must ensure `object_token` witnesses ownership of this
    /// mapping's VMO's own lock.
    unsafe fn trimmed_object_range_locked(
        &self,
        aspace_token: &LockToken<'_, VmAspaceLockClass>,
        object_token: &LockToken<'_, VmObjectLockClass>,
        offset: u64,
        len: u64,
    ) -> u64 {
        let vmo_offset = self.object_offset() + offset;
        // SAFETY: This function's `# Safety` requires `self` to be `Alive`.
        let object = unsafe { self.live_object_locked_unchecked(aspace_token) };
        // SAFETY: Per `# Safety`, `object_token` witnesses ownership of `object`'s own VMO lock.
        let vmo_size = unsafe { object.size_locked(object_token) };
        if vmo_offset >= vmo_size {
            return 0;
        }

        let mut trim_len = vmo_size - vmo_offset;

        if (self.flags() & flag::FAULT_BEYOND_STREAM_SIZE) != 0 {
            hint::cold_path();
            let paged = object.as_paged().expect("FAULT_BEYOND_STREAM_SIZE requires a paged VMO");
            debug_assert!(paged.lock_is_held());
            // Creating a fault-beyond-stream-size mapping should have allocated a SSM.
            // SAFETY: Per `# Safety`, `object_token` witnesses ownership of `paged`'s own VMO lock.
            let stream_size = unsafe { paged.saturating_stream_size_locked(object_token) }
                .expect("stream size must be set");
            debug_assert!(stream_size <= vmo_size);
            if vmo_offset >= stream_size {
                return 0;
            }
            trim_len = stream_size - vmo_offset;
        }

        min(trim_len, len)
    }

    /// Enumerates any different protection ranges that exist inside this mapping. The virtual range
    /// specified by `base` and `size` must be within this mapping's base and size. The provided
    /// callback is called in virtual address order for each protection type. `Status::NEXT` and
    /// `Status::STOP` can be used to control iteration, with any other status becoming the return
    /// value of this method.
    #[inline]
    pub(super) fn enumerate_protection_ranges_locked<F>(
        &self,
        token: &LockToken<'_, VmAspaceLockClass>,
        base: usize,
        size: usize,
        func: F,
    ) -> Result<(), Status>
    where
        F: FnMut(usize, usize, ArchMmuFlags) -> Result<(), Status>,
    {
        self.enumerate_protection_ranges(
            || self.is_alive_locked(token),
            || self.rest_protection_ranges_locked(token),
            || self.first_region_arch_mmu_flags_locked(token),
            base,
            size,
            func,
        )
    }

    #[inline]
    fn enumerate_protection_ranges_locked_object<F>(
        &self,
        token: &LockToken<'_, VmObjectLockClass>,
        base: usize,
        size: usize,
        func: F,
    ) -> Result<(), Status>
    where
        F: FnMut(usize, usize, ArchMmuFlags) -> Result<(), Status>,
    {
        self.enumerate_protection_ranges(
            || self.is_alive_locked_object(token),
            || self.rest_protection_ranges_locked_object(token),
            || self.first_region_arch_mmu_flags_locked_object(token),
            base,
            size,
            func,
        )
    }

    #[inline(always)]
    fn enumerate_protection_ranges<'r, F>(
        &self,
        is_alive: impl FnOnce() -> bool,
        rest_protection_ranges: impl FnOnce() -> &'r ProtectionRanges,
        first_region_arch_mmu_flags: impl FnOnce() -> ArchMmuFlags,
        base: usize,
        size: usize,
        mut func: F,
    ) -> Result<(), Status>
    where
        F: FnMut(usize, usize, ArchMmuFlags) -> Result<(), Status>,
    {
        debug_assert!(size > 0 && self.is_in_range(VAddr(base), size));
        // If the mapping is no longer alive, then return early since there's nothing to enumerate.
        if !is_alive() {
            hint::cold_path();
            return Ok(());
        }

        let rest_protection_ranges = rest_protection_ranges();
        if rest_protection_ranges.is_empty() {
            // A single range covers the whole request.
            return match func(base, size, first_region_arch_mmu_flags()) {
                Err(Status::NEXT | Status::STOP) => Ok(()),
                result => result,
            };
        }

        /// Outlined slow path for non-empty `rest_protection_ranges`.
        // It takes `func` as `dyn` so the callers share one copy of it instead of getting one
        // each.
        #[cold]
        #[inline(never)]
        fn enumerate_protection_ranges_slow(
            rest_protection_ranges: &ProtectionRanges,
            first_flags: ArchMmuFlags,
            base: usize,
            size: usize,
            func: &mut dyn FnMut(usize, usize, ArchMmuFlags) -> Result<(), Status>,
        ) -> Result<(), Status> {
            // The last address of the request. Unlike `base + size`, it fits in a `usize` for a
            // range at the top of the address space.
            let last = base.wrapping_add(size.wrapping_sub(1));
            // Find the last transition at or before `base`, which gives the start flags.
            let mut it = rest_protection_ranges.find_le(base);
            let mut flags = match it.get() {
                Some((_, &flags)) => flags,
                None => first_flags,
            };
            // `it` now represents the end point of the first range: the first transition strictly
            // after `base`.
            it.move_next();
            let mut range_start = base;

            loop {
                // Do not copy the flags here: they are not needed if this is `None`.
                let current = it.get();
                // The current range ends at either `last` or just before the next transition
                // point, whichever is earlier. A transition is after `range_start`, so this
                // cannot underflow.
                let range_last = match current {
                    Some((key, _)) => min(key.wrapping_sub(1), last),
                    None => last,
                };
                debug_assert!(range_start <= range_last);

                let len = range_last.wrapping_sub(range_start).wrapping_add(1);
                let result = func(range_start, len, flags);
                if result != Err(Status::NEXT) {
                    if result == Err(Status::STOP) {
                        return Ok(());
                    }
                    return result;
                }

                // If we've reached the end of the requested range, or there are no more
                // transitions, stop. Placing this check here allows the range generation above to
                // also generate the 'trailing' range for the last transition point without needing
                // an extra invocation of `func`.
                let Some((key, next_flags)) = current else {
                    break;
                };
                if key > last {
                    break;
                }

                // Move to the next transition point. `key <= last`, so the range ended just
                // before `key`.
                range_start = key;
                flags = *next_flags;
                it.move_next();
            }
            Ok(())
        }
        /// Takes `func` by value and lends it to the slow path as `dyn`.
        // Takes the address of `func` here, in a cold function, instead of in its callers. A
        // closure of more than two words is passed by pointer anyway, so for it the caller lends
        // it directly instead of copying it into this call.
        #[cold]
        #[inline(never)]
        fn enumerate_protection_ranges_slow_with<F>(
            rest_protection_ranges: &ProtectionRanges,
            first_flags: ArchMmuFlags,
            base: usize,
            size: usize,
            mut func: F,
        ) -> Result<(), Status>
        where
            F: FnMut(usize, usize, ArchMmuFlags) -> Result<(), Status>,
        {
            enumerate_protection_ranges_slow(
                rest_protection_ranges,
                first_flags,
                base,
                size,
                &mut func,
            )
        }
        if const { size_of::<F>() > 2 * size_of::<usize>() } {
            enumerate_protection_ranges_slow(
                rest_protection_ranges,
                first_region_arch_mmu_flags(),
                base,
                size,
                &mut func,
            )
        } else {
            enumerate_protection_ranges_slow_with(
                rest_protection_ranges,
                first_region_arch_mmu_flags(),
                base,
                size,
                func,
            )
        }
    }

    #[inline]
    fn flags_range_at_addr_locked(
        &self,
        token: &LockToken<'_, VmAspaceLockClass>,
        va: usize,
    ) -> FlagsRange {
        self.flags_range_at_addr(
            self.rest_protection_ranges_locked(token),
            || self.first_region_arch_mmu_flags_locked(token),
            va,
        )
    }

    #[inline]
    fn flags_range_at_addr_locked_object(
        &self,
        token: &LockToken<'_, VmObjectLockClass>,
        va: usize,
    ) -> FlagsRange {
        self.flags_range_at_addr(
            self.rest_protection_ranges_locked_object(token),
            || self.first_region_arch_mmu_flags_locked_object(token),
            va,
        )
    }

    #[inline(always)]
    fn flags_range_at_addr(
        &self,
        rest_protection_ranges: &ProtectionRanges,
        first_region_arch_mmu_flags: impl Fn() -> ArchMmuFlags,
        va: usize,
    ) -> FlagsRange {
        if rest_protection_ranges.is_empty() {
            return FlagsRange {
                mmu_flags: first_region_arch_mmu_flags(),
                region_top: self.base().0.wrapping_add(self.size()) as u64,
            };
        }

        /// Outlined slow path for non-empty `rest_protection_ranges`.
        #[cold]
        #[inline(never)]
        fn flags_range_at_addr_slow<'a>(
            this: &VmMapping,
            rest_protection_ranges: &'a ProtectionRanges,
            va: usize,
        ) -> (Option<&'a ArchMmuFlags>, usize) {
            // Find the last transition at or before `va`, which gives the flags of the range that
            // includes `va`.
            let it = rest_protection_ranges.find_le(va);
            let flags = it.get().map(|(_, flags)| flags);
            // The next transition after it is the end of that range.
            let top = match it.peek_next() {
                Some((key, _)) => key,
                None => this.base().0.wrapping_add(this.size()),
            };
            (flags, top)
        }

        let (flags, top) = flags_range_at_addr_slow(self, rest_protection_ranges, va);
        FlagsRange {
            mmu_flags: flags.copied().unwrap_or_else(first_region_arch_mmu_flags),
            region_top: top as u64,
        }
    }

    /// Helper for protect and unmap.
    ///
    /// # Safety
    ///
    /// `base` and `size` are page aligned, and `[base, base + size)` is part of a mapping in
    /// `aspace` whose permissions may be changed to `new_arch_mmu_flags`. Nothing may access that
    /// range, or the rest of any large page it partly covers, in a way that relies on it staying
    /// mapped, and no Rust reference into that memory may be live.
    unsafe fn protect_or_unmap(
        aspace: &VmAspace,
        base: usize,
        size: usize,
        new_arch_mmu_flags: ArchMmuFlags,
    ) -> Result<(), Status> {
        debug_assert!(kernel_page::is_aligned(base) && kernel_page::is_aligned(size));
        // This can never be used to set a WRITE permission since it does not ask the underlying VMO
        // to perform the copy-on-write step. The underlying VMO might also support dirty tracking,
        // which requires write permission faults in order to track pages as dirty when written.
        assert!(!new_arch_mmu_flags.write);
        // If not removing all permissions do the protect, otherwise skip straight to unmapping the
        // entire region.
        if new_arch_mmu_flags.has_access() {
            // SAFETY: The permissions of `[base, base + size)` may be changed to
            // `new_arch_mmu_flags`.
            let status = unsafe {
                aspace.arch_aspace().protect(
                    base,
                    size / kernel_page::SIZE,
                    new_arch_mmu_flags,
                    if aspace.can_enlarge_arch_unmap() {
                        ARCH_UNMAP_OPTION_ENLARGE
                    } else {
                        ARCH_UNMAP_OPTION_NONE
                    },
                )
            };
            // If the unmap failed and we are allowed to unmap extra portions of the aspace then
            // fall through and unmap, otherwise return with whatever the status is.
            if status.is_ok() {
                return status;
            }
            hint::cold_path();
            if !aspace.can_enlarge_arch_unmap() {
                return status;
            }
        }

        // SAFETY: `[base, base + size)` is part of a mapping in `aspace` and lies within `aspace`,
        // nothing relies on it, or on the rest of any large page it partly covers, staying
        // mapped, and no Rust reference into that memory is live.
        unsafe {
            aspace.arch_aspace().unmap(base, size / kernel_page::SIZE, aspace.enlarge_arch_unmap())
        }
    }

    /// Copies protection ranges for the given sub-range into the returned first flags and
    /// protection ranges. The sub-range `[base, base + size)` must be within
    /// `[self.base(), self.base() + self.size())`. Assumes `size != 0` and this mapping is alive.
    ///
    /// # Panics
    ///
    /// Panics if `self` is not alive.
    #[inline(never)]
    fn copy_protection_ranges_locked(
        &self,
        token: &LockToken<'_, VmAspaceLockClass>,
        base: usize,
        size: usize,
    ) -> Result<(ArchMmuFlags, ProtectionRanges), Status> {
        debug_assert!(size != 0 && self.is_in_range(VAddr(base), size));
        assert!(self.is_alive_locked(token));
        if self.rest_protection_ranges_locked(token).is_empty() {
            // A single range covers the whole request.
            return Ok((self.first_region_arch_mmu_flags_locked(token), ProtectionRanges::new()));
        }
        /// Outlined slow path for non-empty `rest_protection_ranges`.
        // Its tree and cursors would otherwise give the empty-tree path above a larger stack
        // frame.
        #[cold]
        #[inline(never)]
        fn copy_protection_ranges_slow(
            this: &VmMapping,
            token: &LockToken<'_, VmAspaceLockClass>,
            base: usize,
            size: usize,
        ) -> Result<(ArchMmuFlags, ProtectionRanges), Status> {
            let src = this.rest_protection_ranges_locked(token);
            // The last transition at or before `base` gives the flags at `base`.
            let mut it = src.find_le(base);
            let first_flags = match it.get() {
                Some((_, &flags)) => flags,
                None => this.first_region_arch_mmu_flags_locked(token),
            };
            // The last address of the range, which fits in a `usize` for a range at the top of the
            // address space, unlike `base + size`.
            let last = base.wrapping_add(size.wrapping_sub(1));
            let mut ranges = ProtectionRanges::new();
            // Transitions arrive in ascending address order, so each one is inserted after the
            // previous.
            let mut dst = ranges.last_mut();
            it.move_next();
            while let Some((key, &flags)) = it.get() {
                if key > last {
                    break;
                }
                dst.insert_range_hint(key, flags)?;
                it.move_next();
            }
            Ok((first_flags, ranges))
        }
        copy_protection_ranges_slow(self, token, base, size)
    }

    /// Merges a copy of the protection ranges of `right` into this mapping.
    /// Assumes `right` is immediately to the right of this mapping.
    ///
    /// # Safety
    ///
    /// `right` is not `self`.
    unsafe fn merge_protection_ranges_locked(
        &self,
        aspace_token: &mut LockToken<'_, VmAspaceLockClass>,
        object_token: &mut LockToken<'_, VmObjectLockClass>,
        right: &VmMapping,
    ) -> Result<(), Status> {
        debug_assert!(right.base().0 == self.base().0 + self.size());
        let first_flags = self.first_region_arch_mmu_flags_locked(aspace_token);
        let right_first_flags = right.first_region_arch_mmu_flags_locked(aspace_token);
        // SAFETY: `right` is not `self`.
        let (rest_protection_ranges, right_rest_protection_ranges) = unsafe {
            self.rest_protection_ranges_pair_mut_locked(right, aspace_token, object_token)
        };
        if rest_protection_ranges.is_empty()
            && right_rest_protection_ranges.is_empty()
            && first_flags == right_first_flags
        {
            return Ok(());
        }
        /// Outlined slow path for trees that have transitions or flags that differ.
        // Its cursors would otherwise give the empty-tree path above a larger stack frame.
        #[cold]
        #[inline(never)]
        fn merge_protection_ranges_slow(
            rest_protection_ranges: &mut ProtectionRanges,
            right_rest_protection_ranges: &ProtectionRanges,
            first_flags: ArchMmuFlags,
            right_first_flags: ArchMmuFlags,
            right_base: usize,
        ) -> Result<(), Status> {
            // Lookup the flags for the end of the range.
            let mut it = rest_protection_ranges.last_mut();
            let last_flags = match it.get() {
                Some((_, &flags)) => flags,
                None => first_flags,
            };
            if last_flags != right_first_flags {
                it.insert_range_hint(right_base, right_first_flags)?;
            }
            let mut right_it = right_rest_protection_ranges.first();
            while let Some((key, &value)) = right_it.get() {
                it.insert_range_hint(key, value)?;
                right_it.move_next();
            }
            Ok(())
        }
        merge_protection_ranges_slow(
            rest_protection_ranges,
            right_rest_protection_ranges,
            first_flags,
            right_first_flags,
            right.base().0,
        )
    }

    /// Removes any protection range transitions within the range `[base, last]`. `last` is
    /// inclusive, as the exclusive end of a range at the top of the address space does not fit in
    /// a `usize`.
    fn clear_protection_range_transitions_locked(
        &self,
        aspace_token: &mut LockToken<'_, VmAspaceLockClass>,
        object_token: &mut LockToken<'_, VmObjectLockClass>,
        base: usize,
        last: usize,
    ) {
        let rest_protection_ranges =
            self.rest_protection_ranges_mut_locked(aspace_token, object_token);
        if rest_protection_ranges.is_empty() {
            return;
        }
        /// Outlined slow path for non-empty `rest_protection_ranges`.
        // Its cursor would otherwise give the empty-tree path above a larger stack frame.
        #[cold]
        #[inline(never)]
        fn clear_protection_range_transitions_slow(
            rest_protection_ranges: &mut ProtectionRanges,
            base: usize,
            last: usize,
        ) {
            let mut it = rest_protection_ranges.lower_bound_mut(base);
            while it.get().is_some_and(|(key, _)| key <= last) {
                it.erase_range();
            }
        }
        clear_protection_range_transitions_slow(rest_protection_ranges, base, last);
    }

    /// Removes all protection range transitions at or below `split_addr`, returning the flags
    /// that are active at `split_addr`.
    fn remove_after_split_locked(
        &self,
        aspace_token: &mut LockToken<'_, VmAspaceLockClass>,
        object_token: &mut LockToken<'_, VmObjectLockClass>,
        split_addr: usize,
    ) -> ArchMmuFlags {
        let mut flags = self.first_region_arch_mmu_flags_locked(aspace_token);
        let rest_protection_ranges =
            self.rest_protection_ranges_mut_locked(aspace_token, object_token);
        if rest_protection_ranges.is_empty() {
            return flags;
        }
        hint::cold_path();
        let mut it = rest_protection_ranges.first_mut();
        while let Some((key, &value)) = it.get() {
            if key > split_addr {
                break;
            }
            flags = value;
            it.erase_range();
        }
        flags
    }

    /// Change access permissions for this mapping.  It is an error to specify a
    /// caching mode in the flags.  This will persist the caching mode the
    /// mapping was created with.
    ///
    /// # Safety
    ///
    /// `self` is `Alive`. `size` is not zero, `base` and `size` are page aligned,
    /// `[base, base + size)` is within this mapping and may have its permissions changed, and
    /// `new_arch_mmu_flags` has the `Cached` policy and is valid for this mapping. Nothing may
    /// access that range, or the rest of any large page it partly covers, in a way that relies on
    /// it staying mapped, and no Rust reference into that memory may be live.
    pub(super) unsafe fn protect_locked(
        &self,
        aspace_token: &mut LockToken<'_, VmAspaceLockClass>,
        base: usize,
        size: usize,
        new_arch_mmu_flags: ArchMmuFlags,
    ) -> Result<(), Status> {
        // Assert a few things that should already have been checked by the caller.
        debug_assert!(size != 0 && kernel_page::is_aligned(base) && kernel_page::is_aligned(size));
        debug_assert!(new_arch_mmu_flags.cache == CachePolicy::Cached);
        debug_assert!(self.is_valid_mapping_flags(new_arch_mmu_flags));

        // SAFETY: This function's `# Safety` requires `self` to be `Alive`.
        let object = RefPtr::as_ptr(unsafe { self.live_object_locked_unchecked(aspace_token) });
        // SAFETY: `object` comes from a `RefPtr`, so it is non-null, aligned and points to a live
        // `VmObject`. `self` holds that reference, which is only dropped with the aspace lock held,
        // and `aspace_token` holds the aspace lock until this function returns.
        let object = unsafe { object.as_ref_unchecked() };
        // grab the lock for the vmo
        ksync::lock!(let mut guard = object.lock_ref().lock());
        let object_token = guard.as_mut().token_mut();

        // Persist our current caching mode. Every protect region will have the same caching mode so
        // we can acquire this from any region.
        let first_flags = self.first_region_arch_mmu_flags_locked(aspace_token);
        let new_arch_mmu_flags = ArchMmuFlags { cache: first_flags.cache, ..new_arch_mmu_flags };

        // This will get called by `enumerate_protection_ranges_locked` below for every existing
        // unique protection range that gets changed and allows us to fine tune the protect action
        // based on the previous flags.
        let protect_callback = move |base: usize, size: usize, old_arch_mmu_flags: ArchMmuFlags| {
            // Perform an early return if the new and old flags are the same, as there's nothing to
            // be done.
            if new_arch_mmu_flags == old_arch_mmu_flags {
                return Err(Status::NEXT);
            }

            let mut flags = new_arch_mmu_flags;
            // Check if the new flags have the write permission. This is problematic as we cannot
            // just change any existing hardware mappings to have the write permission, as any
            // individual mapping may be the result of a read fault and still need to have a
            // copy-on-write step performed. This could also map a dirty tracked VMO which requires
            // write permission faults to track pages as dirty when written.
            if new_arch_mmu_flags.write {
                // Whatever happens, we're not going to be protecting the arch aspace to have write
                // mappings, so this has to be a user aspace so that we can lazily take write faults
                // in the future.
                assert!(self.aspace().is_user() || self.aspace().is_guest_physical());
                flags.write = false;
                VM_MAPPINGS_PROTECT_NO_WRITE.add(1);
                // If the new flags without write permission are the same as the old flags, then
                // skip the protect step since it will be a no-op.
                if flags == old_arch_mmu_flags {
                    return Err(Status::NEXT);
                }
            }

            // SAFETY: `base` and `size` are page aligned, and `[base, base + size)` is part of a
            // mapping in `self.aspace()` whose permissions may be changed to `flags`. Nothing
            // relies on that range, or on the rest of any large page it partly covers, staying
            // mapped, and no Rust reference into that memory is live.
            let status = unsafe { Self::protect_or_unmap(self.aspace(), base, size, flags) };
            // If the protect failed then we do not have sufficient information left to rollback in
            // order to return an error, nor can we claim success, so require the protect to have
            // succeeded to continue.
            assert!(status.is_ok());
            Err(Status::NEXT)
        };

        // To handle the protection change, we need to ensure that the start and end of the
        // requested range are represented as boundary nodes in the protection ranges B-tree if
        // they are not already. This ensures that any change in protections for the sub-range does
        // not unintentionally leak into adjacent sub-ranges.

        // Efficiently calculate the flags before, at, and after the requested range using
        // minimal BTree searches.
        let rest_protection_ranges =
            self.rest_protection_ranges_mut_locked(aspace_token, object_token);

        // Whether the range reaches the end of the mapping. Unlike `base + size` and
        // `self.base().0 + self.size()`, which overflow for a mapping at the top of the address
        // space, this cannot overflow.
        let is_end = self.size().wrapping_sub(base.wrapping_sub(self.base().0)) == size;

        /// Outlined slow path for non-empty `rest_protection_ranges`. Returns the flags before
        /// `base`, whether a transition exists at `base`, the flags at `base + size`, and whether a
        /// transition exists there, as `(flags_before, base_exists, flags_end, end_exists)`.
        // Its cursors would otherwise give `protect_locked` a larger stack frame.
        #[cold]
        #[inline(never)]
        fn find_protection_ranges_around_slow(
            rest_protection_ranges: &ProtectionRanges,
            first_flags: ArchMmuFlags,
            base: usize,
            size: usize,
            is_end: bool,
        ) -> (ArchMmuFlags, bool, ArchMmuFlags, bool) {
            let it_base = rest_protection_ranges.find_le(base);
            let (flags_before, base_exists) = match it_base.get() {
                Some((addr, _flags)) if addr == base => {
                    (it_base.peek_prev().map_or(first_flags, |(_addr, &f)| f), true)
                }
                Some((_addr, &flags)) => (flags, false),
                None => (first_flags, false),
            };

            // No transition is at the end of the mapping, and the flags after it are not used.
            let (flags_end, end_exists) = if is_end {
                (first_flags, false)
            } else {
                let it_end = rest_protection_ranges.find_le(base + size);
                match it_end.get() {
                    Some((addr, &flags)) => (flags, addr == base + size),
                    None => (first_flags, false),
                }
            };
            (flags_before, base_exists, flags_end, end_exists)
        }
        let (flags_before, base_exists, flags_end, end_exists) =
            if rest_protection_ranges.is_empty() {
                (first_flags, false, first_flags, false)
            } else {
                find_protection_ranges_around_slow(
                    rest_protection_ranges,
                    first_flags,
                    base,
                    size,
                    is_end,
                )
            };

        // We only need a boundary node at `base` if it's not the start of the mapping and the
        // preceding flags are different from the new ones.
        let need_base = base > self.base().0 && flags_before != new_arch_mmu_flags;
        let insert_base = need_base && !base_exists;

        // Similarly, we need a boundary node at `base + size` if it's not the end of the mapping
        // and the new flags for the range are different from the existing flags that follow it.
        let need_end = !is_end && new_arch_mmu_flags != flags_end;
        let insert_end = need_end && !end_exists;

        // Perform any required insertions first. By inserting the *old* flags initially, we make
        // the insertion a structural change only (a no-op for effective permissions). This allows
        // us to handle OOM errors before we begin any non-reversible mutations. If there is no
        // transition at `base`, the old flags there are `flags_before`.
        if insert_base && insert_end {
            // Insert both near each other, so the second insert starts at the first.
            let mut cursor = rest_protection_ranges.lower_bound_mut(base);
            cursor.insert_range_hint(base, flags_before)?;
            if let Err(status) = cursor.insert_range_hint(base + size, flags_end) {
                hint::cold_path();
                // `cursor` is unchanged by the failed insert, so it is still at `base`.
                cursor.erase_range();
                return Err(status);
            }
        } else if insert_base {
            rest_protection_ranges.insert_range(base, flags_before)?;
        } else if insert_end {
            rest_protection_ranges.insert_range(base + size, flags_end)?;
        }

        // Now that all structural nodes are guaranteed to exist, we can safely perform the
        // architectural protection changes. Calling this after successful insertions ensures
        // that we don't have to rollback MMU changes if an allocation fails.
        let _ = self.enumerate_protection_ranges_locked(aspace_token, base, size, protect_callback);

        // Update the protection flags for the start of the range.
        if base == self.base().0 {
            self.set_first_region_arch_mmu_flags_locked(
                aspace_token,
                object_token,
                new_arch_mmu_flags,
            );
        } else if need_base {
            let rest_protection_ranges =
                self.rest_protection_ranges_mut_locked(aspace_token, object_token);
            rest_protection_ranges.replace_range(base, new_arch_mmu_flags);
        } else if base_exists {
            let rest_protection_ranges =
                self.rest_protection_ranges_mut_locked(aspace_token, object_token);
            // If the boundary node is no longer needed (e.g., flags now match), remove it.
            rest_protection_ranges.remove_range(base);
        }

        // If a boundary node at `base + size` is not needed, remove it to keep the tree minimal.
        if !need_end && end_exists {
            let rest_protection_ranges =
                self.rest_protection_ranges_mut_locked(aspace_token, object_token);
            rest_protection_ranges.remove_range(base + size);
        }

        // Finally, erase any internal boundary nodes that were entirely within the protected
        // range, as the entire range `[base, base + size)` now has uniform protections.
        self.clear_protection_range_transitions_locked(
            aspace_token,
            object_token,
            base.wrapping_add(1),
            base.wrapping_add(size.wrapping_sub(1)),
        );

        Ok(())
    }

    #[expect(clippy::too_many_arguments)]
    pub(super) fn create(
        parent: &VmAddressRegion,
        private_clone: bool,
        base: usize,
        size: usize,
        vmar_flags: u32,
        vmo: RefPtr<VmObject>,
        vmo_offset: u64,
        arch_mmu_flags: ArchMmuFlags,
        mergeable: Mergeable,
    ) -> Option<RefPtr<VmMapping>> {
        Self::create_with_ranges(
            parent,
            private_clone,
            base,
            size,
            vmar_flags,
            vmo,
            vmo_offset,
            arch_mmu_flags,
            ProtectionRanges::new,
            mergeable,
        )
    }

    #[expect(clippy::too_many_arguments)]
    fn create_with_ranges(
        parent: &VmAddressRegion,
        private_clone: bool,
        base: usize,
        size: usize,
        vmar_flags: u32,
        vmo: RefPtr<VmObject>,
        vmo_offset: u64,
        first_mmu_flags: ArchMmuFlags,
        ranges: impl FnOnce() -> ProtectionRanges,
        mergeable: Mergeable,
    ) -> Option<RefPtr<VmMapping>> {
        let init = Self::new_with_ranges(
            parent,
            private_clone,
            base,
            size,
            vmar_flags,
            vmo,
            vmo_offset,
            first_mmu_flags,
            ranges,
            mergeable,
        );
        let mapping = RefPtr::pin_init(init).ok()?;
        mapping.trace_new(vmo_offset);
        Some(mapping)
    }

    /// Unmap a subset of the region of memory in the containing address space,
    /// returning it to the parent region to allocate. If a subrange of the mapping is
    /// specified, the mapping may be split.
    ///
    /// If `at` is `Some` and this returns `Ok`, `*at` is then the cursor at the successor of `this`
    /// in the region list of its parent.
    ///
    /// # Safety
    ///
    /// `size` is not zero, `base` and `size` are page aligned, `[base, base + size)` is a strict
    /// subrange of `[this.base(), this.base() + this.size())`, and nothing may access that range,
    /// or the rest of any large page it partly covers, in a way that relies on it staying mapped,
    /// and no Rust reference into that memory may be live. `at` is `None`, or `base + size` is the
    /// end of `this` and `at` points at `this` in the region list of its parent, and the cursor is
    /// exclusive and does not alias any other cursor or reference into the region list of the
    /// parent for the duration of the call. After this call, `*at` is used only if this returns
    /// `Ok`.
    pub(super) unsafe fn unmap_locked(
        this: &RefPtr<Self>,
        region_token: &mut LockToken<'_, VmAspaceRegionLockClass>,
        aspace_token: &mut LockToken<'_, VmAspaceLockClass>,
        base: usize,
        size: usize,
        at: Option<&mut RegionCursorMut<'_>>,
    ) -> Result<(), Status> {
        // `this` keeps us alive in case we drop the last reference when removing from our parent.
        this.canary.assert();
        debug_assert!(size != 0 && kernel_page::is_aligned(size) && kernel_page::is_aligned(base));
        debug_assert!(base >= this.base().0 && base - this.base().0 < this.size());
        debug_assert!(this.size() - (base - this.base().0) >= size);
        debug_assert!(this.parent_locked(aspace_token).is_some());
        // The asserts above give `base - this.base() < this.size()`, so this cannot underflow, and
        // unlike `base + size` it cannot overflow for a mapping at the top of the address space.
        debug_assert!(at.is_none() || this.size() - (base - this.base().0) == size);

        if this.state_locked(aspace_token) != LifeCycleState::Alive {
            hint::cold_path();
            return Err(Status::BAD_STATE);
        }

        // SAFETY: An `Alive` mapping has a parent, which is a live `VmAddressRegion`.
        let parent = unsafe { this.parent_locked(aspace_token).unwrap_unchecked().as_ref() };
        debug_assert!(parent.lock_is_held());
        debug_assert!(parent.region_lock_is_held());

        // Should never be unmapping everything, otherwise should destroy.
        debug_assert!(base != this.base().0 || size != this.size());

        ltracef!("{:p}\n", &**this);

        // First create any new mapping. One or two might be required depending on whether unmapping
        // from an end or the middle.
        let mut left = None;
        let mut right = None;
        // The protection ranges for `right` when there is a `left`, swapped into it below.
        let mut right_ranges = ProtectionRanges::new();
        if this.base().0 != base {
            // Insert empty protection ranges for now as we will transform the existing
            // protection ranges tree into the target.
            // SAFETY: `this` is `Alive` (checked above).
            let vmo = unsafe { this.live_object_locked_unchecked(aspace_token) }.clone();
            let Some(mapping) = Self::create(
                parent,
                this.private_clone,
                this.base().0,
                base - this.base().0,
                this.flags(),
                vmo,
                this.object_offset(),
                ArchMmuFlags::default(),
                Mergeable::Yes,
            ) else {
                hint::cold_path();
                return Err(Status::NO_MEMORY);
            };
            left = Some(mapping);
        }
        // The end of `[base, base + size)` within `this`. Unlike `base + size` and
        // `this.base().0 + this.size()`, this cannot overflow for a mapping at the top of the
        // address space, as the asserts above bound it by `this.size()`.
        let offset = (base - this.base().0) + size;
        if offset != this.size() {
            // If we also have a left mapping then we need to build a copy of the subset of the
            // protection ranges for this right mapping. We do this first here as this might need to
            // allocate and can fail. `base + size` is below the end of `this` here, so it does not
            // overflow either.
            let (right_first_mmu_flags, right_prot_ranges) = if left.is_some() {
                this.copy_protection_ranges_locked(aspace_token, base + size, this.size() - offset)?
            } else {
                (ArchMmuFlags::default(), ProtectionRanges::new())
            };
            right_ranges = right_prot_ranges;
            // SAFETY: `this` is `Alive` (checked above).
            let vmo = unsafe { this.live_object_locked_unchecked(aspace_token) }.clone();
            right = Self::create(
                parent,
                this.private_clone,
                this.base().0 + offset,
                this.size() - offset,
                this.flags(),
                vmo,
                this.object_offset() + offset as u64,
                right_first_mmu_flags,
                Mergeable::Yes,
            );
            if right.is_none() {
                hint::cold_path();
                return Err(Status::NO_MEMORY);
            }
        }

        // Grab the lock for the vmo. This is acquired here so that it is held continuously over
        // both the architectural unmap and removing the current mapping from the VMO.
        // SAFETY: `this` is `Alive` (checked above).
        let object = RefPtr::as_ptr(unsafe { this.live_object_locked_unchecked(aspace_token) });
        // SAFETY: `object` comes from a `RefPtr`, so it is non-null, aligned and points to a live
        // `VmObject`. It is kept alive while `guard` is live by `this` (until
        // `destroy_locked_object`) and by the cloned `RefPtr<VmObject>` in `left` or `right`. At
        // least one of them is `Some`, as `# Safety` requires `[base, base + size)` to be a strict
        // subrange of `this`, and both are declared before `guard`, so they are dropped after it.
        let object = unsafe { object.as_ref_unchecked() };
        ksync::lock!(let mut guard = object.lock_ref().lock());
        let object_token = guard.as_mut().token_mut();

        // With the object allocations done the last action that could fail is insertion into the
        // subregions list and object mapping list. Notionally we want to remove the old mapping,
        // then install our new mapping(s), but if our installation fails then we cannot necessarily
        // rollback and install the old mapping. To work around this we instead first install any
        // right mapping, which could fail and then if there is a left mapping replace the current
        // mapping, which cannot fail. This approach has the result of temporarily causing the
        // subregions list to have an overlapping entry and for the parent to have unactivated
        // mappings, however we hold both the main and subregion lock over the entire operation,
        // and so this is never visible. Similarly we hold the object lock over the entire
        // manipulation of mappings, and so the mappings being added before being in the alive
        // state is never visible.
        if let Some(right) = &right {
            // SAFETY: `right` is kept alive by its `RefPtr` for the duration of the call, and no
            // child of `parent` has the same base as `right`.
            unsafe {
                parent.insert_region(region_token, aspace_token, right.as_region_or_mapping())?
            };
            // SAFETY: `object_token` witnesses `object`'s own object lock. `right` is pinned, as
            // every `VmMapping` is, was just created, so it is not yet in `object`'s mapping
            // list, and will be unlinked via `remove_mapping_locked` on rollback below or upon
            // destruction.
            if let Err(status) = unsafe { object.add_mapping_locked(object_token, right) } {
                hint::cold_path();
                // SAFETY: `right` is a child of `parent` and is kept alive by another reference.
                unsafe { parent.remove_region(region_token, aspace_token, right) };
                return Err(status);
            }
        }
        if let Some(left) = &left {
            // SAFETY: `object_token` witnesses `object`'s own object lock. `left` is pinned, as
            // every `VmMapping` is, was just created, so it is not yet in `object`'s mapping
            // list, transitions to `Alive` below and will be unlinked via `remove_mapping_locked`
            // before being destroyed.
            if let Err(status) = unsafe { object.add_mapping_locked(object_token, left) } {
                hint::cold_path();
                if let Some(right) = &right {
                    // SAFETY: `object_token` witnesses `object`'s own object lock.
                    unsafe { object.remove_mapping_locked(object_token, right) };
                    // SAFETY: `right` is a child of `parent` and is kept alive by another
                    // reference.
                    unsafe { parent.remove_region(region_token, aspace_token, right) };
                }
                return Err(status);
            }
            // Replace can never fail as it does not need to allocate.
            if let Some(at) = at {
                // SAFETY: With no right mapping nothing above modified the region list of
                // `parent`, so `*at` still points at `this`. `this` is kept alive by another owning
                // reference, `left` is kept alive by its `RefPtr`, and `left` has the same base as
                // `this` and does not overlap with any other child of `parent`.
                unsafe { at.replace(left.as_region_or_mapping()) };
                at.move_next();
            } else {
                // SAFETY: `this` is a child of `parent` and is kept alive by another owning
                // reference, `left` is kept alive by its `RefPtr`, and `left` has the same base as
                // `this` and does not overlap with any other child of `parent`.
                unsafe {
                    parent.replace_region(
                        region_token,
                        aspace_token,
                        this,
                        left.as_region_or_mapping(),
                    )
                };
            }
        } else {
            // SAFETY: `this` is a child of `parent` and is kept alive by another owning reference.
            unsafe { parent.remove_region(region_token, aspace_token, this) };
        }

        // SAFETY: `[base, base + size)` lies within `this.aspace()`, nothing relies on it, or on
        // the rest of any large page it partly covers, staying mapped, and no Rust reference into
        // that memory is live.
        let status = unsafe {
            this.aspace().arch_aspace().unmap(
                base,
                size / kernel_page::SIZE,
                this.aspace().enlarge_arch_unmap(),
            )
        };
        assert!(status.is_ok());

        let old_priority = this.memory_priority_locked(aspace_token);

        // Split the protection ranges from this mapping into the new mapping(s). This has to be
        // done after the mapping construction as this step is destructive and hard to rollback.
        //
        // Need to set memory priorities before we call `destroy_locked_object`. If we have
        // `MemoryPriority::High`, then we need to pass that on to left and right before the object
        // and the aspace suffer any dynamic reclamation.
        if let Some(right) = &right {
            debug_assert!(right.lock_is_held());
            debug_assert!(right.object_lock_is_held(aspace_token));
            // If there was a left mapping we already copied the protection ranges for the right
            // mapping above, and swap them in, for the other case we need to erase the unneeded
            // parts of our protection ranges and move it over.
            if left.is_none() {
                let flags = this.remove_after_split_locked(aspace_token, object_token, base + size);
                right.set_first_region_arch_mmu_flags_locked(aspace_token, object_token, flags);
                // SAFETY: `right` is not `this`.
                let (to, from) = unsafe {
                    right.rest_protection_ranges_pair_mut_locked(this, aspace_token, object_token)
                };
                debug_assert!(to.is_empty());
                mem::swap(to, from);
            } else {
                let to = right.rest_protection_ranges_mut_locked(aspace_token, object_token);
                debug_assert!(to.is_empty());
                mem::swap(to, &mut right_ranges);
            }
            if old_priority != MemoryPriority::Default {
                hint::cold_path();
                // SAFETY: `object_token` is the token of `guard`, which holds the object lock of
                // `object`, the `object` of `right` (a clone of the `RefPtr` to it). `guard`
                // acquired that lock in this function, so this thread did not hold it before (the
                // lock is not recursive) and no caller frame holds a reference or cursor into the
                // page list. Between there and the call this function only passes `object_token`
                // to mapping list and protection range operations, whose results
                // (`Result<(), Status>`, `ArchMmuFlags`,
                // `(&mut ProtectionRanges, &mut ProtectionRanges)`) hold no page list reference,
                // and holds no reference or cursor into a page list itself.
                unsafe {
                    right.set_memory_priority_locked_object(
                        aspace_token,
                        object_token,
                        old_priority,
                    );
                }
            }
        }
        if let Some(left) = &left {
            debug_assert!(left.lock_is_held());
            debug_assert!(left.object_lock_is_held(aspace_token));
            // Erase the top part of the protection ranges and then move it to the left mapping.
            this.clear_protection_range_transitions_locked(
                aspace_token,
                object_token,
                base,
                this.base().0 + (this.size() - 1),
            );
            left.set_first_region_arch_mmu_flags_locked(
                aspace_token,
                object_token,
                this.first_region_arch_mmu_flags_locked(aspace_token),
            );
            // SAFETY: `left` is not `this`.
            let (to, from) = unsafe {
                left.rest_protection_ranges_pair_mut_locked(this, aspace_token, object_token)
            };
            debug_assert!(to.is_empty());
            mem::swap(to, from);
            if old_priority != MemoryPriority::Default {
                hint::cold_path();
                // SAFETY: As for `right` above, with `left`, whose `object` is also `object`.
                unsafe {
                    left.set_memory_priority_locked_object(
                        aspace_token,
                        object_token,
                        old_priority,
                    );
                }
            }
        }

        // Now finish destroying this mapping. We already updated the subregion list in the
        // parent.
        // SAFETY: `this` is `Alive` and no longer in the subregions of its parent, and
        // `object_token` is for the object lock of its `object`. `guard` acquired that lock in
        // this function, so this thread did not hold it before (the lock is not recursive) and no
        // caller frame holds a reference or cursor into the page list. Between there and the call
        // this function only passes `object_token` to mapping list and protection range
        // operations and to `set_memory_priority_locked_object`, whose results
        // (`Result<(), Status>`, `ArchMmuFlags`, `(&mut ProtectionRanges, &mut ProtectionRanges)`,
        // `()`) hold no page list reference, and holds no reference or cursor into a page list
        // itself.
        let status = unsafe {
            Self::destroy_locked_object(
                this,
                region_token,
                aspace_token,
                object_token,
                DestroyUnmap::No,
                DestroyRemoveFromParent::No,
            )
        };
        assert!(status.is_ok());

        // Install the new mappings.
        let mut finish_mapping = |mapping: &Option<RefPtr<VmMapping>>| {
            if let Some(mapping) = mapping {
                debug_assert!(mapping.lock_is_held());
                debug_assert!(mapping.object_lock_is_held(aspace_token));
                debug_assert!(mapping.region_lock_is_held());
                // We already updated the parent region list and object mapping list.
                // SAFETY: `mapping` is in `LifeCycleState::NotReady` and in the subregions of its
                // parent, which is a live `VmAddressRegion`, and `object_token` witnesses
                // exclusive ownership of `mapping`'s backing VMO's own object lock.
                unsafe {
                    mapping.activate_no_insert_locked(region_token, aspace_token, object_token)
                };
            }
        };
        finish_mapping(&left);
        finish_mapping(&right);
        Ok(())
    }

    /// Returns whether `self` and `right`, two children of the same parent, can be merged into
    /// one mapping by `try_merge_right_neighbor_locked`.
    ///
    /// # Safety-usable invariant
    ///
    /// If this returns true, then at the time of the call: `self` and `right` have the same
    /// `object`; `right` starts at `self.base() + self.size()`, lies strictly to the right of
    /// `self` in the aspace, and starts at `self.object_offset() + self.size()` in the object; they
    /// have equal flags and the same cache policy in their first protection region; both are
    /// `Alive`; and neither is `Mergeable::No`.
    #[inline]
    fn can_merge_right_locked(
        &self,
        right: &VmMapping,
        token: &LockToken<'_, VmAspaceLockClass>,
    ) -> bool {
        // The caller should not be attempting to merge if these mappings are not actually from
        // the same vmar parent. Doing so indicates something structurally wrong with the
        // hierarchy.
        debug_assert!(self.parent_locked(token) == right.parent_locked(token));

        // Should not be able to have the same parent yet have gotten a different memory priority.
        debug_assert!(self.memory_priority_locked(token) == right.memory_priority_locked(token));

        // These tests are intended to be ordered such that we fail as fast as possible. As such
        // testing for mergeability, which we commonly expect to succeed and not fail, is done last.

        // Need to refer to the same object.
        let object = self.object_addr_locked(token);
        if object != right.object_addr_locked(token) {
            return false;
        }
        debug_assert!(object.is_null() || self.private_clone == right.private_clone);
        // Aspace and VMO ranges need to be contiguous. Validate that the right candidate is
        // actually to the right in addition to checking that base+size lines up for single
        // scenario where `base() + size()` can overflow and becomes zero.
        if self.base().0.wrapping_add(self.size()) != right.base().0
            || right.base().0 <= self.base().0
        {
            return false;
        }
        if self.object_offset().checked_add(self.size() as u64) != Some(right.object_offset()) {
            return false;
        }
        // All flags need to be consistent.
        if self.flags() != right.flags() {
            return false;
        }
        // Although we can combine the rest protection ranges of the two mappings, we require
        // that they be of the same cacheability, as this is an assumption that mapping has a single
        // cacheability type. Since all protection regions have the same cacheability we can check
        // any arbitrary one in each of the mappings. Note that this check is technically
        // redundant, since a VMO can only have one kind of cacheability and we already know this
        // is the same VMO, but some extra paranoia here does not hurt.
        if self.first_region_arch_mmu_flags_locked(token).cache
            != right.first_region_arch_mmu_flags_locked(token).cache
        {
            hint::cold_path();
            return false;
        }

        // Only merge live mappings.
        if self.state_locked(token) != LifeCycleState::Alive
            || right.state_locked(token) != LifeCycleState::Alive
        {
            hint::cold_path();
            return false;
        }
        // Both need to be mergeable.
        self.mergeable_locked(token) != Mergeable::No
            && right.mergeable_locked(token) != Mergeable::No
    }

    /// Attempts to merge `this` and `right_candidate` into a new mapping. The caller holds both
    /// as `RefPtr`s, so removing them from the parent vmar does not drop the last reference and
    /// run a `VmMapping` destructor. Returns the newly created and installed mapping, or `None`
    /// if an allocation fails.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `this` and `right_candidate` are children of the same parent
    /// and that `this.can_merge_right_locked(right_candidate, aspace_token)` is true when this
    /// function is called. This function relies on the safety-usable invariant of
    /// `can_merge_right_locked` (same `object`, both mappings `Alive`, and `right_candidate`
    /// directly to the right of `this`) and only re-checks it with `debug_assert!`.
    ///
    /// # Safety-usable invariant
    ///
    /// If the `# Safety` requirements hold, this changes nothing `can_merge_right_locked` reads of
    /// any mapping other than `this` and `right_candidate`, and for any other child `left` of the
    /// parent of `this` for which `left.can_merge_right_locked(this, aspace_token)` is true at the
    /// call, `left.can_merge_right_locked(target, aspace_token)` is true on return, where `target`
    /// is the returned mapping, or `this` if `None` is returned:
    /// - On `None`, `this` is unchanged in everything `can_merge_right_locked` reads.
    /// - The returned mapping is an `Alive`, `Mergeable::Yes` child of the parent of `this` with
    ///   the `object`, `base()`, `object_offset()`, flags, memory priority and first-region cache
    ///   policy that `this` had. Activating it sets that cache policy to the mapping cache policy
    ///   of `object`, which `this`, an `Alive` mapping of `object`, already has.
    unsafe fn try_merge_right_neighbor_locked(
        this: &RefPtr<Self>,
        right_candidate: &RefPtr<Self>,
        region_token: &mut LockToken<'_, VmAspaceRegionLockClass>,
        aspace_token: &mut LockToken<'_, VmAspaceLockClass>,
    ) -> Option<RefPtr<VmMapping>> {
        // The caller's `RefPtr` keeps us alive in case we drop the last one when erasing from our
        // parent.
        debug_assert!(right_candidate.lock_is_held());
        debug_assert!(right_candidate.region_lock_is_held());

        debug_assert!(this.can_merge_right_locked(right_candidate, aspace_token));

        // SAFETY: `this` is a child of its parent, which is a live `VmAddressRegion`.
        let parent = unsafe { this.parent_locked(aspace_token).unwrap_unchecked().as_ref() };
        // SAFETY: `this` is `Alive` by the safety-usable invariant of `can_merge_right_locked`,
        // which this function's `# Safety` requires to hold.
        let vmo = unsafe { this.live_object_locked_unchecked(aspace_token) }.clone();
        let object = RefPtr::as_ptr(&vmo);
        let Some(new_mapping) = Self::create(
            parent,
            this.private_clone,
            this.base().0,
            this.size() + right_candidate.size(),
            this.flags(),
            vmo,
            this.object_offset(),
            ArchMmuFlags::default(),
            Mergeable::Yes,
        ) else {
            hint::cold_path();
            return None;
        };
        debug_assert!(new_mapping.lock_is_held());

        let old_priority = this.memory_priority_locked(aspace_token);
        let merged = {
            // SAFETY: `object` points to a live `VmObject` that is kept alive across both
            // `destroy_locked_object` calls by the cloned `RefPtr<VmObject>` in `new_mapping`.
            let object = unsafe { object.as_ref_unchecked() };
            // Although it was safe to read `size()` without holding the object lock, we need to
            // acquire it to perform changes.
            ksync::lock!(let mut guard = object.lock_ref().lock());
            let object_token = guard.as_mut().token_mut();

            // Every exit of the locked section leaves through the end of this block.
            'locked: {
                /// Rolls back `add_mapping_locked` of `new_mapping` and a failed
                /// `merge_protection_ranges_locked` of `right` into `this`: removes `new_mapping`
                /// from `object`'s mapping list and every transition the merge inserted from the
                /// protection ranges of `this`.
                ///
                /// # Panics
                ///
                /// Panics if `new_mapping` is not in `object`'s mapping list, if `right` does not
                /// start where `this` ends, or if a transition at or after the end of `this` is
                /// left in its protection ranges. A panic halts the kernel without unwinding, so
                /// nothing runs on the partly rolled back state.
                ///
                /// # Safety
                ///
                /// `object_token` witnesses exclusive ownership of `object`'s own object lock.
                // Only reached when an allocation fails.
                #[cold]
                #[inline(never)]
                unsafe fn rollback_merge_locked(
                    object: &VmObject,
                    object_token: &mut LockToken<'_, VmObjectLockClass>,
                    aspace_token: &mut LockToken<'_, VmAspaceLockClass>,
                    this: &VmMapping,
                    new_mapping: &VmMapping,
                    right: &VmMapping,
                ) {
                    // SAFETY: By `# Safety`, `object_token` witnesses exclusive ownership of
                    // `object`'s own object lock.
                    unsafe { object.remove_mapping_locked(object_token, new_mapping) };
                    // The merge only inserted transitions at or after `right_base`, and every
                    // transition of `this` is below it, so erasing from there to the end of the
                    // tree only undoes the merge if `right` starts where `this` ends. It needs no
                    // end of `right`, which is the top of the address space for a mapping at the
                    // top.
                    let right_base = right.base().0;
                    assert!(this.base().0.checked_add(this.size()) == Some(right_base));
                    let rest_protection_ranges =
                        this.rest_protection_ranges_mut_locked(aspace_token, object_token);
                    let mut it = rest_protection_ranges.lower_bound_mut(right_base);
                    while it.get().is_some() {
                        it.erase_range();
                    }
                    // Every transition of `this` is now inside it again.
                    let rest_protection_ranges = this.rest_protection_ranges_locked(aspace_token);
                    assert!(
                        rest_protection_ranges.last().get().is_none_or(|(k, _)| k < right_base)
                    );
                }

                debug_assert!(new_mapping.object_lock_is_held(aspace_token));
                // SAFETY: `object_token` is the token of `guard`, which holds `object`'s own object
                // lock exclusively. `new_mapping` was just created, so it is not yet in `object`'s
                // mapping list. It is pinned, as every `VmMapping` is, its `object_offset` never
                // changes, and it stays live until `remove_mapping_locked` removes it:
                // `rollback_merge_locked` does so before this function drops it, and once activated
                // it is removed when it is destroyed. A panic in between halts the kernel without
                // dropping it.
                if unsafe { object.add_mapping_locked(object_token, &new_mapping) }.is_err() {
                    hint::cold_path();
                    break 'locked false;
                }

                // Attempt to copy all the protection ranges first as this might fail due to an
                // allocation. If it fails we can still abort with a fairly minor roll-back
                // procedure.
                // SAFETY: By this function's `# Safety` and the safety-usable invariant of
                // `can_merge_right_locked`, `right_candidate` lies strictly to the right of `this`,
                // so it is not `this`.
                if unsafe {
                    this.merge_protection_ranges_locked(aspace_token, object_token, right_candidate)
                }
                .is_err()
                {
                    hint::cold_path();
                    // On failure roll back any protection ranges that might have been inserted.
                    // Erase cannot fail.
                    // SAFETY: `object_token` is the token of `guard`, which holds `object`'s own
                    // object lock exclusively.
                    unsafe {
                        rollback_merge_locked(
                            object,
                            object_token,
                            aspace_token,
                            this,
                            &new_mapping,
                            right_candidate,
                        );
                    }
                    break 'locked false;
                }

                debug_assert!(this.region_lock_is_held());

                new_mapping.set_first_region_arch_mmu_flags_locked(
                    aspace_token,
                    object_token,
                    this.first_region_arch_mmu_flags_locked(aspace_token),
                );
                // SAFETY: `new_mapping` is not `this`.
                let (to, from) = unsafe {
                    new_mapping.rest_protection_ranges_pair_mut_locked(
                        this,
                        aspace_token,
                        object_token,
                    )
                };
                debug_assert!(to.is_empty());
                mem::swap(to, from);

                debug_assert!(right_candidate.region_lock_is_held());
                // First destroy the right hand mapping, and remove it from the parent.
                // SAFETY: `right_candidate` is a child of `parent` and `Alive`, and its `object` is
                // the `object` of `this`, whose object lock `object_token` is for: both by this
                // function's `# Safety` and the safety-usable invariant of
                // `can_merge_right_locked`. `guard` acquired that lock in this block, so this
                // thread did not hold it before (the lock is not recursive) and no caller frame
                // holds a reference or cursor into the page list. Between there and the call this
                // block only passes `object_token` to mapping list and protection range operations,
                // whose results (`Result<(), Status>`, `(&mut ProtectionRanges, &mut
                // ProtectionRanges)`) hold no page list reference, and holds no reference or cursor
                // into a page list itself.
                let status = unsafe {
                    Self::destroy_locked_object(
                        right_candidate,
                        region_token,
                        aspace_token,
                        object_token,
                        DestroyUnmap::No,
                        DestroyRemoveFromParent::Yes,
                    )
                };
                assert!(status.is_ok());
                debug_assert!(parent.lock_is_held());
                debug_assert!(parent.region_lock_is_held());
                // To avoid `activate_locked` from failing we use `replace_region` to swap the left
                // mapping for the new mapping in the subregions list. This temporarily results in
                // the subregions list having overlapping mappings and an unactivated mapping, but
                // as we hold both the main lock and subregion lock over the entire operation this
                // state cannot be observed.
                // SAFETY: `this` is a child of `parent` and is kept alive by another owning
                // reference, `new_mapping` is kept alive by its `RefPtr`, and `new_mapping` has the
                // same base as `this` and does not overlap with any other child of `parent`.
                unsafe {
                    parent.replace_region(
                        region_token,
                        aspace_token,
                        this,
                        new_mapping.as_region_or_mapping(),
                    )
                };
                // SAFETY: `this` is `Alive` and no longer in the subregions of `parent`, and
                // `object_token` is for the object lock of its `object`. As shown above, no caller
                // frame holds a reference or cursor into the page list, and since then this block
                // has only passed `object_token` to that `destroy_locked_object` call, whose result
                // is a `Result<(), Status>`, and it still holds no reference or cursor into a page
                // list itself.
                let status = unsafe {
                    Self::destroy_locked_object(
                        this,
                        region_token,
                        aspace_token,
                        object_token,
                        DestroyUnmap::No,
                        DestroyRemoveFromParent::No,
                    )
                };
                assert!(status.is_ok());
                debug_assert!(new_mapping.region_lock_is_held());
                // SAFETY: `new_mapping` is in `LifeCycleState::NotReady` and in the subregions of
                // its parent, `parent`, which is a live `VmAddressRegion`, and `object_token`
                // witnesses exclusive ownership of `new_mapping`'s backing VMO's own object lock
                // (shared with `this`).
                unsafe {
                    new_mapping.activate_no_insert_locked(region_token, aspace_token, object_token)
                };
                true
            }
        };
        if !merged {
            return None;
        }

        // `new_mapping` starts Default.
        if old_priority != MemoryPriority::Default {
            new_mapping.set_memory_priority_locked(aspace_token, old_priority);
        }

        VM_MAPPINGS_MERGED.add(1);
        Some(new_mapping)
    }

    /// Attempts to merge this mapping with any neighbors. It is the responsibility of the caller to
    /// ensure a `RefPtr` to this is being held, as on return `this` may be in the dead state and
    /// have removed itself from the hierarchy, dropping a `RefPtr`.
    #[inline]
    fn try_merge_neighbors_locked(
        this: &RefPtr<Self>,
        region_token: &mut LockToken<'_, VmAspaceRegionLockClass>,
        aspace_token: &mut LockToken<'_, VmAspaceLockClass>,
    ) {
        this.canary.assert();

        // Check that this mapping is mergeable and is currently in the correct lifecycle state.
        if this.mergeable_locked(aspace_token) == Mergeable::No
            || this.state_locked(aspace_token) != LifeCycleState::Alive
        {
            hint::cold_path();
            return;
        }
        // As a `VmMapping` if we are alive we by definition have a parent.
        debug_assert!(this.parent_locked(aspace_token).is_some());

        // We expect there to be a `RefPtr` to us held beyond the one for the wavl tree ensuring
        // that we cannot trigger our own destructor should we remove ourselves from the hierarchy.
        debug_assert!(this.ref_count().ref_count_debug() > 1);

        // SAFETY: An `Alive` mapping has a parent, which is a live `VmAddressRegion`.
        let parent = unsafe { this.parent_locked(aspace_token).unwrap_unchecked().as_ref() };
        debug_assert!(parent.lock_is_held());
        debug_assert!(parent.region_lock_is_held());

        // Find our two merge candidates.
        let (left, right) = parent.neighbours_of(aspace_token, this);
        let left = left
            .and_then(VmAddressRegionOrMapping::mapping_ref)
            .filter(|l| l.can_merge_right_locked(this, aspace_token))
            .map(RefPtr::from_ref);
        let mut right = right
            .and_then(VmAddressRegionOrMapping::mapping_ref)
            .filter(|r| this.can_merge_right_locked(r, aspace_token))
            .map(RefPtr::from_ref);

        // Attempt to merge with each candidate. Any successful merge will produce a new mapping and
        // invalidate this.
        if let Some(candidate) = right {
            // SAFETY: `this` and `candidate` are both children of `parent`, and
            // `this.can_merge_right_locked(&candidate, ..)` is true.
            right = unsafe {
                Self::try_merge_right_neighbor_locked(this, &candidate, region_token, aspace_token)
            };
        }
        if let Some(left) = left {
            // We either merge the left with our result of the right merge, or if that was not
            // successful with `this`.
            debug_assert!(left.lock_is_held());
            debug_assert!(left.region_lock_is_held());
            let target = right.as_ref().unwrap_or(this);
            // SAFETY: `left` and `target` are both children of `parent`, and
            // `left.can_merge_right_locked(target, ..)` is true. `left` was kept only if
            // `left.can_merge_right_locked(this, ..)` was true, so it lies strictly left of `this`,
            // and the right candidate strictly right of `this`. If no right merge was attempted,
            // `target` is `this` and nothing has changed since. Otherwise it holds by the
            // safety-usable invariant of `try_merge_right_neighbor_locked`.
            unsafe {
                Self::try_merge_right_neighbor_locked(&left, target, region_token, aspace_token)
            };
        }
    }

    #[inline(never)]
    pub(super) fn dump_locked(
        &self,
        token: &LockToken<'_, VmAspaceLockClass>,
        depth: u32,
        verbose: bool,
    ) {
        self.canary.assert();
        for _ in 0..depth {
            kprint::kprint!("  ");
        }
        let object = self.live_object_locked(token);
        let vmo_name = object.get_name();

        kprint::kprint!(
            "map {:p} [{:#x} {:#x}] sz {:#x} state {} mergeable {:s}\n",
            self as *const _,
            self.base().0,
            self.base().0 + (self.size() - 1),
            self.size(),
            self.state_locked(token) as i32,
            if self.mergeable_locked(token) == Mergeable::Yes { "true" } else { "false" }
        );

        let _ = self.enumerate_protection_ranges_locked(
            token,
            self.base().0,
            self.size(),
            |base, len, mmu_flags| {
                for _ in 0..(depth + 1) {
                    kprint::kprint!("  ");
                }
                let _ = writeln!(
                    &mut KernelConsoleWriter,
                    " [{:#x} {:#x}] mmufl {mmu_flags}",
                    base,
                    base + (len - 1)
                );
                Err(Status::NEXT)
            },
        );

        for _ in 0..(depth + 1) {
            kprint::kprint!("  ");
        }
        let counts =
            object.get_attributed_memory_in_range(self.object_offset(), self.size() as u64);
        kprint::kprint!(
            "vmo {:p}/k{} off {:#x} bytes ({}/{}) ref {} '{:cs}'\n",
            RefPtr::as_ptr(object),
            object.user_id(),
            self.object_offset(),
            counts.uncompressed_bytes,
            counts.compressed_bytes,
            self.ref_count().ref_count_debug(),
            vmo_name
        );
        if verbose {
            object.dump(depth + 1, false);
        }
    }

    /// # Safety
    ///
    /// `self` must be in `LifeCycleState::NotReady` with a live parent `VmAddressRegion`, no child
    /// of the parent has the same base as `self`, `self` is not yet in its backing VMO's mapping
    /// list, and `self` is kept alive by another owning reference for the duration of the call.
    pub(super) unsafe fn activate(
        &self,
        region_token: &mut LockToken<'_, VmAspaceRegionLockClass>,
        aspace_token: &mut LockToken<'_, VmAspaceLockClass>,
    ) -> Result<(), Status> {
        // SAFETY: Per `# Safety`, `self` is in `LifeCycleState::NotReady`.
        let object = RefPtr::as_ptr(unsafe { self.live_object_locked_unchecked(aspace_token) });
        // SAFETY: `object` comes from a `RefPtr`, so it is non-null, aligned and points to a live
        // `VmObject`. `self` holds that reference, which is only dropped with the aspace lock held,
        // `aspace_token` holds the aspace lock until this function returns, and `activate_locked`
        // does not drop it.
        let object = unsafe { object.as_ref_unchecked() };
        ksync::lock!(let mut guard = object.lock_ref().lock());
        // SAFETY: `self` is in `LifeCycleState::NotReady` with a live parent, no child of the
        // parent has the same base as `self`, `self` is not yet in its backing VMO's mapping list,
        // `self` is kept alive by another owning reference for the duration of the call, and
        // `guard` holds `self`'s backing VMO's own object lock.
        unsafe {
            self.activate_locked(
                region_token,
                aspace_token,
                guard.as_mut().token_mut(),
                ActivateInsertRegions::Yes,
            )
        }
    }

    /// Fully locked version of `activate` that can additionally control whether the region is
    /// installed into the parent subregion list and vmo mapping list or not. This control exists
    /// to facilitate the fine grained control needed for splitting, merging and replacing of
    /// mappings as when set to `No` this method is defined as never failing.
    ///
    /// # Safety
    ///
    /// `self` must be in `LifeCycleState::NotReady` with a live parent `VmAddressRegion`, and
    /// `object_token` must witness exclusive ownership of `self`'s backing VMO's own object lock.
    /// If `insert_region` is `Yes`, no child of the parent has the same base as `self`, `self` is
    /// not yet in its backing VMO's mapping list, and `self` is kept alive by another owning
    /// reference for the duration of the call. If `insert_region` is `No`, `self` is already in
    /// the subregions of its parent.
    ///
    /// On return, whether `Ok` or `Err`, `self.object` has not been dropped.
    unsafe fn activate_locked(
        &self,
        region_token: &mut LockToken<'_, VmAspaceRegionLockClass>,
        aspace_token: &mut LockToken<'_, VmAspaceLockClass>,
        object_token: &mut LockToken<'_, VmObjectLockClass>,
        insert_region: ActivateInsertRegions,
    ) -> Result<(), Status> {
        debug_assert!(self.state_locked(aspace_token) == LifeCycleState::NotReady);
        let parent_ptr = self.parent_locked(aspace_token);
        debug_assert!(parent_ptr.is_some());

        // SAFETY: `self` has a parent, and `parent_ptr` is valid for reads.
        let parent = unsafe { parent_ptr.unwrap_unchecked().as_ref() };
        debug_assert!(parent.lock_is_held());
        debug_assert!(parent.region_lock_is_held());
        // If inserting into the regions attempt that first before modifying any state, as it can
        // fail.
        if insert_region == ActivateInsertRegions::Yes {
            // SAFETY: `self` is kept alive by another owning reference for the duration of the
            // call, and no child of `parent` has the same base as `self`.
            unsafe {
                parent.insert_region(region_token, aspace_token, self.as_region_or_mapping())?
            };

            // SAFETY: Per `# Safety`, `self` is in `LifeCycleState::NotReady`, and nothing above
            // changes its state.
            let object = unsafe { self.live_object_locked_unchecked(aspace_token) };
            // SAFETY: `object_token` witnesses `object`'s own object lock, and per `# Safety`
            // (`insert_region == Yes`), `self` is not yet in `object`'s mapping list. `self` is
            // pinned, as every `VmMapping` is, transitions to `Alive` below and will be unlinked
            // via `remove_mapping_locked` before being destroyed.
            if let Err(status) = unsafe { object.add_mapping_locked(object_token, self) } {
                hint::cold_path();
                // SAFETY: `self` is a child of `parent` and is kept alive by another owning
                // reference for the duration of the call.
                unsafe { parent.remove_region(region_token, aspace_token, self) };
                return Err(status);
            }
        }

        // SAFETY: `self` is in `LifeCycleState::NotReady` and in the subregions of its live
        // parent, and its `object` is `Some`.
        unsafe { self.set_alive_locked(region_token, aspace_token, object_token) };

        // Now that we have added a mapping to the VMO it's cache policy becomes fixed, and we can
        // read it and augment our `arch_mmu_flags`.
        // SAFETY: `set_alive_locked` above made `self` `LifeCycleState::Alive`.
        let object = unsafe { self.live_object_locked_unchecked(aspace_token) };
        // SAFETY: `object_token` witnesses `object`'s own object lock.
        let cache_policy = unsafe { object.get_mapping_cache_policy_locked(object_token) };
        let arch_mmu_flags = self.first_region_arch_mmu_flags_locked(aspace_token);
        if arch_mmu_flags.cache != cache_policy {
            // Warn in the event that we somehow receive a VMO that has a cache policy set while
            // also holding a cache policy within the arch flags. The only path that should be able
            // to achieve this is if something in the kernel maps into their aspace incorrectly.
            if arch_mmu_flags.cache != CachePolicy::Cached {
                // Only reached if the kernel creates the mapping incorrectly.
                #[cold]
                #[inline(never)]
                fn warn_conflicting_cache_policy(vmo: CachePolicy, mmu: CachePolicy) {
                    tracef!(
                        "warning: mapping has conflicting cache policies: \
                         vmo {:#02x} arch_mmu_flags {:#02x}.\n",
                        vmo.to_zx_cache_policy(),
                        mmu.to_zx_cache_policy()
                    );
                }
                warn_conflicting_cache_policy(cache_policy, arch_mmu_flags.cache);
            }
            // Clear the existing cache policy and use the new one.
            let new_arch_mmu_flags = ArchMmuFlags { cache: cache_policy, ..arch_mmu_flags };
            // If we are changing the cache policy then this can only happen if this is a new
            // mapping region and not a new mapping occurring as a result of an unmap split. In the
            // case of a new mapping region we know there cannot yet be any protection ranges.
            debug_assert!(self.rest_protection_ranges_locked(aspace_token).is_empty());
            self.set_first_region_arch_mmu_flags_locked(
                aspace_token,
                object_token,
                new_arch_mmu_flags,
            );
        }
        Ok(())
    }

    /// Wrapper for `activate_locked` that does not insert into the parent region, and
    /// therefore cannot fail.
    ///
    /// # Safety
    ///
    /// `self` must be in `LifeCycleState::NotReady` and already in the subregions of its parent,
    /// which is a live `VmAddressRegion`, and `object_token` must witness exclusive ownership of
    /// `self`'s backing VMO's own object lock.
    #[inline]
    unsafe fn activate_no_insert_locked(
        &self,
        region_token: &mut LockToken<'_, VmAspaceRegionLockClass>,
        aspace_token: &mut LockToken<'_, VmAspaceLockClass>,
        object_token: &mut LockToken<'_, VmObjectLockClass>,
    ) {
        // SAFETY: `self` is in `LifeCycleState::NotReady` and already in the subregions of its
        // parent, which is a live `VmAddressRegion`, `object_token` witnesses `self`'s backing
        // VMO's own object lock, and `insert_region` is `No`.
        let status = unsafe {
            self.activate_locked(
                region_token,
                aspace_token,
                object_token,
                ActivateInsertRegions::No,
            )
        };
        assert!(status.is_ok());
    }

    /// If `at` is `Some` and this returns `Ok`, `*at` is then the cursor at the successor of `this`
    /// in the region list of its parent.
    ///
    /// # Safety
    ///
    /// `at` is `None` or points at `this` in the region list of its parent, and the cursor is
    /// exclusive and does not alias any other cursor or reference into the region list of the
    /// parent for the duration of the call.
    pub(super) unsafe fn destroy_locked(
        this: RefPtr<Self>,
        region_token: &mut LockToken<'_, VmAspaceRegionLockClass>,
        aspace_token: &mut LockToken<'_, VmAspaceLockClass>,
        at: Option<&mut RegionCursorMut<'_>>,
    ) -> Result<(), Status> {
        this.canary.assert();
        if this.state_locked(aspace_token) != LifeCycleState::Alive {
            hint::cold_path();
            return Err(Status::BAD_STATE);
        }
        // Keep a `RefPtr` to the `object` so we know our lock remains valid.
        let object = this.live_object_locked(aspace_token).clone();
        ksync::lock!(let mut guard = object.lock_ref().lock());
        let remove_region = match at {
            None => DestroyRemoveFromParent::Yes,
            Some(at) => DestroyRemoveFromParent::YesAt(at),
        };
        // SAFETY: `this` is `Alive`, and `object_token` is for the object lock of its `object`.
        // `guard` acquired that lock just above in this function, so this thread did not hold it
        // before (the lock is not recursive) and no caller frame holds a reference or cursor into
        // the page list. This function passes the token to nothing before this call and holds no
        // such reference or cursor itself. If `remove_region` is `YesAt(at)`, the caller upholds
        // the same obligations on `at`, including that it is exclusive and does not alias any
        // other cursor or reference into the region list of the parent.
        unsafe {
            Self::destroy_locked_object(
                &this,
                region_token,
                aspace_token,
                guard.as_mut().token_mut(),
                DestroyUnmap::Yes,
                remove_region,
            )
        }
    }

    /// Internal fully locked version of `destroy`. Has controls to both skip the arch aspace
    /// unmapping as well as removal from the parent subregions list. These controls facilitate
    /// the fine grained control needed when splitting, merging and replacing mappings.
    /// If `unmap` is `No` then this method is defined to never fail. `remove_region` does not
    /// impact success or failure of the operation.
    ///
    /// If `remove_region` is `YesAt(at)` and this returns `Ok`, `*at` is then the cursor at the
    /// successor of `this` in the region list of its parent.
    ///
    /// # Safety
    ///
    /// `this` must be `Alive`, and `object_token` is for the object lock of its `object`. If
    /// `remove_region` is `No`, `this` is no longer in the subregions of its parent. If it is
    /// `YesAt(at)`, `at` points at `this` in the region list of its parent, and the cursor is
    /// exclusive and does not alias any other cursor or reference into the region list of the
    /// parent for the duration of the call.
    ///
    /// No reference or cursor into the page list of the `VmCowPages` of the `object` of `this` may
    /// be live across the call.
    unsafe fn destroy_locked_object(
        this: &RefPtr<Self>,
        region_token: &mut LockToken<'_, VmAspaceRegionLockClass>,
        aspace_token: &mut LockToken<'_, VmAspaceLockClass>,
        object_token: &mut LockToken<'_, VmObjectLockClass>,
        unmap: DestroyUnmap,
        remove_region: DestroyRemoveFromParent<'_, '_>,
    ) -> Result<(), Status> {
        // The caller's `RefPtr` keeps us alive after we drop our last other reference in this
        // method (e.g. when removing it from the parent's subregions below).
        let this: &Self = this;

        // If this is the `last_fault` then clear it before removing from the VMAR tree.
        // Even if this destroy fails, it's always safe to clear `last_fault`, so we preference
        // doing it upfront for clarity.
        if this.aspace().last_fault_locked(aspace_token).is_some_and(|m| ptr::eq(m, this)) {
            this.aspace().clear_last_fault_locked(aspace_token);
        }

        // The vDSO code mapping can never be unmapped, not even
        // by VMAR destruction (except for process exit, of course).
        // TODO(mcgrathr): Turn this into a policy-driven process-fatal case
        // at some point.  teisenbe@ wants to eventually make `zx_vmar_destroy`
        // never fail.
        if this.aspace().vdso_code_mapping_locked(aspace_token).is_some_and(|m| ptr::eq(m, this)) {
            hint::cold_path();
            return Err(Status::ACCESS_DENIED);
        }

        if unmap == DestroyUnmap::Yes {
            // SAFETY: `[this.base(), this.base() + this.size())` lies within `this.aspace()`,
            // nothing relies on it, or on the rest of any large page it partly covers, staying
            // mapped, and no Rust reference into that memory is live.
            unsafe {
                this.aspace().arch_aspace().unmap(
                    this.base().0,
                    this.size() / kernel_page::SIZE,
                    this.aspace().enlarge_arch_unmap(),
                )
            }?;
        }

        // Remove any priority.
        // SAFETY: Per `# Safety`, `object_token` is for the object lock of the `object` of `this`,
        // and no reference or cursor into the page list of its `VmCowPages` is live across the
        // call. Nothing above makes one.
        unsafe {
            this.set_memory_priority_locked_object(
                aspace_token,
                object_token,
                MemoryPriority::Default,
            );
        }

        this.rest_protection_ranges_mut_locked(aspace_token, object_token).clear();
        // SAFETY: This function's `# Safety` requires `this` to be `Alive`.
        let object = unsafe { this.live_object_locked_unchecked(aspace_token) };
        // SAFETY: `object_token` witnesses `object`'s own object lock.
        unsafe { object.remove_mapping_locked(object_token, this) };

        // Detach the region from the parent.
        if let Some(parent_ptr) = this.parent_locked(aspace_token)
            && !matches!(remove_region, DestroyRemoveFromParent::No)
        {
            // SAFETY: `parent_ptr` is valid for reads.
            let parent = unsafe { parent_ptr.as_ref() };
            debug_assert!(parent.lock_is_held());
            debug_assert!(parent.region_lock_is_held());
            if let DestroyRemoveFromParent::YesAt(at) = remove_region {
                // SAFETY: Nothing above modified the region list of `parent`, so `*at` still
                // points at `this`, which is kept alive by another owning reference for the
                // duration of the call.
                unsafe { at.remove() };
            } else {
                // SAFETY: `this` is a child of `parent` and is kept alive by another owning
                // reference for the duration of the call.
                unsafe { parent.remove_region(region_token, aspace_token, this) };
            }
        }

        // SAFETY: `this` is no longer in the subregions of its parent, and `object_token` is for
        // the object lock of its `object`.
        unsafe { this.mark_dead_locked(region_token, aspace_token, object_token) };
        VM_MAPPINGS_STATE_DEAD.add(1);
        Ok(())
    }

    /// If `MemoryPriority::High`, then disable dynamic reclamation within this region. If
    /// `MemoryPriority::Default`, move towards allowing reclamation.
    ///
    /// The mapping may still be `NotReady`, not yet `activate`'d.
    #[inline(never)]
    pub(super) fn set_memory_priority_locked(
        &self,
        token: &mut LockToken<'_, VmAspaceLockClass>,
        priority: MemoryPriority,
    ) {
        // all that's required to set our priority is to have the object and `aspace()` set up
        assert!(matches!(
            self.state_locked(token),
            LifeCycleState::NotReady | LifeCycleState::Alive
        ));
        let Some(delta) = self.change_memory_priority_locked(token, priority) else {
            return;
        };
        // SAFETY: The mapping was asserted above to be `NotReady` or `Alive`.
        let object = unsafe { self.live_object_locked_unchecked(token) };
        if let Some(paged) = object.as_paged() {
            stack_pin_init!(let pc = paged.make_priority_changer(delta));
            if priority == MemoryPriority::High {
                pc.as_mut().prepare_may_not_already_be_high_priority();
            }
            ksync::lock!(let mut guard = ksync::aliased_lock_policy_with::<
                _,
                _,
                _,
                _,
                CriticalMutexOrderedPolicy,
            >(paged.lock_ref(), pc.lock(), paged.lock_order() as usize));
            let cow_token = guard.as_mut().token_mut();
            // SAFETY: `guard` holds `pc.lock()`, the lock of the `VmCowPages` that `pc` was made
            // for, and `cow_token` is the token of that acquisition. `guard` acquired the lock
            // just above in this function, so this thread did not hold it before (the lock is not
            // recursive) and no caller frame holds a reference or cursor into the page list. This
            // function passes the token to nothing before this call and holds no such reference
            // or cursor itself.
            unsafe { pc.as_mut().change_high_priority_count_locked(cow_token) };
        }
    }

    /// If `MemoryPriority::High`, marks the address region as high priority. Only call this method
    /// with `MemoryPriority::High` if the mapped `VmObject` is already high priority (for example
    /// if you have already called `set_memory_priority_locked` on a child). If
    /// `MemoryPriority::Default`, move towards allowing dynamic reclamation in the region.
    ///
    /// You may call this method with the object lock, in contrast to `set_memory_priority_locked`.
    ///
    /// The mapping may still be `NotReady`, not yet `activate`'d.
    ///
    /// # Safety
    ///
    /// * `object_token` must be for the object lock of the `object` of this mapping.
    /// * No reference or cursor into the page list of the `VmCowPages` of that object may be live
    ///   across the call.
    #[inline]
    unsafe fn set_memory_priority_locked_object(
        &self,
        aspace_token: &mut LockToken<'_, VmAspaceLockClass>,
        object_token: &mut LockToken<'_, VmObjectLockClass>,
        priority: MemoryPriority,
    ) {
        // all that's required to set our priority is to have the object and `aspace()` set up
        assert!(matches!(
            self.state_locked(aspace_token),
            LifeCycleState::NotReady | LifeCycleState::Alive
        ));
        let Some(delta) = self.change_memory_priority_locked(aspace_token, priority) else {
            return;
        };

        /// # Safety
        ///
        /// * The state of `this` is `LifeCycleState::NotReady` or `LifeCycleState::Alive`.
        /// * `object_token` is for the object lock of the `object` of `this`.
        /// * No reference or cursor into the page list of the `VmCowPages` of that object is live
        ///   across the call.
        #[cold]
        #[inline(never)]
        unsafe fn change_object_priority(
            this: &VmMapping,
            aspace_token: &LockToken<'_, VmAspaceLockClass>,
            object_token: &mut LockToken<'_, VmObjectLockClass>,
            delta: i64,
        ) {
            // SAFETY: Per `# Safety`, the mapping is `NotReady` or `Alive`.
            let object = unsafe { this.live_object_locked_unchecked(aspace_token) };
            if let Some(paged) = object.as_paged() {
                stack_pin_init!(let pc = paged.make_priority_changer(delta));
                debug_assert!(paged.cow_pages().lock_is_held()); // we have the object lock
                if delta > 0 {
                    // SAFETY: `pc` was made for the `VmCowPages` of `paged`, and per `# Safety`
                    // `object_token` is for the object lock of `paged`, which is the lock of that
                    // `VmCowPages`.
                    unsafe { pc.as_mut().prepare_is_already_high_priority_locked(object_token) };
                }
                // SAFETY: `pc` was made for the `VmCowPages` of `paged`, the `object` of `this`.
                // Per `# Safety`, `object_token` is for the object lock of that object, which is
                // the lock of its `VmCowPages`, and no reference or cursor into the page list of
                // that `VmCowPages` is live across the call. Nothing above makes one.
                unsafe { pc.as_mut().change_high_priority_count_locked(object_token) };
            }
        }
        // SAFETY: The assert above establishes that the mapping is `NotReady` or `Alive`, and this
        // function's `# Safety` gives the conditions on `object_token` and the page list.
        unsafe { change_object_priority(self, aspace_token, object_token, delta) };
    }

    /// Performs any actions necessary to apply a high memory priority over the given range. This
    /// method is always safe to call as it will internally check the memory priority status and
    /// skip if necessary, so the caller does not need to worry about races with a different memory
    /// priority being applied. As this may need to acquire the lock even to check the memory
    /// priority, if the caller knows they have not caused this to become high priority (i.e. they
    /// have called `set_memory_priority_locked` with `MemoryPriority::Default`), then calling this
    /// should be skipped for performance. Memory that needs to be committed for a high memory
    /// priority are user pager backed pages and any compressed or loaned pages. Anonymous pages and
    /// copy-on-write pages do not allocated / committed. This method has no return value as it is
    /// entirely best effort and no part of its operation is needed for correctness.
    pub(super) fn commit_high_memory_priority(&self) {
        let (vmo, offset, len) = {
            ksync::lock!(let guard = self.lock().lock());
            if self.state_locked(guard.token()) != LifeCycleState::Alive
                || self.memory_priority_locked(guard.token()) != MemoryPriority::High
            {
                return;
            }
            let vmo = self.live_object_locked(guard.token()).clone();
            (vmo, self.object_offset(), self.size() as u64)
        };
        vmo.commit_high_priority_pages(offset, len);
        // Ignore the return result of `map_range` as this is just best effort.
        let _ = self.map_range(offset as usize, len as usize, false, true);
    }

    /// Returns whether this mapping belongs to a faultable address space or explicitly opts into
    /// dynamic kernel mapping management.
    #[inline]
    fn is_faultable_or_dynamic(&self) -> bool {
        self.aspace().is_user()
            || self.aspace().is_guest_physical()
            || (self.flags() & flag::DEBUG_DYNAMIC_KERNEL_MAPPING) != 0
    }

    /// Map in pages from the underlying vm object, optionally committing pages as it goes.
    /// `ignore_existing` controls whether existing hardware mappings in the specified range should
    /// be ignored or treated as an error. `ignore_existing` should only be set to true for user
    /// mappings where populating mappings may already be racy with multiple threads, and where we
    /// are already tolerant of mappings being arbitrarily created and destroyed.
    ///
    /// For writable non-dynamic kernel mappings backed by a dirty-tracked VMO, the caller must
    /// already have pinned the range for write (via `commit_range_pinned(..., true)`) and must
    /// pass `commit = true` (passing `commit = false` returns `Status::INVALID_ARGS`, because
    /// `LookupCursor::maybe_page(true)` skips dirty-tracked pages).
    pub fn map_range(
        &self,
        offset: usize,
        len: usize,
        commit: bool,
        ignore_existing: bool,
    ) -> Result<(), Status> {
        ksync::lock!(let aspace_guard = self.lock().lock());
        // SAFETY: `aspace_guard` is never released.
        let token = unsafe { aspace_guard.token_unchecked() };
        self.canary.assert();

        let len = kernel_page::round_up(len);
        if len == 0 {
            hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }

        if self.state_locked(token) != LifeCycleState::Alive {
            hint::cold_path();
            return Err(Status::BAD_STATE);
        }

        ltracef!(
            "region {:p}, offset {:#x}, size {:#x}, commit {}\n",
            self,
            offset,
            len,
            commit as i32
        );

        let range_base = self.base().0.wrapping_add(offset);
        if !kernel_page::is_page_rounded(offset) || !self.is_in_range(VAddr(range_base), len) {
            hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }
        let object = self.live_object_locked(token);

        // If this is a kernel mapping then validate that all pages being mapped are currently
        // pinned, ensuring that they cannot be taken away for any reason, unless the mapping has
        // specifically opted out of this debug check due to it performing its own dynamic
        // management.
        debug_assert!(
            self.is_faultable_or_dynamic()
                || object.debug_is_range_pinned(self.object_offset() + offset as u64, len as u64)
        );

        // Strip write permission for dirty-tracked VMOs only in faultable address spaces or
        // dynamic kernel mappings. Non-dynamic kernel mappings cannot take write permission faults;
        // their pages are already pinned (and dirtied via `commit_range_pinned(..., true)` when
        // mapped writable).
        let dirty_tracked = object.is_dirty_tracked();
        let strip_write_for_dirty_tracking = dirty_tracked && self.is_faultable_or_dynamic();

        // Non-dynamic kernel mappings of dirty-tracked VMOs keep write permission, which requires
        // `commit = true` because `LookupCursor::maybe_page(true)` skips dirty-tracked pages.
        // Validate all protection subranges before installing any PTEs so mixed-protection ranges
        // return `Status::INVALID_ARGS` without partially populating earlier read-only subranges.
        if dirty_tracked && !strip_write_for_dirty_tracking && !commit {
            hint::cold_path();
            self.enumerate_protection_ranges_locked(token, range_base, len, |_, _, mmu_flags| {
                if mmu_flags.write {
                    return Err(Status::INVALID_ARGS);
                }
                Err(Status::NEXT)
            })?;
        }

        let existing_entry_action =
            if ignore_existing { ExistingEntryAction::Skip } else { ExistingEntryAction::Error };

        // The region to map could have multiple different current arch mmu flags, so we need to
        // iterate over them to ensure we install mappings with the correct permissions.
        self.enumerate_protection_ranges_locked(
            token,
            range_base,
            len,
            move |base, len, mut mmu_flags| {
                // Remove the write permission if this maps a vmo that supports dirty tracking, in
                // order to trigger write permission faults when writes occur, enabling us to track
                // when pages are dirtied.
                if strip_write_for_dirty_tracking {
                    mmu_flags.write = false;
                }

                // If there are no access permissions on this region then mapping has no effect, so
                // skip.
                if !mmu_flags.has_access() {
                    return Err(Status::NEXT);
                }

                let writing = mmu_flags.write;
                debug_assert!(!(dirty_tracked && writing && !commit));

                let map_offset = (base - self.base().0) as u64;
                let vmo_offset = self.object_offset() + map_offset;
                if let Some(paged) = object.as_paged() {
                    // In the scenario where we are committing, and calling `require_owned_page`, we
                    // are supposed to pass in a `LazyPageRequest`. Technically we could get away
                    // with not passing in a `PageRequest` since:
                    //  * Only kernel mappings will have the 'commit' flag passed in
                    //  * Only pager backed VMOs or VMOs that support delayed memory allocations
                    //    need to fill out a `PageRequest`
                    //  * Non-dynamic kernel mappings backed by a pager-backed VMO must already have
                    //    their pages pinned (and dirtied when writable) before calling `map_range`.
                    // However, should these assumptions ever get violated it's better to catch this
                    // gracefully than have `require_owned_page` error/crash internally, and it
                    // costs nothing to create and pass in.
                    stack_pin_init!(let page_request = MultiPageRequest::new());

                    // grab the lock for the vmo
                    stack_pin_init!(let deferred = paged.make_deferred_ops());
                    #[rustfmt::skip]
                    ksync::lock!(let mut object_guard = paged
                        .lock_ref()
                        .lock_policy_with::<CriticalMutexOrderedPolicy>(
                            paged.lock_order() as usize,
                        ));
                    // SAFETY: `object_guard` is never released.
                    let object_token = unsafe { object_guard.as_mut().token_mut_unchecked() };

                    // Trim our range to the current VMO size. Our mapping might exceed the VMO in
                    // the case where the VMO is resizable, and this should not be considered an
                    // error.
                    // SAFETY: `self` is `Alive` (checked above), and `object_token` witnesses
                    // ownership of `paged`'s own VMO lock (acquired above as `object_guard`).
                    let len = unsafe {
                        self.trimmed_object_range_locked(
                            token,
                            object_token,
                            map_offset,
                            len as u64,
                        )
                    } as usize;
                    if len == 0 {
                        return Err(Status::STOP);
                    }

                    // Writable non-dynamic kernel mappings on dirty-tracked VMOs must have already
                    // pinned and dirtied the range via `commit_range_pinned(..., true)`. Check this
                    // before `require_owned_page(true, ...)` so a caller that pinned read-only
                    // (`write = false`) fails immediately in debug builds instead of panicking on
                    // `SHOULD_WAIT` (with `TRAP_DIRTY`) or silently dirtying pages without
                    // `mark_modified_locked` (without `TRAP_DIRTY`).
                    debug_assert!(
                        !dirty_tracked
                            || !writing
                            // SAFETY: `object_token` witnesses ownership of `paged`'s own VMO lock
                            // (acquired above as `object_guard`).
                            || unsafe {
                                paged.debug_is_range_dirty_locked(
                                    object_token,
                                    vmo_offset,
                                    len as u64,
                                )
                            }
                    );

                    // SAFETY: The object lock is held until `coalescer` is dropped.
                    // `existing_entry_action` is not `Upgrade`.
                    let mut coalescer = unsafe {
                        VmMappingCoalescer::<16>::new(
                            self,
                            object_token,
                            base,
                            mmu_flags,
                            existing_entry_action,
                        )
                    };

                    // SAFETY: `object_token` is for the lock of `paged`. `vmo_offset` and `len`
                    // are page-aligned, and `len` is non-zero. Not established here: that the cow
                    // pages of `paged` are alive and not hidden, and the conditions for the cursor
                    // to acquire the locks of their ancestors.
                    // `VmCowPages::get_lookup_cursor_locked` only `debug_assert!`s the first.
                    let cursor = unsafe {
                        paged.get_lookup_cursor_locked(object_token, vmo_offset, len as u64)
                    };
                    stack_try_pin_init!(let cursor = cursor);
                    let mut cursor = cursor?;
                    // Do not consider pages touched when mapping in, if they are actually touched
                    // they will get an accessed bit set in the hardware.
                    cursor.as_mut().disable_mark_accessed();
                    let mut off = 0;
                    while off < len {
                        let page = if commit {
                            // SAFETY: `deferred` was made for the VMO that `cursor` was made for,
                            // the range of `cursor` has a page left, and `page_request` does not
                            // hold an active request. This function took the lock of that VMO
                            // itself above, runs no raw traversal of its page list and holds no
                            // reference into it.
                            let result = unsafe {
                                cursor.as_mut().require_owned_page(
                                    writing,
                                    1,
                                    deferred.as_mut(),
                                    page_request.as_ref(),
                                    None,
                                )
                            };
                            match result {
                                Ok(result) => Some(result.page),
                                Err(status) => {
                                    hint::cold_path();
                                    // As per the comment above `page_request`, `commit` is only
                                    // used for kernel mappings whose pages are either not pager
                                    // backed or already pinned (and dirtied when writable), so we
                                    // should never need to wait on a `PageRequest`.
                                    assert!(status != Status::SHOULD_WAIT);
                                    // fail when we can't commit every requested page
                                    coalescer.drop_outstanding();
                                    return Err(status);
                                }
                            }
                        } else {
                            // Not committing so get a page if one exists. This increments the
                            // cursor, returning `None` if no page.
                            // The range of `cursor` has a page left.
                            let page = cursor.as_mut().maybe_page(writing);
                            // This page was not present and if we are in a run of absent pages we
                            // would like to efficiently skip them, instead of querying each virtual
                            // address individually. Due to the assumptions of the cursor, we cannot
                            // call `skip_missing_pages` if we had just requested the last page in
                            // the range of the cursor.
                            if page.is_none() && off + kernel_page::SIZE < len {
                                // Increment `off` for the any pages we skip and let the original
                                // page from `maybe_page` get incremented on the way around the loop
                                // before the range gets checked.
                                // The range of `cursor` has a page left.
                                off += cursor.as_mut().skip_missing_pages() as usize
                                    * kernel_page::SIZE;
                            }
                            page
                        };
                        if let Some(page) = page {
                            // SAFETY: `page` was returned by `cursor` while holding the VMO lock,
                            // so its state is valid to inspect.
                            let paddr = unsafe { page.paddr() };
                            // SAFETY: `paddr` is valid to map at `base + off` until `coalescer` is
                            // dropped.
                            unsafe { coalescer.append(base + off, paddr) }?;
                        }
                        off += kernel_page::SIZE;
                    }
                    coalescer.flush()?;
                    Err(Status::NEXT)
                } else if let Some(phys) = object.as_physical() {
                    hint::cold_path();
                    // grab the lock for the vmo
                    ksync::lock!(let object_guard = phys.lock_ref().lock());
                    // SAFETY: `object_guard` is never released.
                    let object_token = unsafe { object_guard.token_unchecked() };
                    // Physical VMOs are never resizable, so do not need to worry about trimming the
                    // range.
                    debug_assert!(!phys.is_resizable());
                    // SAFETY: The object lock is held until `coalescer` is dropped.
                    // `existing_entry_action` is not `Upgrade`.
                    let mut coalescer = unsafe {
                        VmMappingCoalescer::<16>::new(
                            self,
                            object_token,
                            base,
                            mmu_flags,
                            existing_entry_action,
                        )
                    };

                    // Physical VMOs are always allocated and contiguous, just need to get the
                    // paddr.
                    let phys_base = phys
                        .lookup_contiguous_locked(object_token, vmo_offset, len as u64)
                        .expect("physical VMO range must be valid");

                    let mut offset = 0;
                    while offset < len {
                        // SAFETY: `phys_base + offset` is valid to map at `base + offset` until
                        // `coalescer` is dropped.
                        unsafe { coalescer.append(base + offset, PAddr(phys_base.0 + offset)) }?;
                        offset += kernel_page::SIZE;
                    }
                    coalescer.flush()?;
                    Err(Status::NEXT)
                } else {
                    panic!("VmObject should be paged or physical");
                }
            },
        )
    }

    /// Unlocked convenience wrapper of `unmap_locked` for testing.
    ///
    /// # Safety
    ///
    /// `size` is not zero, `base` and `size` are page aligned, `[base, base + size)` is a strict
    /// subrange of `[self.base(), self.base() + self.size())`, and nothing may access that range,
    /// or the rest of any large page it partly covers, in a way that relies on it staying mapped,
    /// and no Rust reference into that memory may be live.
    pub unsafe fn debug_unmap(&self, base: usize, size: usize) -> Result<(), Status> {
        ksync::lock!(let mut region_guard = self.region_lock().lock());
        ksync::lock!(let mut guard = self.lock().lock());
        // Take a ref to ourselves in case we drop the last one when removing from our parent.
        let this = RefPtr::from_ref(self);
        // SAFETY: `size` is not zero, `base` and `size` are page aligned, `[base, base + size)`
        // is a strict subrange of `[self.base(), self.base() + self.size())`, and nothing relies
        // on that range, or on the rest of any large page it partly covers, staying mapped, and
        // no Rust reference into that memory is live. `at` is `None`, so there is no cursor that
        // could alias.
        unsafe {
            Self::unmap_locked(
                &this,
                region_guard.as_mut().token_mut(),
                guard.as_mut().token_mut(),
                base,
                size,
                None,
            )
        }
    }

    /// Unlocked convenience wrapper of `protect_locked` for testing.
    ///
    /// # Safety
    ///
    /// `size` is not zero, `base` and `size` are page aligned, `[base, base + size)` is within
    /// this mapping and may have its permissions changed, and `new_arch_mmu_flags` has the `Cached`
    /// policy and is valid for this mapping. Nothing may access that range, or the rest of any
    /// large page it partly covers, in a way that relies on it staying mapped, and no Rust
    /// reference into that memory may be live.
    #[cfg(ktest)]
    pub unsafe fn debug_protect(
        &self,
        base: usize,
        size: usize,
        new_arch_mmu_flags: ArchMmuFlags,
    ) -> Result<(), Status> {
        ksync::lock!(let mut guard = self.lock().lock());
        if self.state_locked(guard.token()) != LifeCycleState::Alive {
            hint::cold_path();
            return Err(Status::BAD_STATE);
        }
        // SAFETY: `self` is `Alive` (checked above). `size` is not zero, `base` and `size` are page
        // aligned, `[base, base + size)` is within this mapping and may have its permissions
        // changed, and `new_arch_mmu_flags` has the `Cached` policy and is valid for this mapping.
        // Nothing relies on that range, or on the rest of any large page it partly covers, staying
        // mapped, and no Rust reference into that memory is live.
        unsafe { self.protect_locked(guard.as_mut().token_mut(), base, size, new_arch_mmu_flags) }
    }

    // Accessors for VMO-mapping state.
    // These can be read under either lock (both locks being held for writing).
    /// Returns the architecture MMU flags and the top of the protection region containing `va`.
    pub fn arch_mmu_flags_range_locked(
        &self,
        token: &LockToken<'_, VmAspaceLockClass>,
        va: usize,
    ) -> FlagsRange {
        self.flags_range_at_addr_locked(token, va)
    }

    /// Returns the MMU flags for `offset` while holding the aspace lock.
    pub fn arch_mmu_flags_locked(
        &self,
        token: &LockToken<'_, VmAspaceLockClass>,
        offset: VAddr,
    ) -> ArchMmuFlags {
        self.flags_range_at_addr_locked(token, offset.0).mmu_flags
    }

    /// Page fault in an address within the mapping. The requested address must be page-aligned.
    ///
    /// If `additional_pages` is non-zero, then up to that many additional pages may be resolved
    /// using the same `pf_flags`. It is not an error for the `additional_pages` to span beyond the
    /// mapping or underlying VMO, although the range will get truncated internally. As such only
    /// the page containing `va` is required to be resolved, and this method may return `Ok` if any
    /// number, including zero, of the additional pages are resolved.
    ///
    /// `object` is required to be this mapping's object, with the requirement that if the aspace
    /// lock is not held over the call to this function, then the caller is required to ensure that
    /// `object` will remain alive for the duration of the call.
    ///
    /// As the `additional_pages` are resolved with the same `pf_flags` they may trigger
    /// copy-on-write or other allocations in the underlying VMO.
    ///
    /// If this returns `Status::SHOULD_WAIT`, then the caller should wait on `page_request`
    /// and try again. In addition to a status this returns how many pages got mapped in.
    ///
    /// This may return `Status::UNAVAILABLE` if the aspace lock is not held and means that the
    /// mapping was destroyed before the page fault could be handled.
    ///
    /// If `Ok` is returned then the number of pages mapped in is guaranteed to be >0.
    ///
    /// If `additional_pages` was non-zero, then the maximum number of pages that will be mapped is
    /// `additional_pages + 1`. Otherwise the maximum number of pages that will be mapped is
    /// `Self::PAGE_FAULT_MAX_OPTIMISTIC_PAGES`.
    ///
    /// # Safety
    ///
    /// `object` is this mapping's object, or was until the mapping's object was reset, and the
    /// object lock is not held. `va` is page-aligned and within this mapping, `additional_pages` is
    /// less than `usize::MAX`, and `page_request` does not hold an active request. `self.aspace()`
    /// is a user or guest-physical aspace.
    #[inline(never)]
    pub unsafe fn page_fault(
        &self,
        va: VAddr,
        pf_flags: u32,
        additional_pages: usize,
        object: &VmObject,
        page_request: Pin<&MultiPageRequest>,
    ) -> (Result<(), Status>, u32) {
        vm_ktrace_duration!(
            2,
            "VmMapping::PageFault",
            "user_id" => object.user_id(),
            "va" => ArgValue::Pointer(va.0),
        );
        self.canary.assert();

        debug_assert!(kernel_page::is_aligned(va.0));

        if let Some(paged) = object.as_paged() {
            // SAFETY: `paged` is this mapping's object, or was until the mapping's object was
            // reset, and the object lock is not held. `va` is page-aligned and within this mapping,
            // `additional_pages` is less than `usize::MAX`, and `page_request` does not hold an
            // active request. This mapping's aspace is a user or guest-physical aspace.
            return unsafe {
                self.page_fault_paged(va, pf_flags, additional_pages, paged, page_request)
            };
        }
        hint::cold_path();
        let phys = object.as_physical().expect("object must be physical");
        // SAFETY: `phys` is this mapping's object, or was until the mapping's object was reset, and
        // the object lock is not held. `va` is page-aligned and within this mapping,
        // `additional_pages` is less than `usize::MAX`, and `page_request` does not hold an active
        // request. This mapping's aspace is a user or guest-physical aspace.
        unsafe { self.page_fault_physical(va, pf_flags, additional_pages, phys, page_request) }
    }

    /// # Safety
    ///
    /// `paged` is this mapping's object, or was until the mapping's object was reset, and the
    /// object lock is not held. `va` is page-aligned and within this mapping, `additional_pages` is
    /// less than `usize::MAX`, and `page_request` does not hold an active request. `self.aspace()`
    /// is a user or guest-physical aspace.
    #[inline(never)]
    unsafe fn page_fault_paged(
        &self,
        va: VAddr,
        pf_flags: u32,
        additional_pages: usize,
        paged: &VmObjectPaged,
        page_request: Pin<&MultiPageRequest>,
    ) -> (Result<(), Status>, u32) {
        stack_pin_init!(let deferred = paged.make_deferred_ops());
        ksync::lock!(let mut guard = paged
            .lock_ref()
            .lock_policy_with::<CriticalMutexOrderedPolicy>(paged.lock_order() as usize));
        // SAFETY: `guard` is never released.
        let object_token = unsafe { guard.as_mut().token_mut_unchecked() };
        if self.object_reset() {
            hint::cold_path();
            return (Err(Status::UNAVAILABLE), 0);
        }
        // The caller was obliged to pass us our object in as `paged`, whose lock we now hold. Since
        // we know that our object can only be one of two values, `Some(paged)` or `None`, then if
        // the reset flag is false, i.e. our object is still `Some(paged)`, then we know that:
        //  * Our read of the reset flag did not race, since it is written under the object lock,
        //    which we presently hold
        //  * our object == `Some(paged)` since it's not `None`
        //  * our object cannot transition to `None` since we hold its lock.
        //
        // SAFETY: `paged` is this mapping's object, and `object_token` witnesses ownership of
        // `paged`'s own lock (acquired above as `guard`). `va` is page-aligned and within this
        // mapping, `additional_pages` is less than `usize::MAX`, `deferred` was made for `paged`,
        // and `page_request` does not hold an active request. This mapping's aspace is a user or
        // guest-physical aspace. This function took the lock of `paged` itself just above, runs no
        // raw traversal of its page list and holds no reference into it.
        unsafe {
            self.page_fault_locked_object(
                object_token,
                va.0,
                pf_flags,
                additional_pages,
                paged,
                Some(deferred.as_mut()),
                page_request,
            )
        }
    }

    /// # Safety
    ///
    /// `phys` is this mapping's object, or was until the mapping's object was reset, and the object
    /// lock is not held. `va` is page-aligned and within this mapping, `additional_pages` is less
    /// than `usize::MAX`, and `page_request` does not hold an active request. `self.aspace()` is a
    /// user or guest-physical aspace.
    #[cold]
    #[inline(never)]
    unsafe fn page_fault_physical(
        &self,
        va: VAddr,
        pf_flags: u32,
        additional_pages: usize,
        phys: &VmObjectPhysical,
        page_request: Pin<&MultiPageRequest>,
    ) -> (Result<(), Status>, u32) {
        ksync::lock!(let mut guard = phys.lock_ref().lock());
        // SAFETY: `guard` is never released.
        let object_token = unsafe { guard.as_mut().token_mut_unchecked() };
        if self.object_reset() {
            hint::cold_path();
            return (Err(Status::UNAVAILABLE), 0);
        }
        // See comment in `page_fault_paged` for explanation.
        //
        // SAFETY: `phys` is this mapping's object, and `object_token` witnesses ownership of
        // `phys`'s own lock (acquired above as `guard`). `va` is page-aligned and within this
        // mapping, `additional_pages` is less than `usize::MAX`, and `phys` is not paged, so the
        // clauses for a paged object do not apply. This mapping's aspace is a user or
        // guest-physical aspace.
        unsafe {
            self.page_fault_locked_object(
                object_token,
                va.0,
                pf_flags,
                additional_pages,
                phys,
                None,
                page_request,
            )
        }
    }

    /// Convenience wrapper around `page_fault` that can be called with the aspace lock held and
    /// will never return `Status::UNAVAILABLE`.
    ///
    /// # Safety
    ///
    /// This mapping is alive and the object lock is not held. `va` is page-aligned and within this
    /// mapping, `additional_pages` is less than `usize::MAX`, and `page_request` does not hold an
    /// active request. `self.aspace()` is a user or guest-physical aspace.
    pub unsafe fn page_fault_locked(
        &self,
        token: &mut LockToken<'_, VmAspaceLockClass>,
        va: VAddr,
        pf_flags: u32,
        additional_pages: usize,
        page_request: Pin<&MultiPageRequest>,
    ) -> (Result<(), Status>, u32) {
        // As the aspace lock is held we can safely just use the direct raw value of the object,
        // knowing that it cannot be destructed, and call the regular `page_fault` method. This is
        // explicitly safe to call with the aspace lock held.
        // SAFETY: This function's `# Safety` requires this mapping to be alive.
        let object = unsafe { self.live_object_locked_unchecked(token) };
        // SAFETY: `object` is this mapping's object and the object lock is not held. `va` is
        // page-aligned and within this mapping, `additional_pages` is less than `usize::MAX`, and
        // `page_request` does not hold an active request. This mapping's aspace is a user or
        // guest-physical aspace.
        unsafe { self.page_fault(va, pf_flags, additional_pages, object, page_request) }
    }

    /// Internal helper for performing a page fault after the object lock is acquired.
    ///
    /// Additionally the object is passed in as the downcast specific type in `object` to allow the
    /// helper to assume that the object lock is held in all paths, without needing to do its own
    /// lock assertions, after runtime casting, throughout.
    ///
    /// # Safety
    ///
    /// `object` is this mapping's object, and `token` witnesses ownership of `object`'s own VMO
    /// lock. `va` is page-aligned and within this mapping, and `additional_pages` is less than
    /// `usize::MAX`. If `object` is paged, `deferred` is `Some` and was made for it, and
    /// `page_request` does not hold an active request. `self.aspace()` is a user or guest-physical
    /// aspace. If `object` is paged, no reference into its page list is live across the call, and
    /// this is not called from a callback of a raw traversal of that page list.
    #[inline(always)]
    #[expect(clippy::too_many_arguments)]
    unsafe fn page_fault_locked_object<T: PageFaultObject>(
        &self,
        token: &mut LockToken<'_, VmObjectLockClass>,
        va: usize,
        pf_flags: u32,
        additional_pages: usize,
        object: &T,
        deferred: Option<Pin<&mut DeferredOps<'_>>>,
        page_request: Pin<&MultiPageRequest>,
    ) -> (Result<(), Status>, u32) {
        // Fault batch size when num_pages > 1.
        const BATCH_PAGES: usize = 16;
        const COALESCER_SIZE: usize = if VmMapping::PAGE_FAULT_MAX_OPTIMISTIC_PAGES > BATCH_PAGES {
            VmMapping::PAGE_FAULT_MAX_OPTIMISTIC_PAGES
        } else {
            BATCH_PAGES
        };

        let vmo_offset = (va.wrapping_sub(self.base().0) as u64).wrapping_add(self.object_offset());

        ltracef!(
            "{:p} va {:#x} vmo_offset {:#x}, pf_flags {:#x} ({})\n",
            self,
            va,
            vmo_offset,
            pf_flags,
            fault::flags_to_string(pf_flags)
        );

        // Need to look up the mmu flags for this virtual address, as well as how large a region
        // those flags are for so we can cap the extra mappings we create.
        let range = self.flags_range_at_addr_locked_object(token, va);

        // Build the mmu flags we need to have based on the page fault. This strategy of building
        // the flags and then comparing all at once allows the compiler to provide much better code
        // gen.
        let write = (pf_flags & pf_flag::WRITE) != 0;
        let needed_mmu_flags = ArchMmuFlags {
            user: (pf_flags & pf_flag::USER) != 0,
            read: !write,
            write,
            execute: (pf_flags & pf_flag::INSTRUCTION) != 0,
            ..Default::default()
        };
        // Check that all the needed flags are present.
        if !range.mmu_flags.has_permissions(needed_mmu_flags) {
            hint::cold_path();
            if (pf_flags & pf_flag::USER) != 0 && !range.mmu_flags.user {
                // user page fault on non user mapped region
                ltracef!("permission failure: user fault on non user region\n");
            }
            if (pf_flags & pf_flag::WRITE) != 0 && !range.mmu_flags.write {
                // write to a non-writable region
                ltracef!("permission failure: write fault on non-writable region\n");
            }
            if (pf_flags & pf_flag::WRITE) == 0 && !range.mmu_flags.read {
                // read to a non-readable region
                ltracef!("permission failure: read fault on non-readable region\n");
            }
            if (pf_flags & pf_flag::INSTRUCTION) != 0 && !range.mmu_flags.execute {
                // instruction fetch from a no execute region
                ltracef!("permission failure: execute fault on no execute region\n");
            }
            return (Err(Status::ACCESS_DENIED), 0);
        }

        // Calculate the number of pages from `va` until the end of the protection range.
        let num_protection_range_pages =
            range.region_top.wrapping_sub(va as u64) as usize / kernel_page::SIZE;

        // SAFETY: Per `# Safety`, `token` witnesses ownership of `object`'s own VMO lock.
        let mut vmo_size = unsafe { object.size_locked(token) };
        if let Some(paged) = object.as_paged_object() {
            // If fault-beyond-stream-size is set, throw exception on memory accesses past the page
            // containing the user defined stream size.
            if (self.flags() & flag::FAULT_BEYOND_STREAM_SIZE) != 0 {
                hint::cold_path();
                // SAFETY: Per `# Safety`, `token` witnesses ownership of `paged`'s own VMO lock.
                if let Some(size) = unsafe { paged.saturating_stream_size_locked(token) } {
                    vmo_size = size;
                }
            }
        }

        if vmo_offset >= vmo_size {
            hint::cold_path();
            return (Err(Status::OUT_OF_RANGE), 0);
        }

        // Calculate the maximum number of pages we can legally look at, i.e. are valid, in the vmo
        // taking into account the protection range, which is implicitly taking into account the
        // mapping size.
        let num_vmo_pages = ((vmo_size - vmo_offset) / kernel_page::SIZE as u64) as usize;
        let num_valid_pages = min(num_protection_range_pages, num_vmo_pages);

        // Number of requested pages, trimmed to protection range & VMO.
        let num_required_pages = min(num_valid_pages, additional_pages.wrapping_add(1));
        debug_assert!(num_required_pages > 0);
        // Helper to calculate the remaining pt pages if we need them.
        let calc_pt_pages = |va: usize| {
            let next_pt_base = ArchVmAspace::next_user_page_table_offset(va);
            next_pt_base.wrapping_sub(va) / kernel_page::SIZE
        };
        // Number of pages we're aiming to fault. If a range > 1 page is supplied, it is assumed the
        // user knows the appropriate range, so opportunistic pages will not be added.
        let num_fault_pages = if additional_pages == 0 {
            min(min(Self::PAGE_FAULT_MAX_OPTIMISTIC_PAGES, num_valid_pages), calc_pt_pages(va))
        } else {
            num_required_pages
        };

        // Opportunistic pages are not considered in `currently_faulting` optimization, as it is not
        // guaranteed the mappings will be updated.
        let currently_faulting_len = (num_required_pages * kernel_page::SIZE) as u64;
        let fault = |currently_faulting: &CurrentlyFaulting<'_>,
                     token: &mut LockToken<'_, VmObjectLockClass>| {
            // SAFETY: The object lock is held until `coalescer` is dropped. This mapping's aspace
            // is a user or guest-physical aspace.
            let mut coalescer = unsafe {
                VmMappingCoalescer::<COALESCER_SIZE>::new(
                    self,
                    token,
                    va,
                    range.mmu_flags,
                    ExistingEntryAction::Upgrade,
                )
            };

            if let Some(paged) = object.as_paged_object() {
                let Some(mut deferred) = deferred else {
                    unreachable!("paged faults take DeferredOps");
                };
                // fault in or grab existing pages.
                let cursor_size = (num_fault_pages * kernel_page::SIZE) as u64;
                // SAFETY: `token` is for the lock of `paged`. `vmo_offset` and `cursor_size` are
                // page-aligned, and `cursor_size` is non-zero. Not established here: that the cow
                // pages of `paged` are alive and not hidden, and the conditions for the cursor to
                // acquire the locks of their ancestors. `VmCowPages::get_lookup_cursor_locked`
                // only `debug_assert!`s the first.
                let cursor =
                    unsafe { paged.get_lookup_cursor_locked(token, vmo_offset, cursor_size) };
                stack_try_pin_init!(let cursor = cursor);
                let mut cursor = match cursor {
                    Ok(cursor) => cursor,
                    Err(status) => {
                        hint::cold_path();
                        return (Err(status), coalescer.total_mapped() as u32);
                    }
                };
                // Do not consider pages touched when mapping in, if they are actually touched they
                // will get an accessed bit set in the hardware.
                cursor.as_mut().disable_mark_accessed();

                // Fault requested pages.
                let mut offset = 0;
                while offset < num_required_pages * kernel_page::SIZE {
                    let num_curr_pages = num_required_pages - (offset / kernel_page::SIZE);
                    // SAFETY: `deferred` was made for the VMO that `cursor` was made for,
                    // `num_curr_pages` is non-zero and at most the number of pages left in the
                    // range of `cursor`, and `page_request` does not hold an active request. Per
                    // `# Safety` no reference into the page list of that VMO is live across this
                    // function and it is not called from a callback of a raw traversal of it; this
                    // function runs no such traversal and holds no reference into the page list
                    // itself.
                    let result = unsafe {
                        cursor.as_mut().require_page(
                            write,
                            num_curr_pages as u64,
                            deferred.as_mut(),
                            page_request,
                            Some(currently_faulting),
                        )
                    };
                    let result = match result {
                        Ok(result) => result,
                        Err(status) => {
                            hint::cold_path();
                            let _ = coalescer.flush();
                            return (Err(status), coalescer.total_mapped() as u32);
                        }
                    };

                    debug_assert!(!write || result.writable);

                    // We looked up in order to write. Mark as modified. Only need to do this once.
                    if write && offset == 0 {
                        // SAFETY: `cursor` was created for `paged`, so `cursor.as_mut().token_mut()`
                        // witnesses ownership of `paged`'s own VMO lock, and `mark_modified_locked`
                        // does not change the page lists, parent links, parent limits, or sizes of
                        // the VMO hierarchy of `cursor`, or acquire ancestor locks in that
                        // hierarchy.
                        unsafe {
                            paged.mark_modified_locked(cursor.as_mut().token_mut());
                        }
                    }

                    // If we read faulted, and lookup didn't say that this is always writable, then
                    // we map or modify the page without any write permissions. This ensures we will
                    // fault again if a write is attempted so we can potentially replace this page
                    // with a copy or a new one, or update the page's dirty state.
                    let writable = range.mmu_flags.write && (write || result.writable);

                    // SAFETY: The state of `result.page` is valid to inspect.
                    let paddr = unsafe { result.page.paddr() };
                    // SAFETY: `paddr` is valid to map at `va + offset` until `coalescer` is
                    // dropped.
                    if let Err(status) =
                        unsafe { coalescer.append_or_adjust_mapping(va + offset, paddr, writable) }
                    {
                        hint::cold_path();
                        // Flush any existing pages in the coalescer.
                        let _ = coalescer.flush();
                        return (Err(status), coalescer.total_mapped() as u32);
                    }
                    offset += kernel_page::SIZE;
                }

                // Fault opportunistic pages. If a range is supplied, it is assumed the user knows
                // the appropriate range, so opportunistic pages will not be faulted.
                if additional_pages == 0 {
                    debug_assert!(num_fault_pages > 0);
                    // Check how much space the coalescer has for faulting additional pages.
                    let mut extra_pages =
                        coalescer.extra_page_capacity_from(va.wrapping_add(kernel_page::SIZE));
                    extra_pages = min(extra_pages, num_fault_pages - 1);

                    // Acquire any additional pages, but only if they already exist as the user has
                    // not attempted to use these pages yet.
                    if extra_pages > 0 {
                        let writable = coalescer.mmu_flags().write;
                        let slots = coalescer.next_page_slots();
                        // SAFETY: `extra_pages` is at most `N - coalescer.phys.len()`, which is the
                        // length of `slots` by the safety-usable invariants of `BoundedVec::len`
                        // and `BoundedVec::spare_capacity_mut`.
                        let slots = unsafe { slots.get_unchecked_mut(..extra_pages) };
                        // `slots` is non-empty, and its length is at most the number of pages left
                        // in the range of `cursor`.
                        let num_extra_pages = cursor.as_mut().if_exist_pages(writable, slots).len();
                        // SAFETY: `num_extra_pages` is at most the number of slots after the
                        // current count, and those slots are initialized with physical addresses
                        // that are valid to map at the virtual addresses that follow the current
                        // run until `coalescer` is dropped.
                        unsafe { coalescer.increment_count(num_extra_pages) };
                    }
                }
            }
            if let Some(phys) = object.as_physical_object() {
                // Already validated the size, and since physical VMOs are always allocated, and not
                // resizable, we know we can always retrieve the maximum number of pages without
                // failure.
                let phys_len = num_fault_pages * kernel_page::SIZE;
                let Ok(phys_base) =
                    phys.lookup_contiguous_locked(token, vmo_offset, phys_len as u64)
                else {
                    panic!("physical VMO range must be valid");
                };

                // Extrapolate the pages from the base address.
                let mut offset = 0;
                while offset < phys_len {
                    // SAFETY: `phys_base + offset` is valid to map at `va + offset` until
                    // `coalescer` is dropped.
                    if let Err(status) =
                        unsafe { coalescer.append(va + offset, PAddr(phys_base.0 + offset)) }
                    {
                        hint::cold_path();
                        return (Err(status), coalescer.total_mapped() as u32);
                    }
                    offset += kernel_page::SIZE;
                }
            }
            let status = coalescer.flush();
            if status.is_ok() {
                // Mapping has been successfully updated by us. Inform the faulting helper so that
                // it knows not to unmap the range instead.
                currently_faulting.mapping_updated();
            }
            (status, coalescer.total_mapped() as u32)
        };
        // SAFETY: `token` is for the lock of `object`, which this mapping maps. `vmo_offset` and
        // `currently_faulting_len` are page aligned, and the range is in the range of the VMO
        // that this mapping maps. `self.aspace()` is a user or guest-physical aspace, and until
        // this returns nothing relies on the pages that map the range, or on the rest of any
        // large page they partly cover, staying mapped, and no Rust reference into that memory is
        // live.
        unsafe { CurrentlyFaulting::scoped(self, token, vmo_offset, currently_faulting_len, fault) }
    }

    /// TODO(https://fxbug.dev/42106188): Informs the mapping that a write is going to be performed
    /// to the backing VMO, even if the VMO is not writable. This gives the mapping an opportunity
    /// to create a private clone of the VMO if necessary and use that to back a new mapping
    /// instead, providing a way to 'safely' perform the write. On success a `RefPtr` is returned
    /// either to the current mapping, or to a new mapping if one was created. If a new mapping was
    /// created then this mapping is no longer valid.
    pub fn force_writable(this: RefPtr<Self>) -> Result<RefPtr<VmMapping>, Status> {
        this.canary.assert();
        // The caller's `RefPtr` keeps us alive in case we drop the last one when removing from our
        // parent.
        let res = {
            ksync::lock!(let mut region_guard = this.region_lock().lock());
            ksync::lock!(let mut guard = this.lock().lock());
            let region_token = region_guard.as_mut().token_mut();
            let aspace_token = guard.as_mut().token_mut();
            (|| {
                if this.state_locked(aspace_token) != LifeCycleState::Alive {
                    hint::cold_path();
                    return Err(Status::BAD_STATE);
                }
                debug_assert!(this.parent_locked(aspace_token).is_some());

                // Never allow writes to the vdso.
                if this
                    .aspace()
                    .vdso_code_mapping_locked(aspace_token)
                    .is_some_and(|m| ptr::eq(m, RefPtr::as_ptr(&this)))
                {
                    hint::cold_path();
                    return Err(Status::ACCESS_DENIED);
                }
                // If we have already re-directed to a private clone then there is no need to do so
                // again.
                if this.private_clone {
                    return Ok(None);
                }
                // If the mapping is already possible to write to (even if disabled by current
                // protections), then writing is already safe.
                if this.is_valid_mapping_flags(ArchMmuFlags { write: true, ..Default::default() }) {
                    return Ok(None);
                }
                // A physical VMO cannot be cloned and so we cannot make this safe, just allow the
                // write.
                let object = this.live_object_locked(aspace_token);
                let Some(paged) = object.as_paged() else {
                    return Ok(None);
                };

                // Create a clone of our VMO that covers the size of our mapping.
                let writable;
                {
                    let clone = paged.create_clone(
                        Resizability::NonResizable,
                        SnapshotType::OnWrite,
                        this.object_offset(),
                        this.size() as u64,
                        true,
                    )?;
                    if this.flags() & flag::FAULT_BEYOND_STREAM_SIZE != 0 {
                        let original_stream_size =
                            paged.user_stream_size().expect("stream size must be set");
                        let stream_size_over_offset =
                            max(original_stream_size, this.object_offset()) - this.object_offset();
                        let stream_size_limited_by_map_size =
                            min(stream_size_over_offset, this.size() as u64);
                        let result = StreamSizeManager::create(stream_size_limited_by_map_size)?;
                        clone.set_user_stream_size(Some(result));
                    }
                    // TODO(https://fxbug.dev/503042881) Support a more efficient deep copy.
                    let mut protection_ranges = ProtectionRanges::new();
                    let mut cursor = this.rest_protection_ranges_locked(aspace_token).first();
                    // The source keys ascend, so each key sorts after the last one inserted and the
                    // cursor, which `insert_range_hint` moves to the new item, is a valid hint.
                    let mut dst = protection_ranges.last_mut();
                    while let Some((key, &value)) = cursor.get() {
                        dst.insert_range_hint(key, value)?;
                        cursor.move_next();
                    }

                    // SAFETY: An `Alive` mapping has a parent, which is a live `VmAddressRegion`.
                    let parent =
                        unsafe { this.parent_locked(aspace_token).unwrap_unchecked().as_ref() };
                    // We created the clone starting at our object offset in the old object, so that
                    // makes the equivalent start offset be 0 in the clone.
                    writable = Self::create_with_ranges(
                        parent,
                        true,
                        this.base().0,
                        this.size(),
                        this.flags(),
                        clone,
                        0,
                        this.first_region_arch_mmu_flags_locked(aspace_token),
                        || protection_ranges,
                        this.mergeable_locked(aspace_token),
                    )
                    .ok_or(Status::NO_MEMORY)?;
                    // First transfer any memory priority from the current mapping to the new
                    // mapping.
                    debug_assert!(writable.lock_is_held());
                    debug_assert!(writable.region_lock_is_held());
                    let priority = this.memory_priority_locked(aspace_token);
                    if priority != MemoryPriority::Default {
                        hint::cold_path();
                        writable.set_memory_priority_locked(aspace_token, priority);
                    }

                    let writable_object = RefPtr::as_ptr(writable.live_object_locked(aspace_token));
                    // SAFETY: `writable_object` comes from a `RefPtr`, so it is non-null, aligned
                    // and points to a live `VmObject`. `writable` holds that reference, which is
                    // only dropped with the aspace lock held, `aspace_token` holds the aspace lock
                    // until this block ends, and nothing in this block drops it.
                    let writable_object = unsafe { writable_object.as_ref_unchecked() };
                    ksync::lock!(let mut object_guard = writable_object.lock_ref().lock());
                    let object_token = object_guard.as_mut().token_mut();
                    // SAFETY: `object_token` witnesses `writable_object`'s own object lock.
                    // `writable` is pinned, as every `VmMapping` is, was just created, so it is
                    // not yet in `writable_object`'s mapping list, transitions to `Alive` below
                    // and will be unlinked via `remove_mapping_locked` before being destroyed.
                    if let Err(status) =
                        unsafe { writable_object.add_mapping_locked(object_token, &writable) }
                    {
                        hint::cold_path();
                        // SAFETY: `object_token` is the token of `object_guard`, which holds the
                        // object lock of `writable_object`, the `object` of `writable`.
                        // `object_guard` acquired that lock just above in this function, so this
                        // thread did not hold it before (the lock is not recursive) and no caller
                        // frame holds a reference or cursor into the page list. Between there and
                        // the call this function only passes `object_token` to
                        // `add_mapping_locked`, whose result is a `Result<(), Status>`, and holds
                        // no reference or cursor into a page list itself.
                        unsafe {
                            writable.set_memory_priority_locked_object(
                                aspace_token,
                                object_token,
                                MemoryPriority::Default,
                            );
                        }
                        return Err(status);
                    }

                    debug_assert!(parent.lock_is_held());
                    debug_assert!(parent.region_lock_is_held());
                    // SAFETY: `this` is a child of `parent` and is kept alive by another owning
                    // reference, `writable` is kept alive by its `RefPtr`, and `writable` has the
                    // same base as `this` and does not overlap with any other child of `parent`.
                    unsafe {
                        parent.replace_region(
                            region_token,
                            aspace_token,
                            &this,
                            writable.as_region_or_mapping(),
                        )
                    };
                    // SAFETY: `writable` is in `LifeCycleState::NotReady` and in the subregions of
                    // its parent, `parent`, which is a live `VmAddressRegion`, and `object_token`
                    // witnesses exclusive ownership of `writable`'s backing VMO's own object lock.
                    unsafe {
                        writable.activate_no_insert_locked(region_token, aspace_token, object_token)
                    };
                }
                // Now acquire the original object lock and destroy ourself.
                {
                    // Keep a `RefPtr` to the object so we know our lock remains valid.
                    let object = this.live_object_locked(aspace_token).clone();
                    ksync::lock!(let mut object_guard = object.lock_ref().lock());
                    // SAFETY: `this` is `Alive` and no longer in the subregions of its parent, and
                    // `object_guard` is for the object lock of its `object`. `object_guard`
                    // acquired that lock just above in this function, so this thread did not hold
                    // it before (the lock is not recursive) and no caller frame holds a reference
                    // or cursor into the page list. This function passes the token to nothing
                    // before this call and holds no such reference or cursor itself.
                    let status = unsafe {
                        Self::destroy_locked_object(
                            &this,
                            region_token,
                            aspace_token,
                            object_guard.as_mut().token_mut(),
                            DestroyUnmap::Yes,
                            DestroyRemoveFromParent::No,
                        )
                    };
                    assert!(status.is_ok());
                }
                Ok(Some(writable))
            })()
        };
        match res {
            Ok(writable) => Ok(writable.unwrap_or(this)),
            Err(status) => {
                hint::cold_path();
                Err(status)
            }
        }
    }
}

/// Ensure the `object` type is exactly the form we expect so that whether it is paged is
/// calculated correctly.
///
/// # Safety
///
/// - `as_paged_object` and `as_physical_object` return `None` or `self`.
/// - `VmObjectInterface::size_locked` returns the VMO's actual size while its lock is held, as
///   `page_fault_locked_object` uses it to bound page lookups and physical mappings.
unsafe trait PageFaultObject: VmObjectInterface {
    fn as_paged_object(&self) -> Option<&VmObjectPaged>;
    fn as_physical_object(&self) -> Option<&VmObjectPhysical>;
}

// SAFETY: `as_paged_object` returns `self` and `as_physical_object` returns `None`.
// `size_locked` computes the size from `self.cow_pages.size_locked(token)` bounded by
// `self.cow_range.len`, which is the VMO's actual size while the lock is held.
unsafe impl PageFaultObject for VmObjectPaged {
    #[inline(always)]
    fn as_paged_object(&self) -> Option<&VmObjectPaged> {
        Some(self)
    }
    #[inline(always)]
    fn as_physical_object(&self) -> Option<&VmObjectPhysical> {
        None
    }
}

// SAFETY: `as_paged_object` returns `None` and `as_physical_object` returns `self`.
// `size_locked` returns the immutable size of the physical range backing the VMO.
unsafe impl PageFaultObject for VmObjectPhysical {
    #[inline(always)]
    fn as_paged_object(&self) -> Option<&VmObjectPaged> {
        None
    }
    #[inline(always)]
    fn as_physical_object(&self) -> Option<&VmObjectPhysical> {
        Some(self)
    }
}

/// Helper struct for managing the logic of skipping certain unmap operations for in-progress
/// faults.
///
/// This is expected to be stack allocated under the object lock and the object lock must not be
/// dropped over its lifetime.
///
/// Creating this object creates a contract where the caller will either update the mapping for this
/// location and call `mapping_updated`, or this object will automatically unmap the location if
/// necessary.
///
/// An unmap is only skipped if it is part of a `RangeChange::UnmapZeroPage` for this
/// `CurrentlyFaulting` and is for its mapping.
#[repr(C)]
pub(in crate::vm) struct CurrentlyFaulting<'a> {
    /// Reference back to the original mapping.
    mapping: &'a VmMapping,
    /// The offset, in object space, of the page fault.
    object_offset: u64,
    len: u64,
    state: Cell<CurrentlyFaultingState>,
}

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum CurrentlyFaultingState {
    NoUnmapNeeded,
    UnmapSkipped,
    Completed,
}

impl<'a> CurrentlyFaulting<'a> {
    /// # Safety
    ///
    /// `token` is for the lock of the VMO that `mapping` maps, and the aspace of `mapping` is a
    /// user or guest-physical aspace. `object_offset` and `len` are page aligned,
    /// `[object_offset, object_offset + len)` is in the range of that VMO that `mapping` maps, and
    /// until this returns nothing may access the pages that map the range in `mapping`, or the
    /// rest of any large page they partly cover, in a way that relies on them staying mapped, and
    /// no Rust reference into that memory may be live.
    unsafe fn scoped<'t, R>(
        mapping: &'a VmMapping,
        token: &mut LockToken<'t, VmObjectLockClass>,
        object_offset: u64,
        len: u64,
        f: impl FnOnce(&CurrentlyFaulting<'a>, &mut LockToken<'t, VmObjectLockClass>) -> R,
    ) -> R {
        let currently_faulting = Self {
            mapping,
            object_offset,
            len,
            state: Cell::new(CurrentlyFaultingState::NoUnmapNeeded),
        };
        let result = f(&currently_faulting, token);
        // If the caller did not call `mapping_updated`, and an unmap was skipped, then we must
        // unmap the range ourselves. We only do the unmap here if a prior unmap was skipped to
        // avoid needless unmaps due to transient errors such as needing to wait on a page request.
        if currently_faulting.state.get() == CurrentlyFaultingState::UnmapSkipped {
            // SAFETY: Per `# Safety`, `token` is for the lock of the VMO that `mapping` maps, and
            // the aspace of `mapping` is a user or guest-physical aspace. `object_offset` and
            // `len` are page aligned, `[object_offset, object_offset + len)` is in the range of
            // that VMO that `mapping` maps, and nothing relies on the pages that map that range in
            // `mapping`, or on the rest of any large page they partly cover, staying mapped, and
            // no Rust reference into that memory is live.
            unsafe { currently_faulting.unmap_skipped(token) };
        }
        result
    }

    /// Called to say that the given range of the VMO needs to be unmapped from `mapping`. This
    /// returns true if updating the range will be handled by the faulting thread and that the
    /// unmap can therefore be skipped. Returns false if the caller should unmap themselves.
    pub(in crate::vm) fn skip_unmap(
        &self,
        mapping: &VmMapping,
        object_offset: u64,
        len: u64,
    ) -> bool {
        // Offsets are in the VMO, which other mappings can map as well, and the faulting thread
        // only updates its own.
        if !ptr::eq(self.mapping, mapping) {
            return false;
        }
        debug_assert!(self.state.get() != CurrentlyFaultingState::Completed);
        if range_check::intersects_offset_len(object_offset, len, self.object_offset, self.len) {
            self.state.set(CurrentlyFaultingState::UnmapSkipped);
            return true;
        }
        false
    }

    /// Called to indicate that the mapping for the fault location has been updated successfully.
    /// This acts to cancel the unmap that would otherwise happen when this object goes out of
    /// scope.
    fn mapping_updated(&self) {
        self.state.set(CurrentlyFaultingState::Completed);
    }

    /// # Safety
    ///
    /// `token` is for the lock of the VMO that `self.mapping` maps, and the aspace of
    /// `self.mapping` is a user or guest-physical aspace. `self.object_offset` and `self.len` are
    /// page aligned, `[self.object_offset, self.object_offset + self.len)` is in the range of that
    /// VMO that `self.mapping` maps, and nothing may access the pages that map that range in
    /// `self.mapping`, or the rest of any large page they partly cover, in a way that relies on
    /// them staying mapped, and no Rust reference into that memory may be live.
    #[cold]
    #[inline(never)]
    unsafe fn unmap_skipped(&self, token: &LockToken<'_, VmObjectLockClass>) {
        let (base, new_len) =
            self.mapping.object_range_to_vaddr_range(token, self.object_offset, self.len).unwrap();
        assert!(new_len == self.len);
        let aspace = self.mapping.aspace();
        // SAFETY: `aspace` is a user or guest-physical aspace, and the lock of the VMO that
        // `self.mapping` maps is held, so that the mapping is still in `aspace`.
        // `[base, base + new_len)` maps the range of the VMO given to `scoped` in `self.mapping`
        // and lies within `aspace`, nothing relies on it, or on the rest of any large page it
        // partly covers, staying mapped, and no Rust reference into that memory is live.
        let status = unsafe {
            aspace.arch_aspace().unmap(
                base.0,
                new_len as usize / kernel_page::SIZE,
                aspace.enlarge_arch_unmap(),
            )
        };
        assert!(status.is_ok());
    }
}

/// Helper struct for batch-installing mappings into the arch aspace. The mapping's object lock
/// must be held over the entirety of the lifetime of this object, without ever being released.
struct VmMappingCoalescer<'a, const N: usize> {
    mapping: &'a VmMapping,
    /// # Safety
    ///
    /// Each `phys[i]` is valid to map at `base + i * kernel_page::SIZE` until `self` is dropped.
    phys: BoundedVec<PAddr, N>,
    base: usize,
    total_mapped: usize,
    mmu_flags: ArchMmuFlags,
    // Safety invariant: not `Upgrade` if `mapping`'s aspace is a kernel aspace.
    existing_entry_action: ExistingEntryAction,
}

impl<'a, const N: usize> VmMappingCoalescer<'a, N> {
    /// # Safety
    ///
    /// The object lock of `mapping` is held until the returned value is dropped.
    /// `existing_entry_action` is not `Upgrade` if `mapping`'s aspace is a kernel aspace.
    #[inline(always)]
    unsafe fn new(
        mapping: &'a VmMapping,
        _object_token: &LockToken<'_, VmObjectLockClass>,
        base: usize,
        mmu_flags: ArchMmuFlags,
        existing_entry_action: ExistingEntryAction,
    ) -> Self {
        const { assert!(N > 0) };
        // Mapping is only valid if there is at least some access in the flags.
        debug_assert!(mmu_flags.has_access());
        Self {
            mapping,
            // `phys` is empty.
            phys: BoundedVec::new(),
            base,
            total_mapped: 0,
            mmu_flags,
            existing_entry_action,
        }
    }

    /// Add a page to the mapping run.
    ///
    /// # Safety
    ///
    /// `paddr` is valid to map at `vaddr` until `self` is dropped.
    #[inline(always)]
    unsafe fn append(&mut self, vaddr: usize, paddr: PAddr) -> Result<(), Status> {
        // If this isn't the expected vaddr, flush the run we have first.
        if !self.can_append(vaddr) {
            self.flush()?;
            self.base = vaddr;
        }
        // SAFETY: Either `can_append` held, so `phys` is not full and `phys.len() < N` by the
        // safety-usable invariant of `BoundedVec::is_full`, or `flush` returned `Ok`, so
        // `phys.len()` is 0 by the safety-usable invariants of `BoundedVec::is_empty` and
        // `BoundedVec::clear`, and `N > 0`.
        // `vaddr` is `base + phys.len() * kernel_page::SIZE`, and the caller guarantees `paddr` is
        // valid to map there.
        unsafe { self.phys.push_unchecked(paddr) };
        Ok(())
    }

    /// Add a page to the mapping run, mapped writable if `writable` is set. The other flags are
    /// those passed to `new`.
    ///
    /// # Safety
    ///
    /// `paddr` is valid to map at `vaddr` until `self` is dropped.
    #[inline(always)]
    unsafe fn append_or_adjust_mapping(
        &mut self,
        vaddr: usize,
        paddr: PAddr,
        writable: bool,
    ) -> Result<(), Status> {
        // If this isn't the expected vaddr or mmu_flags have changed, flush the run we have first.
        if !(self.can_append(vaddr) && writable == self.mmu_flags.write) {
            self.flush()?;
            self.base = vaddr;
            self.mmu_flags.write = writable;
        }

        // SAFETY: Either `can_append` held, so `phys` is not full and `phys.len() < N` by the
        // safety-usable invariant of `BoundedVec::is_full`, or `flush` returned `Ok`, so
        // `phys.len()` is 0 by the safety-usable invariants of `BoundedVec::is_empty` and
        // `BoundedVec::clear`, and `N > 0`.
        // `vaddr` is `base + phys.len() * kernel_page::SIZE`, and the caller guarantees `paddr` is
        // valid to map there.
        unsafe { self.phys.push_unchecked(paddr) };
        Ok(())
    }

    /// How much space remains in the `phys` array, starting from `vaddr`, that can be used to
    /// opportunistically map additional pages.
    fn extra_page_capacity_from(&self, vaddr: usize) -> usize {
        // vaddr must be appendable & the coalescer can't be empty.
        if self.can_append(vaddr) && !self.phys.is_empty() { N - self.phys.len() } else { 0 }
    }

    // Functions for the user to manually populate the remaining `phys` slots and advance the page
    // count.

    /// Returns the remaining slots in `self.phys` after the current count.
    fn next_page_slots(&mut self) -> &mut [MaybeUninit<PAddr>] {
        self.phys.spare_capacity_mut()
    }

    fn mmu_flags(&self) -> ArchMmuFlags {
        self.mmu_flags
    }

    /// # Safety
    ///
    /// `i` is at most `N` minus the current count, and the `i` slots after the current count are
    /// initialized with physical addresses that are valid to map at the virtual addresses that
    /// follow the current run until `self` is dropped.
    unsafe fn increment_count(&mut self, i: usize) {
        // SAFETY: The caller guarantees that `i` is at most `N - self.phys.len()` and that the
        // first `i` slots of `next_page_slots()` are initialized.
        // Slot `j` of the run maps at `base + j * kernel_page::SIZE`. `next_page_slots()` is
        // `self.phys.spare_capacity_mut()`, which by its safety-usable invariant is the slots
        // `self.phys.len()..N` in order, and the caller guarantees that each new slot holds an
        // address valid to map at its place in the run.
        unsafe { self.phys.set_len(self.phys.len() + i) };
    }

    /// Submit any outstanding mappings to the MMU.
    #[inline(always)]
    fn flush(&mut self) -> Result<(), Status> {
        // Bit layout of `mmu_flags` in the "map_page" trace event. The low two bits are the cache
        // policy. Do not change these values.
        const PERM_USER: u32 = 1 << 2;
        const PERM_READ: u32 = 1 << 3;
        const PERM_WRITE: u32 = 1 << 4;
        const PERM_EXECUTE: u32 = 1 << 5;
        const NS: u32 = 1 << 6;

        // Out of line so that each caller of `flush` does not get its own copy of the non-empty
        // case.
        #[inline(never)]
        fn flush_non_empty<const N: usize>(
            this: &mut VmMappingCoalescer<'_, N>,
        ) -> Result<(), Status> {
            vm_ktrace_duration!(
                2,
                "map_page",
                "va" => ArgValue::Pointer(this.base),
                "count" => this.phys.len() as u64,
                "mmu_flags" => this.mmu_flags.cache.to_zx_cache_policy()
                    | if this.mmu_flags.user { PERM_USER } else { 0 }
                    | if this.mmu_flags.read { PERM_READ } else { 0 }
                    | if this.mmu_flags.write { PERM_WRITE } else { 0 }
                    | if this.mmu_flags.execute { PERM_EXECUTE } else { 0 }
                    | if this.mmu_flags.non_secure { NS } else { 0 },
            );

            let phys: &[PAddr] = &this.phys;

            // Assert that we're not accidentally mapping the zero page writable. Unless called from
            // a kernel aspace, as the zero page can be mapped writable from the kernel aspace.
            debug_assert!(
                !this.mmu_flags.write
                    || !phys.contains(&vm_get_zero_page_paddr())
                    || !this.mapping.aspace().is_user()
            );

            // The caller likely overwrote the previous contents of the new pages before supplying
            // them to this `VmMappingCoalescer`. It's important that these writes are observed
            // before the page table entries corresponding to these pages are written out.
            // Otherwise, there is a risk of leaking the previous content.
            //
            // This site needs special synchronization; other sites guarantee this order by at
            // least releasing and acquiring the object lock between manipulating the new pages and
            // modifying mappings. See https://fxrev.dev/517176302.
            store_memory_barrier();

            // SAFETY: `this.mapping`'s arch aspace is initialized and non-unified. `phys` holds the
            // elements of `this.phys` in order by the safety-usable invariant of
            // `BoundedVec::deref`, so each `phys[i]` is valid to map at
            // `base + i * kernel_page::SIZE`. `existing_entry_action` is not `Upgrade` if
            // `this.mapping`'s aspace is a kernel aspace.
            let ret = unsafe {
                this.mapping.aspace().arch_aspace().map(
                    this.base,
                    phys,
                    this.mmu_flags,
                    this.existing_entry_action,
                )
            };
            if let Err(status) = ret {
                hint::cold_path();
                trace_map_error(status, this.phys.len(), this.base);
            }
            this.base = this.base.wrapping_add(this.phys.len() * kernel_page::SIZE);
            this.total_mapped += this.phys.len();
            ret
        }

        if self.phys.is_empty() {
            return Ok(());
        }
        let ret = flush_non_empty(self);
        // Clear `phys` here in the `#[inline(always)]` wrapper rather than inside
        // `#[inline(never)] fn flush_non_empty` so callers see `self.phys.len() == 0` after
        // `flush()` returns (for `push_unchecked` in `append` and the empty check in `Drop`)
        // without reloading the length across the out-of-line call.
        self.phys.clear();
        ret
    }

    fn total_mapped(&self) -> usize {
        self.total_mapped
    }

    /// Drop the current outstanding mappings without sending them to the MMU.
    fn drop_outstanding(&mut self) {
        // `phys` is empty.
        self.phys.clear();
    }

    /// `vaddr` can be appended if it's the next free slot and the coalescer isn't full.
    #[inline(always)]
    fn can_append(&self, vaddr: usize) -> bool {
        !self.phys.is_full() && vaddr == self.base.wrapping_add(self.phys.len() * kernel_page::SIZE)
    }
}

/// Prints the error of a failed `map` in `VmMappingCoalescer::flush`, out of line so that its
/// format arguments do not take stack space in `flush`, which is on the page fault path.
#[cold]
#[inline(never)]
fn trace_map_error(status: Status, count: usize, base: usize) {
    tracef!("error {} mapping {} pages starting at va {:#x}\n", status.into_raw(), count, base);
}

impl<const N: usize> Drop for VmMappingCoalescer<'_, N> {
    fn drop(&mut self) {
        // Make sure no outstanding mappings.
        debug_assert!(self.phys.is_empty());
    }
}

/// Kernel unit tests for `VmMapping`.
#[cfg(ktest)]
#[unittest::suite(name = "vm_mapping_tests")]
mod tests {
    use super::CurrentlyFaulting;
    use crate::ksync_kernel::CriticalMutexOrderedPolicy;
    use crate::vm::arch_vm_aspace::ArchMmuFlags;
    use crate::vm::fault::flag as pf_flag;
    use crate::vm::page_source::MultiPageRequest;
    use crate::vm::pmm::ALLOC_FLAG_ANY;
    use crate::vm::scanner::AutoVmScannerDisable;
    use crate::vm::vm::vm_get_zero_page_paddr;
    use crate::vm::vm_aspace::{Type as AspaceType, VmAspace};
    use crate::vm::vm_object::{
        Resizability, SnapshotType, VmObject, VmObjectInterface, VmObjectLockClass,
    };
    use crate::vm::vm_object_paged::VmObjectPaged;
    use core::mem::DropGuard;
    use fbl::NameArray;
    use ksync::LockToken;
    use page::SIZE as PAGE_SIZE;
    use pin_init::{stack_pin_init, stack_try_pin_init};
    use unittest::{expect_err, expect_ok, expect_true, unwrap_ok, unwrap_some};
    use zx_status::Status;

    /// Tests that only the faulting mapping skips the zero page unmap, and is unmapped on failure.
    #[test]
    fn currently_faulting_zero_page_test() {
        let _scanner_disable = AutoVmScannerDisable::new();
        let fresh = VmObjectPaged::into_vm_object(unwrap_ok!(VmObjectPaged::create(
            ALLOC_FLAG_ANY,
            0,
            PAGE_SIZE as u64
        )));
        // A clone that sees the zero page through a marker in its hidden parent.
        let root = unwrap_ok!(VmObjectPaged::create(ALLOC_FLAG_ANY, 0, PAGE_SIZE as u64));
        unwrap_ok!(root.write(0, &0u32.to_ne_bytes()));
        let clone = unwrap_ok!(root.create_clone(
            Resizability::NonResizable,
            SnapshotType::Modified,
            0,
            PAGE_SIZE as u64,
            false,
        ));
        let hidden =
            unwrap_some!(root.debug_get_cow_pages().and_then(|cow| cow.debug_get_parent()));
        let zero_page = unwrap_some!(hidden.debug_get_page(0));
        // SAFETY: This test runs in blockable thread context with no locks or
        // `ChainLockTransaction` held.
        expect_true!(unsafe { hidden.dedup_zero_page(zero_page, 0) });
        expect_true!(hidden.debug_is_marker(0));
        let (reference, _) =
            unwrap_ok!(clone.create_child_reference(Resizability::NonResizable, 0, 0, false));

        // What the faulting mapping and the other mapping map. In the second case the fault forks
        // a marker, and a range change reaches the faulting mapping through a reference.
        for (faulting_vmo, other_vmo) in [(fresh.clone(), fresh), (reference, clone)] {
            let paged = unwrap_some!(VmObject::downcast_paged(faulting_vmo.clone()));
            let user = DropGuard::new(
                unwrap_some!(VmAspace::create(
                    AspaceType::User,
                    &const { NameArray::from_bytes(b"vmm_cur_fault") }
                )),
                |aspace| {
                    let _ = aspace.destroy();
                },
            );
            let rw_flags =
                ArchMmuFlags { user: true, read: true, write: true, ..Default::default() };
            let faulting =
                unwrap_ok!(unwrap_some!(user.root_vmar()).create_vm_mapping_no_overwrite(
                    0,
                    PAGE_SIZE,
                    0,
                    0,
                    faulting_vmo.clone(),
                    0,
                    rw_flags,
                ));
            let other = unwrap_ok!(
                unwrap_some!(user.root_vmar())
                    .create_vm_mapping_no_overwrite(0, PAGE_SIZE, 0, 0, other_vmo, 0, rw_flags)
            );

            // Map the shared zero page into both mappings with a read fault.
            for base in [faulting.base, other.base] {
                // SAFETY: `user` is an unused user aspace, and this kernel unittest runs on an
                // initialized `Thread` in blockable thread context (`!blocking_disallowed()`) with
                // interrupts enabled, no locks or `ChainLockTransaction` held, and no aliasing
                // references to any installed `DeferredDeleteScope`.
                expect_ok!(unsafe { user.soft_fault(base, pf_flag::USER) });
                let (paddr, _) = unwrap_ok!(user.arch_aspace().query(base));
                expect_true!(paddr == vm_get_zero_page_paddr());
            }

            // Do what a write fault on `faulting` does up to the point where it has its page, and
            // then let it fail: the mapping is not updated and `mapping_updated` is not called.
            let (writable, faulting_query, other_query) = {
                stack_pin_init!(let page_request = MultiPageRequest::new());
                stack_pin_init!(let deferred = paged.make_deferred_ops());
                ksync::lock!(let mut guard = paged
                    .lock_ref()
                    .lock_policy_with::<CriticalMutexOrderedPolicy>(paged.lock_order() as usize));
                let token = guard.as_mut().token_mut();
                let fault =
                    |currently_faulting: &CurrentlyFaulting<'_>,
                     token: &mut LockToken<'_, VmObjectLockClass>| {
                        let writable = {
                            // SAFETY: `token` is for the lock of `paged`, whose cow pages are
                            // alive and not hidden. The range is page aligned and not empty.
                            let cursor = unsafe {
                                paged.get_lookup_cursor_locked(token, 0, PAGE_SIZE as u64)
                            };
                            stack_try_pin_init!(let cursor = cursor);
                            match cursor {
                                Ok(mut cursor) => {
                                    // SAFETY: `deferred` was made for `paged`, the cursor has one
                                    // page left, and `page_request` does not hold an active
                                    // request. No reference into the page list of `paged` is live,
                                    // and no traversal of it is running.
                                    let result = unsafe {
                                        cursor.as_mut().require_page(
                                            true,
                                            1,
                                            deferred.as_mut(),
                                            page_request.as_ref(),
                                            Some(currently_faulting),
                                        )
                                    };
                                    result.map(|result| result.writable)
                                }
                                Err(status) => Err(status),
                            }
                        };
                        (
                            writable,
                            user.arch_aspace().query(faulting.base),
                            user.arch_aspace().query(other.base),
                        )
                    };
                // SAFETY: The range is page aligned and is the page that `faulting` maps. `token`
                // is for the lock of the VMO that it maps. `user` is an unused user aspace, so that
                // nothing relies on the page staying mapped and no Rust reference into it is live.
                unsafe {
                    CurrentlyFaulting::scoped(&faulting.mapping, token, 0, PAGE_SIZE as u64, fault)
                }
            };

            // The zero page was forked for the write.
            expect_true!(unwrap_ok!(writable));
            // While the fault was in progress, its own mapping still had the zero page, as the
            // unmap was skipped there, and the other mapping of the page was unmapped.
            let (paddr, _) = unwrap_ok!(faulting_query);
            expect_true!(paddr == vm_get_zero_page_paddr());
            expect_err!(other_query.map(|_| ()), Status::NOT_FOUND);
            // The fault did not update its mapping, so the skipped unmap was done when it ended.
            expect_err!(user.arch_aspace().query(faulting.base).map(|_| ()), Status::NOT_FOUND);

            expect_ok!(DropGuard::dismiss(user).destroy());
        }
    }
}
