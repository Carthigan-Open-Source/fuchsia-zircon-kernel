// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::arch_vm_aspace::{
    ARCH_MMU_FLAG_CACHE_MASK, ARCH_MMU_FLAG_CACHED, ARCH_MMU_FLAG_INVALID,
    ARCH_MMU_FLAG_PERM_EXECUTE, ARCH_MMU_FLAG_PERM_READ, ARCH_MMU_FLAG_PERM_RWX_MASK,
    ARCH_MMU_FLAG_PERM_WRITE, ARCH_MMU_FLAG_UNCACHED, ARCH_MMU_FLAG_UNCACHED_DEVICE,
    ARCH_MMU_FLAG_WRITE_COMBINING, ARCH_UNMAP_OPTION_ENLARGE, ARCH_UNMAP_OPTION_NONE, ArchMmuFlags,
};
use super::attribution::AttributionCounts;
use super::pmm;
use super::vm::KERNEL_HEAP_VMAR;
use super::vm_address_region_enumerator::{
    MappingsOnly, VmAddressRegionEnumerator, VmarsAndMappings,
};
use super::vm_address_region_observer::{State, VmAddressRegionObserver};
use super::vm_aspace::{
    KERNEL_ROOT_VMAR, VmAspace, VmAspaceLockClass, VmAspaceMutex, VmAspaceRegionLockClass,
    VmAspaceRegionMutex,
};
use super::vm_mapping::{Mergeable, VmMapping};
use super::vm_object::{EvictionHint, VmObject, VmObjectInterface, VmObjectLockClass};
use super::vm_object_paged::VmObjectPaged;
use crate::arch_rs::curr_cpu_num;
use crate::btree::{self, GlobalSlabAllocator, LeafAction, SubtreeAction};
use crate::counters::define_kcounter;
use crate::crypto::Prng;
use crate::kernel::align::is_rounded;
use crate::kernel::mp::{cpu_num_to_mask, get_online_mask};
use crate::kernel::types::VAddr;
use crate::ksync_kernel::TrackedCriticalMutex;
use crate::user_copy::UserInOutPtr;
use crate::userabi::vdso::VDso;
use ::page as kernel_page;
use core::alloc::Layout;
use core::cell::UnsafeCell;
use core::hint;
use core::marker::{PhantomData, PhantomPinned};
use core::mem::{self, ManuallyDrop, MaybeUninit, offset_of};
use core::ops::Deref;
use core::pin::Pin;
use core::ptr::{self, NonNull};
use debug::{ltracef, ltracef_level};
use fbl::{Canary, HasRefCount, NameArray, Recyclable, RefCounted, RefPtr, UninitRecyclable};
use kalloc::{AllocError, Allocator, DefaultAllocator};
use kprint::kprint;
use ksync::{KCell, KMutexGuard, LockToken};
use pin_init::{PinInit, cast_pin_init, pin_data, pin_init, pinned_drop};
use vm_constants_rs as constants;
use zx_status::Status;
use zx_types::{
    ZX_CACHE_POLICY_UNCACHED, ZX_CACHE_POLICY_UNCACHED_DEVICE, ZX_CACHE_POLICY_WRITE_COMBINING,
    ZX_MAX_NAME_LEN,
};

const LOCAL_TRACE: u32 = 0;

// Number of attempted address range mapping, regardless of arguments.
define_kcounter!(VM_REGION_MAP_ALL_ATTEMPT, "vm.region.map.all.attempt", Sum);
// Number of successful address range mapping.
define_kcounter!(VM_REGION_MAP_ALL_SUCCESS, "vm.region.map.all.success", Sum);
// Number of attempted mapping at a specified address.
define_kcounter!(VM_REGION_MAP_SPECIFIC_ATTEMPT, "vm.region.map.specific.attempt", Sum);
// Number of successful mapping at a specified address.
define_kcounter!(VM_REGION_MAP_SPECIFIC_SUCCESS, "vm.region.map.specific.success", Sum);
// Number of attempted address range mapping with a requested upper limit.
define_kcounter!(VM_REGION_MAP_UPPER_BOUND_ATTEMPT, "vm.region.map.upper_bound.attempt", Sum);
// Number of successful address range mapping with a requested upper limit.
define_kcounter!(VM_REGION_MAP_UPPER_BOUND_SUCCESS, "vm.region.map.upper_bound.success", Sum);

pub mod flag {
    use vm_address_region_bindings as bindings;

    /// When randomly allocating subregions, reduce sprawl by placing allocations near each other.
    pub const COMPACT: u32 = bindings::VMAR_FLAG_COMPACT;
    /// Request that the new region be at the specified offset in its parent region.
    pub const SPECIFIC: u32 = bindings::VMAR_FLAG_SPECIFIC;
    /// Like `VMAR_FLAG_SPECIFIC`, but permits overwriting existing mappings.
    pub const SPECIFIC_OVERWRITE: u32 = bindings::VMAR_FLAG_SPECIFIC_OVERWRITE;
    /// Allow `VmMappings` to be created inside the new region with the `SPECIFIC` or
    /// `OFFSET_IS_UPPER_LIMIT` flag.
    pub const CAN_MAP_SPECIFIC: u32 = bindings::VMAR_FLAG_CAN_MAP_SPECIFIC;
    /// Allow `VmMappings` to be created inside the region with read permissions.
    pub const CAN_MAP_READ: u32 = bindings::VMAR_FLAG_CAN_MAP_READ;
    /// Allow `VmMappings` to be created inside the region with write permissions.
    pub const CAN_MAP_WRITE: u32 = bindings::VMAR_FLAG_CAN_MAP_WRITE;
    /// Allow `VmMappings` to be created inside the region with execute permissions.
    pub const CAN_MAP_EXECUTE: u32 = bindings::VMAR_FLAG_CAN_MAP_EXECUTE;
    /// Require that VMO backing the mapping is non-resizable.
    pub const REQUIRE_NON_RESIZABLE: u32 = bindings::VMAR_FLAG_REQUIRE_NON_RESIZABLE;
    /// Allow VMO backings that could result in faults.
    pub const ALLOW_FAULTS: u32 = bindings::VMAR_FLAG_ALLOW_FAULTS;
    /// Treat the offset as an upper limit when allocating a VMO or child VMAR.
    pub const OFFSET_IS_UPPER_LIMIT: u32 = bindings::VMAR_FLAG_OFFSET_IS_UPPER_LIMIT;
    /// Opt this VMAR out of certain debugging checks. This allows for kernel mappings that have a
    /// more dynamic management strategy, that the regular checks would otherwise spuriously trip
    /// on.
    pub const DEBUG_DYNAMIC_KERNEL_MAPPING: u32 = bindings::VMAR_FLAG_DEBUG_DYNAMIC_KERNEL_MAPPING;
    /// Memory accesses past the stream size rounded up to the page boundary will fault.
    pub const FAULT_BEYOND_STREAM_SIZE: u32 = bindings::VMAR_FLAG_FAULT_BEYOND_STREAM_SIZE;

    /// Mask of read, write, and execute permission flags.
    pub const CAN_RWX_FLAGS: u32 = bindings::VMAR_CAN_RWX_FLAGS;

    /// The flags a user mapping request may set on the mapping.
    pub const USER_MAPPING_FLAGS: u32 =
        SPECIFIC | SPECIFIC_OVERWRITE | OFFSET_IS_UPPER_LIMIT | FAULT_BEYOND_STREAM_SIZE;
}

/// Memory priorities that can be applied to VMARs and mappings to propagate to VMOs and page
/// tables.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryPriority {
    /// Default overcommit priority where reclamation is allowed.
    Default = 0,
    /// High priority prevents all reclamation.
    High = 1,
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LifeCycleState {
    /// Initial state: not yet in the address space layout, so no `destroy` is needed.
    NotReady = 0,
    /// Usual state: information is representative of the address space layout. Must be destroyed
    /// before the last reference is dropped.
    Alive = 1,
    /// Object is invalid.
    Dead = 2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VmAddressRegionOpChildren {
    Yes,
    No,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeOpType {
    Commit,
    Decommit,
    MapRange,
    Zero,
    DontNeed,
    AlwaysNeed,
    Prefetch,
}

/// Result of calling [`VmAddressRegion::create_vm_mapping`].
pub struct MapResult {
    /// The newly created mapping.
    pub mapping: RefPtr<VmMapping>,
    /// The virtual address of the mapping at creation time.
    pub base: usize,
}

/// The state shared by `VmAddressRegion` and `VmMapping`. Each stores it as its first field, at
/// offset 0.
///
/// Safety invariant: `is_mapping` is `true` exactly when this is the `common` field of a
/// `VmMapping`, and `false` exactly when it is the `common` field of a `VmAddressRegion`.
/// `RegionOrMappingCommon::recycle` and `VmAddressRegionOrMapping::from_raw` cast to the
/// containing type on it.
///
/// A `VmAddressRegion` or `VmMapping` is `NotReady` until it is added to the address space
/// layout, then `Alive` while it describes the virtual memory mappings of the address range it
/// represents in its parent `VmAspace`, and `Dead` once it is destroyed, when it has no meaning.
///
/// `ref_count` is atomic. `memory_priority` and `parent` are only accessed with the aspace lock
/// held, and `life_cycle` as its `# Safety` section states. The other fields are immutable after
/// construction.
#[repr(C)]
pub struct RegionOrMappingCommon {
    ref_count: RefCounted,
    canary: Canary<{ fbl::magic(b"VMRM") }>,
    is_mapping: bool,
    /// The current state of the region or mapping. If `LifeCycleState::Dead`, then all other
    /// fields are invalid.
    ///
    /// # Safety
    ///
    /// Read only with the aspace lock or the region lock held, or, for a `VmMapping`, with the
    /// object lock held. Written only with both the aspace lock and the region lock held, and for a
    /// `VmMapping` that has an `object` also with the object lock held, or before the region or
    /// mapping is shared.
    ///
    /// While this is `Alive`, a `Some` `parent` points to a live `VmAddressRegion` whose subregions
    /// contain this region or mapping, and a `VmMapping` has a `Some` `parent` and a `Some`
    /// `object`. Every child in the subregions of a `VmAddressRegion` is `Alive` and has that
    /// region as its `parent`. Once `Dead`, `parent` is `None` and a `VmMapping` has no `object`.
    /// Splitting, merging or replacing mappings may break this only while the region lock and the
    /// aspace lock stay held.
    life_cycle: UnsafeCell<LifeCycleState>,
    /// The priority of the region or mapping. This starts at `Default` and must be reset back to
    /// `Default` as part of the destroy path to ensure any propagation is undone correctly.
    memory_priority: KCell<MemoryPriority, VmAspaceLockClass>,
    /// The flags given at creation.
    flags: u32,
    /// The address and size within the containing address space.
    base: VAddr,
    size: usize,
    /// A pointer back to the address space this belongs to. The aspace's lock is used to serialize
    /// all modifications.
    aspace: RefPtr<VmAspace>,
    /// A pointer back to the parent region, or `None` if this is a root or has been destroyed.
    parent: KCell<Option<NonNull<VmAddressRegion>>, VmAspaceLockClass>,
}

::zr::static_assert!(cfg!(debug_assertions) == constants::kRefCountedAdoptionValidator);
zr::static_assert!(offset_of!(RegionOrMappingCommon, ref_count) == 0);

/// The aspace of a new root region, or the parent of a new child region or mapping.
pub enum RegionOwner<'a> {
    Root(&'a RefPtr<VmAspace>),
    Child(&'a VmAddressRegion),
}

impl HasRefCount for RegionOrMappingCommon {
    #[inline]
    fn ref_count(&self) -> &RefCounted {
        &self.ref_count
    }
}

// SAFETY: `RegionOrMappingCommon` is not tied to the thread that created it.
unsafe impl Send for RegionOrMappingCommon {}
// SAFETY: Shared access from several threads is sound for each field: `ref_count` is atomic;
// `memory_priority` and `parent` are `KCell`s accessed only with a token for the aspace lock of
// `aspace`, which is the same for every node of a tree (a child takes its parent's, it never
// changes, and `parent` only changes to `None`); `life_cycle` is accessed only as its `# Safety`
// section states; every other field is never mutated after construction.
unsafe impl Sync for RegionOrMappingCommon {}

impl RegionOrMappingCommon {
    /// # Safety
    ///
    /// The result is stored as the `common` field of a `VmMapping` if `is_mapping`, and of a
    /// `VmAddressRegion` otherwise.
    pub(super) unsafe fn new(
        base: usize,
        size: usize,
        flags: u32,
        owner: RegionOwner<'_>,
        is_mapping: bool,
    ) -> Self {
        // Taking `aspace` by reference tells the compiler that `aspace.clone()` leaves `*aspace`
        // unchanged, so it does not load the pointer again.
        fn build(
            base: usize,
            size: usize,
            flags: u32,
            aspace: &RefPtr<VmAspace>,
            parent: Option<NonNull<VmAddressRegion>>,
            is_mapping: bool,
        ) -> RegionOrMappingCommon {
            RegionOrMappingCommon {
                ref_count: RefCounted::new(),
                canary: Canary::new(),
                is_mapping,
                life_cycle: UnsafeCell::new(LifeCycleState::NotReady),
                memory_priority: KCell::new(MemoryPriority::Default),
                flags,
                base: VAddr(base),
                size,
                aspace: aspace.clone(),
                parent: KCell::new(parent),
            }
        }
        match owner {
            RegionOwner::Root(aspace) => build(base, size, flags, aspace, None, is_mapping),
            RegionOwner::Child(parent) => {
                build(base, size, flags, parent.aspace(), Some(NonNull::from(parent)), is_mapping)
            }
        }
    }

    // Accessors.
    #[inline]
    pub(super) fn common_canary(&self) -> &Canary<{ fbl::magic(b"VMRM") }> {
        &self.canary
    }

    #[inline]
    pub fn base(&self) -> VAddr {
        self.base
    }

    #[inline]
    pub fn size(&self) -> usize {
        self.size
    }

    #[inline]
    pub fn flags(&self) -> u32 {
        self.flags
    }

    #[inline]
    pub fn aspace(&self) -> &RefPtr<VmAspace> {
        &self.aspace
    }

    /// Returns whether this is the first field of a `VmMapping` rather than of a
    /// `VmAddressRegion`.
    #[inline]
    pub fn is_mapping(&self) -> bool {
        self.is_mapping
    }

    /// Returns the aspace lock of `aspace()`.
    #[inline]
    pub fn lock(&self) -> &VmAspaceMutex {
        self.aspace.lock()
    }

    /// Returns the region lock of `aspace()`.
    #[inline]
    pub fn region_lock(&self) -> &VmAspaceRegionMutex {
        self.aspace.region_lock()
    }

    pub(super) fn lock_is_held(&self) -> bool {
        self.lock().raw_mutex().is_held()
    }

    pub(super) fn region_lock_is_held(&self) -> bool {
        self.region_lock().raw_mutex().is_held()
    }

    pub fn is_in_range(&self, base: VAddr, size: usize) -> bool {
        let offset = base.0.wrapping_sub(self.base().0);
        base.0 >= self.base().0 && offset < self.size() && self.size() - offset >= size
    }

    /// Returns true if the instance is alive and reporting information that
    /// reflects the address space layout.
    pub fn is_alive_locked(&self, token: &LockToken<'_, VmAspaceLockClass>) -> bool {
        self.canary.assert();
        self.state_locked(token) == LifeCycleState::Alive
    }

    /// Check if the given `arch_mmu_flags` are allowed under this
    /// region's `flags()`
    pub(super) fn is_valid_mapping_flags(&self, arch_mmu_flags: ArchMmuFlags) -> bool {
        // Work out what flags we must support for these arch_mmu_flags
        let mut needed = 0;
        if (arch_mmu_flags & ARCH_MMU_FLAG_PERM_READ) != 0 {
            needed |= flag::CAN_MAP_READ;
        }
        if (arch_mmu_flags & ARCH_MMU_FLAG_PERM_WRITE) != 0 {
            needed |= flag::CAN_MAP_WRITE;
        }
        if (arch_mmu_flags & ARCH_MMU_FLAG_PERM_EXECUTE) != 0 {
            needed |= flag::CAN_MAP_EXECUTE;
        }
        // Mask out the actual relevant mappings flags we have.
        let actual =
            self.flags() & (flag::CAN_MAP_READ | flag::CAN_MAP_WRITE | flag::CAN_MAP_EXECUTE);
        // Validate that every `needed` occurs in `actual`
        (needed & actual) == needed
    }

    #[inline]
    pub(super) fn state_locked(&self, _token: &LockToken<'_, VmAspaceLockClass>) -> LifeCycleState {
        // SAFETY: The aspace lock is held.
        unsafe { *self.life_cycle.get() }
    }

    #[inline]
    fn state_locked_region(
        &self,
        _token: &LockToken<'_, VmAspaceRegionLockClass>,
    ) -> LifeCycleState {
        // SAFETY: The region lock is held.
        unsafe { *self.life_cycle.get() }
    }

    /// Returns true if the instance is in the `Dead` state. Exclusive access stands in for the
    /// locks.
    #[inline]
    pub(super) fn is_dead_mut(&mut self) -> bool {
        *self.life_cycle.get_mut() == LifeCycleState::Dead
    }

    #[inline]
    pub(super) fn memory_priority_locked(
        &self,
        token: &LockToken<'_, VmAspaceLockClass>,
    ) -> MemoryPriority {
        // SAFETY: The aspace lock is held.
        unsafe { *self.memory_priority.get(token) }
    }

    #[inline]
    pub(super) fn change_memory_priority_locked(
        &self,
        token: &mut LockToken<'_, VmAspaceLockClass>,
        priority: MemoryPriority,
    ) -> Option<i64> {
        if self.memory_priority_locked(token) == priority {
            return None;
        }
        let delta: i64 = if priority == MemoryPriority::High { 1 } else { -1 };
        // SAFETY: The aspace lock is held.
        *unsafe { self.memory_priority.get_mut(token) } = priority;
        self.aspace().change_high_priority_count_locked(token, delta);
        Some(delta)
    }

    #[inline]
    pub(super) fn parent_locked(
        &self,
        token: &LockToken<'_, VmAspaceLockClass>,
    ) -> Option<NonNull<VmAddressRegion>> {
        // SAFETY: The aspace lock is held.
        unsafe { *self.parent.get(token) }
    }

    /// # Safety
    ///
    /// The parent of `self`, if any, is a live `VmAddressRegion` for `'a`.
    #[inline]
    pub(super) unsafe fn parent_ref_locked<'a>(
        &'a self,
        token: &'a LockToken<'_, VmAspaceLockClass>,
    ) -> Option<&'a VmAddressRegion> {
        // SAFETY: The parent of `self`, if any, is a live `VmAddressRegion` for `'a`.
        self.parent_locked(token).map(|parent| unsafe { parent.as_ref() })
    }

    /// Transitions from `LifeCycleState::NotReady` to `LifeCycleState::Alive`.
    ///
    /// # Safety
    ///
    /// `self` is in `LifeCycleState::NotReady`, and either has no parent or is in the subregions
    /// of its parent, which is a live `VmAddressRegion`. For a `VmMapping`, its `object` is `Some`
    /// and the object lock is held.
    #[inline]
    unsafe fn set_alive_locked(
        &self,
        _region_token: &mut LockToken<'_, VmAspaceRegionLockClass>,
        _aspace_token: &mut LockToken<'_, VmAspaceLockClass>,
    ) {
        // SAFETY: The region lock and the aspace lock are held, and for a `VmMapping` also the
        // object lock.
        unsafe { *self.life_cycle.get() = LifeCycleState::Alive };
    }

    /// Transitions to `LifeCycleState::Dead` and clears the parent.
    ///
    /// # Safety
    ///
    /// `self` is not in the subregions of its parent. For a `VmAddressRegion`, its subregions are
    /// empty. For a `VmMapping`, its `object` is `None` and the object lock of the object it had is
    /// held.
    #[inline]
    pub(super) unsafe fn mark_dead_locked(
        &self,
        _region_token: &mut LockToken<'_, VmAspaceRegionLockClass>,
        aspace_token: &mut LockToken<'_, VmAspaceLockClass>,
    ) {
        // SAFETY: The aspace lock is held.
        *unsafe { self.parent.get_mut(aspace_token) } = None;
        // SAFETY: The region lock and the aspace lock are held, and for a `VmMapping` also the
        // object lock of the object it had.
        unsafe { *self.life_cycle.get() = LifeCycleState::Dead };
    }
}

impl Drop for RegionOrMappingCommon {
    fn drop(&mut self) {
        ltracef!("{:p}\n", self);

        assert!(*self.life_cycle.get_mut() != LifeCycleState::Alive);

        debug_assert!(*self.memory_priority.get_inner_mut() == MemoryPriority::Default);
    }
}

impl VmMapping {
    pub(super) fn is_alive_locked_object(&self, token: &LockToken<'_, VmObjectLockClass>) -> bool {
        (**self).canary.assert();
        self.state_locked_object(token) == LifeCycleState::Alive
    }

    /// Transitions from `LifeCycleState::NotReady` to `LifeCycleState::Alive`.
    ///
    /// # Safety
    ///
    /// `self` is in `LifeCycleState::NotReady` and in the subregions of its parent, which is a
    /// live `VmAddressRegion`, and its `object` is `Some`.
    #[inline]
    pub(super) unsafe fn set_alive_locked(
        &self,
        region_token: &mut LockToken<'_, VmAspaceRegionLockClass>,
        aspace_token: &mut LockToken<'_, VmAspaceLockClass>,
        _object_token: &mut LockToken<'_, VmObjectLockClass>,
    ) {
        // SAFETY: `self` is in `LifeCycleState::NotReady` and in the subregions of its parent,
        // which is a live `VmAddressRegion`, its `object` is `Some`, and the object lock is held.
        unsafe { RegionOrMappingCommon::set_alive_locked(self, region_token, aspace_token) };
    }

    /// For a `VmMapping` the state is only modified either with the `object` lock held, or if
    /// there is no `object`. Therefore it is safe to read the state if just the object lock is
    /// held.
    #[inline]
    pub(super) fn state_locked_object(
        &self,
        _token: &LockToken<'_, VmObjectLockClass>,
    ) -> LifeCycleState {
        // SAFETY: The object lock is held.
        unsafe { *self.life_cycle.get() }
    }

    #[inline]
    pub(super) fn as_region_or_mapping(&self) -> VmAddressRegionOrMapping<'_> {
        VmAddressRegionOrMapping::Mapping(self)
    }

    /// Destroys this mapping, as `VmAddressRegionOrMapping::destroy` describes.
    #[inline]
    pub fn destroy(&self) -> Result<(), Status> {
        self.as_region_or_mapping().destroy()
    }
}

/// A tagged union of borrows of the two types that contain a `RegionOrMappingCommon`:
/// `VmAddressRegion` and `VmMapping`.
#[derive(Clone, Copy)]
pub enum VmAddressRegionOrMapping<'a> {
    Region(&'a VmAddressRegion),
    Mapping(&'a VmMapping),
}

impl<'a> VmAddressRegionOrMapping<'a> {
    /// Returns the region or mapping whose `RegionOrMappingCommon` `ptr` points to.
    ///
    /// This does not check the canary. Callers should consider calling
    /// `common_canary().assert()` on the result.
    ///
    /// # Safety
    ///
    /// `ptr` is non-null, aligned, points to the `RegionOrMappingCommon` of a `VmAddressRegion` or
    /// `VmMapping` that is live for `'a`, and has the provenance of that whole object.
    #[inline]
    unsafe fn from_raw(ptr: *const RegionOrMappingCommon) -> Self {
        // SAFETY: `ptr` is non-null, aligned, and points to a `RegionOrMappingCommon` that is live
        // for `'a`.
        if unsafe { ptr.as_ref_unchecked() }.is_mapping() {
            // SAFETY: `ptr` points to the first field of a `VmMapping` that is live for `'a`, as
            // `is_mapping()` reports, and has the provenance of that mapping.
            Self::Mapping(unsafe { ptr.cast::<VmMapping>().as_ref_unchecked() })
        } else {
            // SAFETY: `ptr` points to the first field of a `VmAddressRegion` that is live for `'a`,
            // as `is_mapping()` reports, and has the provenance of that region.
            Self::Region(unsafe { ptr.cast::<VmAddressRegion>().as_ref_unchecked() })
        }
    }

    #[inline]
    pub(super) fn common(self) -> &'a RegionOrMappingCommon {
        match self {
            Self::Region(region) => region,
            Self::Mapping(mapping) => mapping,
        }
    }

    /// Returns a new reference to the region or mapping that `self` borrows.
    #[inline]
    pub fn to_owned(self) -> OwnedVmAddressRegionOrMapping {
        match self {
            Self::Region(region) => RefPtr::from_ref(region).into(),
            Self::Mapping(mapping) => RefPtr::from_ref(mapping).into(),
        }
    }

    /// Returns the mapping, or `None` for a region.
    ///
    /// This checks the canary.
    #[inline]
    pub(super) fn mapping_ref(self) -> Option<&'a VmMapping> {
        self.common_canary().assert();
        match self {
            Self::Mapping(mapping) => Some(mapping),
            Self::Region(_) => None,
        }
    }

    /// Transition from `NotReady` to `Alive`, and add references to `self` to related
    /// structures.
    /// On error no state is changed and no references are added.
    ///
    /// # Safety
    ///
    /// `self` must be in `LifeCycleState::NotReady` with a live parent `VmAddressRegion`, no child
    /// of the parent has the same base as `self`, if `self` is a mapping it is not yet in its
    /// backing VMO's mapping list, and `self` is kept alive by another owning reference for the
    /// duration of the call.
    unsafe fn activate(
        self,
        region_token: &mut LockToken<'_, VmAspaceRegionLockClass>,
        aspace_token: &mut LockToken<'_, VmAspaceLockClass>,
    ) -> Result<(), Status> {
        match self {
            Self::Mapping(mapping) => {
                // SAFETY: `mapping` is in `LifeCycleState::NotReady` with a live parent, no child
                // of the parent has the same base as `mapping`, `mapping` is not yet in its
                // backing VMO's mapping list, and `mapping` is kept alive by another owning
                // reference for the duration of the call.
                unsafe { VmMapping::activate(mapping, region_token, aspace_token) }
            }
            Self::Region(region) => {
                // SAFETY: `region` is in `LifeCycleState::NotReady` with a live parent, no child
                // of the parent has the same base as `region`, and `region` is kept alive by
                // another owning reference for the duration of the call.
                unsafe { VmAddressRegion::activate(region, region_token, aspace_token) }
            }
        }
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
    fn commit_high_memory_priority(self) {
        match self {
            Self::Mapping(mapping) => VmMapping::commit_high_memory_priority(mapping),
            Self::Region(region) => VmAddressRegion::commit_high_memory_priority(region),
        }
    }

    /// If a VMO-mapping, unmap all pages and remove dependency on `VmObject` it has a ref to.
    /// Otherwise recursively destroy child VMARs and transition to the `Dead` state.
    ///
    /// Returns `Ok(())` on success, `Err(Status::BAD_STATE)` if already dead, and other
    /// values on error (typically unmap failure).
    fn destroy(self) -> Result<(), Status> {
        self.canary.assert();

        ksync::lock!(let mut region_guard = self.region_lock().lock());
        ksync::lock!(let mut guard = self.lock().lock());
        if self.state_locked(guard.token()) != LifeCycleState::Alive {
            hint::cold_path();
            return Err(Status::BAD_STATE);
        }
        // SAFETY: `at` is `None`.
        unsafe {
            self.to_owned().destroy_locked(
                region_guard.as_mut().token_mut(),
                guard.as_mut().token_mut(),
                None,
            )
        }
    }
}

impl Deref for VmAddressRegionOrMapping<'_> {
    type Target = RegionOrMappingCommon;

    #[inline]
    fn deref(&self) -> &RegionOrMappingCommon {
        self.common()
    }
}

// SAFETY: `allocate` is not overridden. `RegionOrMappingCommon::new` requires its result to be
// stored as the `common` field, at offset 0, of a `VmMapping` if `is_mapping` and of a
// `VmAddressRegion` otherwise, and the `HasRefCount` of both returns this `ref_count`, so the last
// release here is the last release of that object. `recycle` reads `is_mapping` through `ptr` and
// then recycles the whole object with `free_exposed`, which needs only `ptr`'s address. As for
// `VmAddressRegion` and `VmMapping`, every such object is in storage `allocate_exposed` returned
// except `KERNEL_ROOT_VMAR` and `KERNEL_HEAP_VMAR`, whose last reference is never released: the
// references adopted for them are held in `ManuallyDrop` and never released.
unsafe impl Recyclable for RegionOrMappingCommon {
    // Cold and out of line, so the destructor is not inlined into every `RefPtr` drop.
    #[cold]
    #[inline(never)]
    unsafe fn recycle(ptr: NonNull<Self>) {
        // SAFETY: `ptr` points to the `RegionOrMappingCommon` of an initialized region or mapping.
        if unsafe { ptr.as_ref() }.is_mapping() {
            // SAFETY: `ptr` points to the first field, at offset 0, of an initialized `VmMapping`
            // in storage returned by `allocate_exposed` to which no reference remains, and is not
            // used afterwards.
            unsafe { VmMapping::recycle(ptr.cast()) }
        } else {
            // SAFETY: `ptr` points to the first field, at offset 0, of an initialized
            // `VmAddressRegion` in storage returned by `allocate_exposed` to which no reference
            // remains, and is not used afterwards.
            unsafe { VmAddressRegion::recycle(ptr.cast()) }
        }
    }
}

/// A reference-counted pointer to a region or a mapping: the owning form of the tagged union
/// `VmAddressRegionOrMapping`, tagged by `RegionOrMappingCommon::is_mapping`.
#[derive(Clone)]
#[repr(transparent)]
pub struct OwnedVmAddressRegionOrMapping(
    // Safety invariant: points to the `common` field of a `VmAddressRegion` or `VmMapping`, with
    // the provenance of that whole object (never from `RefPtr::from_ref` on a
    // `&RegionOrMappingCommon`).
    RefPtr<RegionOrMappingCommon>,
);

impl From<RefPtr<VmAddressRegion>> for OwnedVmAddressRegionOrMapping {
    #[inline]
    fn from(region: RefPtr<VmAddressRegion>) -> Self {
        // SAFETY: The `RegionOrMappingCommon` at offset 0 of `region` has `is_mapping == false`, so
        // `RegionOrMappingCommon::recycle` recycles it as a `VmAddressRegion`, and `RefPtr::cast`
        // keeps the provenance of the whole region, as the safety invariant of `Self` requires.
        Self(unsafe { region.cast() })
    }
}

impl From<RefPtr<VmMapping>> for OwnedVmAddressRegionOrMapping {
    #[inline]
    fn from(mapping: RefPtr<VmMapping>) -> Self {
        // SAFETY: The `RegionOrMappingCommon` at offset 0 of `mapping` has `is_mapping == true`, so
        // `RegionOrMappingCommon::recycle` recycles it as a `VmMapping`, and `RefPtr::cast` keeps
        // the provenance of the whole mapping, as the safety invariant of `Self` requires.
        Self(unsafe { mapping.cast() })
    }
}

impl OwnedVmAddressRegionOrMapping {
    /// Returns a borrowed view of the region or mapping.
    ///
    /// This does not check the canary. Callers should consider calling
    /// `common_canary().assert()` first.
    #[inline]
    pub fn as_ref(&self) -> VmAddressRegionOrMapping<'_> {
        // SAFETY: `self.0` is non-null, aligned, points to the `RegionOrMappingCommon` of a
        // `VmAddressRegion` or `VmMapping` that is live while `self` is borrowed, and has the
        // provenance of that whole object.
        unsafe { VmAddressRegionOrMapping::from_raw(RefPtr::as_ptr(&self.0)) }
    }

    /// Returns the region as `Ok`, or the mapping as `Err`.
    ///
    /// This does not check the canary. Callers should consider calling
    /// `common_canary().assert()` first.
    #[inline]
    pub(super) fn into_region_or_mapping(
        self,
    ) -> Result<RefPtr<VmAddressRegion>, RefPtr<VmMapping>> {
        if self.is_mapping() {
            // SAFETY: `self.0` was cast from a `RefPtr<VmMapping>`, as `is_mapping()` reports.
            Err(unsafe { self.0.cast() })
        } else {
            // SAFETY: `self.0` was cast from a `RefPtr<VmAddressRegion>`, as `is_mapping()`
            // reports.
            Ok(unsafe { self.0.cast() })
        }
    }

    /// Returns the region, or `None` if this is a mapping.
    ///
    /// This checks the canary.
    #[inline]
    pub fn into_vm_address_region(self) -> Option<RefPtr<VmAddressRegion>> {
        self.common_canary().assert();
        self.into_region_or_mapping().ok()
    }

    /// Returns the mapping, or `None` if this is a region.
    ///
    /// This checks the canary.
    #[inline]
    pub fn into_vm_mapping(self) -> Option<RefPtr<VmMapping>> {
        self.common_canary().assert();
        self.into_region_or_mapping().err()
    }

    /// If `at` is `Some` and this returns `Ok`, `*at` is then the cursor at the successor of `self`
    /// in the region list of its parent.
    ///
    /// # Safety
    ///
    /// `at` is `None` or points at `self` in the region list of its parent, and the cursor is
    /// exclusive and does not alias any other cursor or reference into the region list of the
    /// parent for the duration of the call.
    #[inline]
    unsafe fn destroy_locked(
        self,
        region_token: &mut LockToken<'_, VmAspaceRegionLockClass>,
        aspace_token: &mut LockToken<'_, VmAspaceLockClass>,
        at: Option<&mut RegionCursorMut<'_>>,
    ) -> Result<(), Status> {
        match self.into_region_or_mapping() {
            // SAFETY: The caller upholds the obligations on `at`, which points at `mapping`, the
            // same child as `self`, and so `at` is exclusive and does not alias any other cursor or
            // reference into the region list of the parent for the duration of the call.
            Err(mapping) => unsafe {
                VmMapping::destroy_locked(mapping, region_token, aspace_token, at)
            },
            // SAFETY: The caller upholds the obligations on `at`, which points at `region`, the
            // same child as `self`, and so `at` is exclusive and does not alias any other cursor or
            // reference into the region list of the parent for the duration of the call.
            Ok(region) => unsafe {
                VmAddressRegion::destroy_locked(region, region_token, aspace_token, at)
            },
        }
    }
}

impl Deref for OwnedVmAddressRegionOrMapping {
    type Target = RegionOrMappingCommon;

    #[inline]
    fn deref(&self) -> &RegionOrMappingCommon {
        &self.0
    }
}

/// A representation of a contiguous range of virtual address space. It is partitioned by
/// non-overlapping children of the following types:
/// 1) child `VmAddressRegion`
/// 2) child `VmMapping` (leaves that map `VmObject`s into the address space)
/// 3) gaps (logical, not actually objects).
///
/// `subregions` is read with the aspace lock or the region lock held and written only with both.
/// The rest of the state is in `common`, whose documentation gives its locking, or is immutable
/// after construction.
///
/// # Pinning
///
/// A `VmAddressRegion` is address-sensitive: each child points to it as its `parent`, and code
/// compares that pointer with the address of a region. It is `!Unpin` and only created by a
/// pin-initializer, so every `VmAddressRegion` is pinned from its initialization until it is
/// dropped.
#[pin_data(PinnedDrop)]
#[repr(C)]
pub struct VmAddressRegion {
    common: RegionOrMappingCommon,
    canary: ManuallyDrop<Canary<{ fbl::magic(b"VMAR") }>>,
    name: NameArray<ZX_MAX_NAME_LEN>,
    /// list of memory regions, indexed by base address.
    ///
    /// This can be read with either lock held, but requires both locks to write it.
    subregions: ManuallyDrop<UnsafeCell<Tree>>,
    /// Makes `VmAddressRegion` `!Unpin`, as no other field does.
    #[pin]
    _pin: PhantomData<PhantomPinned>,
}

zr::static_assert!(offset_of!(VmAddressRegion, common) == 0);

#[pinned_drop]
impl PinnedDrop for VmAddressRegion {
    #[inline]
    fn drop(self: Pin<&mut Self>) {
        // `canary` and `subregions` are `ManuallyDrop` and dropped here, before the compiler
        // drops `common`, so that `common` and its `RefPtr<VmAspace>` are dropped last, as C++
        // destroys a derived class before its base.
        let this = self.project();
        // SAFETY: `canary` was initialized by `new`, this is its only drop as `PinnedDrop::drop`
        // runs once, and it is not used after this.
        unsafe { ManuallyDrop::drop(this.canary) };
        // SAFETY: `subregions` was initialized by `new`, this is its only drop as
        // `PinnedDrop::drop` runs once, and it is not used after this.
        unsafe { ManuallyDrop::drop(this.subregions) };
    }
}

/// # Safety
///
/// Once initialized, the inner `T` must be dropped in place before its storage is deallocated or
/// reused.
pub(super) const unsafe fn pin_init_manually_drop<T, E>(
    init: impl PinInit<T, E>,
) -> impl PinInit<ManuallyDrop<T>, E> {
    // SAFETY: `ManuallyDrop<T>` is `repr(transparent)` over `T`.
    unsafe { cast_pin_init(init) }
}

/// Allocates a `kalloc::Box<MaybeUninit<T>>`, leaks it, and exposes the provenance of the leaked
/// pointer.
#[inline]
pub(super) fn allocate_exposed<T>() -> Result<NonNull<MaybeUninit<T>>, AllocError> {
    let ptr = kalloc::Box::into_raw(kalloc::Box::try_new_uninit()?);
    ptr.expose_provenance();
    // SAFETY: `Box::into_raw` returns a non-null pointer.
    Ok(unsafe { NonNull::new_unchecked(ptr) })
}

/// Drops and frees the `T` at `ptr` through the provenance `allocate_exposed` exposed for it.
///
/// # Safety
///
/// `ptr` points to an initialized `T` in storage that `allocate_exposed::<T>` returned. No
/// reference to the `T` remains, and no pointer to it is used afterwards.
#[inline]
pub(super) unsafe fn free_exposed<T>(ptr: NonNull<T>) {
    let ptr = NonNull::<T>::with_exposed_provenance(ptr.addr());
    // SAFETY: `ptr` has the address of the storage `allocate_exposed` returned and the provenance
    // it exposed, which permits reads and writes of the whole allocation. The storage is aligned
    // for `T` and holds an initialized `T` that no reference or other pointer is used to reach,
    // so it is dropped here exactly once, in place, before its storage is freed.
    unsafe { ptr.drop_in_place() };
    // SAFETY: `allocate_exposed` allocated the storage with `kalloc::Box::try_new_uninit`, which
    // allocates a `MaybeUninit<T>` with `DefaultAllocator` and `Layout::new::<T>()`, or, if `T` is
    // zero-sized, does not allocate, and `deallocate` with a zero-sized layout does nothing. `ptr`
    // has the address of that allocation and the provenance exposed for it, the `T` in it was
    // dropped above, and the storage is not used afterwards.
    unsafe { DefaultAllocator.deallocate(ptr.cast(), Layout::new::<T>()) };
}

// SAFETY: `allocate_uninit` allocates with `allocate_exposed`, `recycle_uninit` frees with
// `kalloc::Box` through the pointer `allocate_uninit` returned, and `recycle` frees with
// `free_exposed`, so through any pointer to the region, whatever its provenance. `new` requires
// every `VmAddressRegion` to be constructed in place by `RefPtr::pin_init` in storage that
// `allocate_uninit` returned, or in static storage whose last reference is never released. The
// statics `KERNEL_ROOT_VMAR` and `KERNEL_HEAP_VMAR` are the latter: the references adopted for
// them are held in `ManuallyDrop` and never released, so they are never recycled.
unsafe impl Recyclable for VmAddressRegion {
    // Cold and out of line, so the destructor is not inlined into every `RefPtr` drop.
    #[cold]
    #[inline(never)]
    unsafe fn recycle(ptr: NonNull<Self>) {
        // SAFETY: `ptr` points to an initialized `VmAddressRegion`, which is in storage that
        // `allocate_exposed` returned, has no references left and is not used afterwards.
        unsafe { free_exposed(ptr) }
    }
}

// SAFETY: As for `Recyclable` above.
unsafe impl UninitRecyclable for VmAddressRegion {
    fn allocate_uninit() -> Result<NonNull<MaybeUninit<Self>>, AllocError> {
        allocate_exposed()
    }

    unsafe fn recycle_uninit(ptr: NonNull<MaybeUninit<Self>>) {
        // SAFETY: `ptr` was allocated as a `kalloc::Box`, has no references left and is not used
        // afterwards.
        drop(unsafe { kalloc::Box::from_non_null(ptr) });
    }
}

impl HasRefCount for VmAddressRegion {
    #[inline]
    fn ref_count(&self) -> &RefCounted {
        (**self).ref_count()
    }
}

impl Deref for VmAddressRegion {
    type Target = RegionOrMappingCommon;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.common
    }
}

// SAFETY: Shared access from several threads is sound for each field: `common` is `Sync`;
// `canary` and `name` are never mutated after construction; `subregions` is mutated only with both
// the aspace lock and the region lock held and read with either, and its tree is `Sync`; `_pin` is
// zero-sized.
unsafe impl Sync for VmAddressRegion {}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<VmAddressRegion>()
};

impl VmAddressRegion {
    /// Returns a `VmAddressRegionOrMapping` that borrows this region.
    #[inline]
    pub fn as_region_or_mapping(&self) -> VmAddressRegionOrMapping<'_> {
        VmAddressRegionOrMapping::Region(self)
    }

    /// Destroys this region, as `VmAddressRegionOrMapping::destroy` describes.
    #[inline]
    pub fn destroy(&self) -> Result<(), Status> {
        self.as_region_or_mapping().destroy()
    }

    /// # Safety
    ///
    /// The caller must ensure that the region is initialized either by `RefPtr::pin_init`, in
    /// storage that `allocate_uninit` returned, or in static storage whose last reference is never
    /// released.
    pub unsafe fn new(
        base: usize,
        size: usize,
        vmar_flags: u32,
        owner: RegionOwner<'_>,
        name: &NameArray<ZX_MAX_NAME_LEN>,
    ) -> impl PinInit<Self> {
        pin_init!(Self {
            // SAFETY: The result is stored as the `common` field of this `VmAddressRegion`, and
            // `is_mapping` is `false`.
            common: unsafe { RegionOrMappingCommon::new(base, size, vmar_flags, owner, false) },
            canary: ManuallyDrop::new(Canary::new()),
            name: *name,
            subregions: ManuallyDrop::new(UnsafeCell::new(Tree::new(GlobalSlabAllocator))),
            _pin: PhantomData,
        })
    }

    #[inline]
    pub fn trace_new(&self) {
        ltracef!("{:p}\n", self);
        ltracef!("{:p} '{}'\n", self, self.name());
    }

    /// # Safety
    ///
    /// The caller must ensure that the region is initialized either by `RefPtr::pin_init`, in
    /// storage that `allocate_uninit` returned, or in static storage whose last reference is never
    /// released.
    pub unsafe fn new_root(
        aspace: &RefPtr<VmAspace>,
        base: usize,
        size: usize,
        vmar_flags: u32,
    ) -> impl PinInit<Self> {
        // SAFETY: The caller initializes the region by `RefPtr::pin_init` in storage that
        // `allocate_uninit` returned, or in static storage whose last reference is never released.
        unsafe {
            Self::new(
                base,
                size,
                vmar_flags | flag::CAN_RWX_FLAGS,
                // We add in CAN_RWX_FLAGS above, since an address space can't usefully
                // contain a process without all of these.
                RegionOwner::Root(aspace),
                &const { NameArray::from_bytes(b"root") },
            )
        }
    }

    /// Constructor for use in creating the kernel aspace singleton.
    ///
    /// # Safety
    ///
    /// `kernel_aspace` is the kernel aspace, and this is its only root region. The region is
    /// initialized in static storage whose last reference is never released.
    pub(super) unsafe fn new_kernel_root(kernel_aspace: &RefPtr<VmAspace>) -> impl PinInit<Self> {
        // SAFETY: The caller initializes the region in static storage whose last reference is
        // never released.
        unsafe {
            Self::new_root(
                kernel_aspace,
                kernel_aspace.base(),
                kernel_aspace.size(),
                flag::CAN_MAP_SPECIFIC,
            )
        }
        .pin_chain(|this| {
            // Activate the kernel root aspace immediately
            *this.project().common.life_cycle.get_mut() = LifeCycleState::Alive;
            Ok(())
        })
    }

    /// Creates a root region. This will span the entire aspace.
    pub(super) fn create_root_locked(
        aspace: &RefPtr<VmAspace>,
        region_token: &mut LockToken<'_, VmAspaceRegionLockClass>,
        aspace_token: &mut LockToken<'_, VmAspaceLockClass>,
        vmar_flags: u32,
    ) -> Result<RefPtr<VmAddressRegion>, Status> {
        // SAFETY: The region is initialized by `RefPtr::pin_init`, in storage that
        // `allocate_uninit` returned.
        let init = unsafe { Self::new_root(aspace, aspace.base(), aspace.size(), vmar_flags) };
        let vmar = RefPtr::pin_init(init).map_err(|_| {
            hint::cold_path();
            Status::NO_MEMORY
        })?;
        vmar.trace_new();
        // SAFETY: `vmar` was just constructed in `LifeCycleState::NotReady` with no parent.
        unsafe { vmar.set_alive_locked(region_token, aspace_token) };
        Ok(vmar)
    }

    /// Helper to share code between `create_sub_vmar` and `create_vm_mapping`.
    ///
    /// # Safety
    ///
    /// `size` is page aligned. If `vmo` is `Some`, `vmo_offset` is page aligned and
    /// `vmo_offset + size as u64` does not overflow. If `vmar_flags` contains
    /// `flag::SPECIFIC_OVERWRITE`, nothing may access
    /// `[self.base() + offset, self.base() + offset + size)`, or the rest of any large page
    /// it partly covers, in a way that relies on it staying mapped, and no Rust reference into
    /// that memory may be live.
    #[expect(clippy::too_many_arguments)]
    unsafe fn create_sub_vmar_internal(
        &self,
        offset: usize,
        size: usize,
        align_pow2: u8,
        vmar_flags: u32,
        vmo: Option<RefPtr<VmObject>>,
        vmo_offset: u64,
        arch_mmu_flags: ArchMmuFlags,
        name: &NameArray<ZX_MAX_NAME_LEN>,
    ) -> Result<(OwnedVmAddressRegionOrMapping, VAddr), Status> {
        // SAFETY: `size` is page aligned. If `vmo` is `Some`, `vmo_offset` is page aligned and
        // `vmo_offset + size as u64` does not overflow. If `vmar_flags` contains
        // `flag::SPECIFIC_OVERWRITE`, nothing relies on
        // `[self.base() + offset, self.base() + offset + size)`, or on the rest of any large page
        // it partly covers, staying mapped, and no Rust reference into that memory is live.
        let result = unsafe {
            self.create_sub_vmar_inner(
                offset,
                size,
                align_pow2,
                vmar_flags,
                vmo,
                vmo_offset,
                arch_mmu_flags,
                name,
            )
        };

        let is_specific = vmar_flags & (flag::SPECIFIC | flag::SPECIFIC_OVERWRITE) != 0;
        let is_upper_bound = vmar_flags & flag::OFFSET_IS_UPPER_LIMIT != 0;

        VM_REGION_MAP_ALL_ATTEMPT.add(1);
        if is_specific {
            VM_REGION_MAP_SPECIFIC_ATTEMPT.add(1);
        } else if is_upper_bound {
            VM_REGION_MAP_UPPER_BOUND_ATTEMPT.add(1);
        }

        if result.is_ok() {
            VM_REGION_MAP_ALL_SUCCESS.add(1);
            if is_specific {
                VM_REGION_MAP_SPECIFIC_SUCCESS.add(1);
            } else if is_upper_bound {
                VM_REGION_MAP_UPPER_BOUND_SUCCESS.add(1);
            }
        } else {
            hint::cold_path();
        }
        result
    }

    /// # Safety
    ///
    /// `size` is page aligned. If `vmo` is `Some`, `vmo_offset` is page aligned and
    /// `vmo_offset + size as u64` does not overflow. If `vmar_flags` contains
    /// `flag::SPECIFIC_OVERWRITE`, nothing may access
    /// `[self.base() + offset, self.base() + offset + size)`, or the rest of any large page
    /// it partly covers, in a way that relies on it staying mapped, and no Rust reference into
    /// that memory may be live.
    #[expect(clippy::too_many_arguments)]
    unsafe fn create_sub_vmar_inner(
        &self,
        offset: usize,
        size: usize,
        align_pow2: u8,
        mut vmar_flags: u32,
        vmo: Option<RefPtr<VmObject>>,
        vmo_offset: u64,
        arch_mmu_flags: ArchMmuFlags,
        name: &NameArray<ZX_MAX_NAME_LEN>,
    ) -> Result<(OwnedVmAddressRegionOrMapping, VAddr), Status> {
        let vmar: OwnedVmAddressRegionOrMapping;
        let (new_base, memory_priority) = {
            ksync::lock!(let mut region_guard = self.region_lock().lock());
            let region_token = region_guard.as_mut().token_mut();
            if self.state_locked_region(region_token) != LifeCycleState::Alive {
                hint::cold_path();
                return Err(Status::BAD_STATE);
            }

            if size == 0 {
                hint::cold_path();
                return Err(Status::INVALID_ARGS);
            }

            // Check if there are any RWX privileges that the child would have that the
            // parent does not.
            if vmar_flags & !self.flags() & flag::CAN_RWX_FLAGS != 0 {
                hint::cold_path();
                return Err(Status::ACCESS_DENIED);
            }

            // Extract the creation only flags out of `vmar_flags`, leaving the remaining to be
            // stored permanently in the object.
            let is_specific_overwrite = vmar_flags & flag::SPECIFIC_OVERWRITE != 0;
            let is_specific = (vmar_flags & flag::SPECIFIC != 0) || is_specific_overwrite;
            let is_upper_bound = vmar_flags & flag::OFFSET_IS_UPPER_LIMIT != 0;
            vmar_flags &=
                !(flag::SPECIFIC_OVERWRITE | flag::SPECIFIC | flag::OFFSET_IS_UPPER_LIMIT);
            if is_specific && is_upper_bound {
                hint::cold_path();
                return Err(Status::INVALID_ARGS);
            }
            if !is_specific && !is_upper_bound && offset != 0 {
                hint::cold_path();
                return Err(Status::INVALID_ARGS);
            }
            if !kernel_page::is_page_rounded(offset) {
                hint::cold_path();
                return Err(Status::INVALID_ARGS);
            }

            // Check that we have the required privileges if we want a SPECIFIC or
            // UPPER_LIMIT mapping.
            if (is_specific || is_upper_bound) && self.flags() & flag::CAN_MAP_SPECIFIC == 0 {
                hint::cold_path();
                return Err(Status::ACCESS_DENIED);
            }

            if !is_upper_bound && (offset >= self.size() || size > self.size() - offset) {
                hint::cold_path();
                return Err(Status::INVALID_ARGS);
            }
            if is_upper_bound && (offset > self.size() || size > self.size() || size > offset) {
                hint::cold_path();
                return Err(Status::INVALID_ARGS);
            }

            let new_base = if is_specific {
                // This would not overflow because offset <= size() - 1,
                // base() + offset <= base() + size() - 1.
                let new_base = VAddr(self.base().0 + offset);
                if align_pow2 > 0 {
                    let align_mask = (1usize << align_pow2) - 1;
                    if (new_base.0 & align_mask) != 0 {
                        hint::cold_path();
                        return Err(Status::INVALID_ARGS);
                    }
                }
                if !self.is_range_available(region_token, new_base, size) {
                    if is_specific_overwrite {
                        ksync::lock!(let mut guard = self.lock().lock());
                        let vmo = vmo.expect("vmo must be set");
                        // SAFETY: `self` was verified `Alive` and `size != 0` was checked above,
                        // `size` is page aligned by caller precondition, and `new_base`
                        // (`self.base() + offset`) is page aligned because `self` is `Alive` and
                        // `offset` is page aligned and in bounds. As `vmo` is `Some`, the caller
                        // guarantees `vmo_offset` is page aligned and `vmo_offset + size as u64`
                        // does not overflow. With `flag::SPECIFIC_OVERWRITE` set, the caller
                        // guarantees nothing relies on `[new_base, new_base + size)`, or on the
                        // rest of any large page it partly covers, staying mapped, and no Rust
                        // reference into that memory is live.
                        let vmar = unsafe {
                            self.overwrite_vm_mapping_locked(
                                region_token,
                                guard.as_mut().token_mut(),
                                new_base,
                                size,
                                vmar_flags,
                                vmo,
                                vmo_offset,
                                arch_mmu_flags,
                            )
                        }?;
                        return Ok((vmar, new_base));
                    }
                    hint::cold_path();
                    return Err(Status::ALREADY_EXISTS);
                }
                new_base
            } else {
                // If we're not mapping to a specific place, search for an opening.
                let upper_bound = if is_upper_bound {
                    VAddr(self.base().0.wrapping_add(offset))
                } else {
                    VAddr(usize::MAX)
                };
                self.alloc_spot_locked_region(
                    region_token,
                    size,
                    align_pow2,
                    arch_mmu_flags,
                    upper_bound,
                )?
            };

            // Notice if this is an executable mapping from the vDSO VMO
            // before we lose the VMO reference by moving `vmo`.
            let is_vdso_code = vmo.as_ref().is_some_and(|vmo| {
                (arch_mmu_flags & ARCH_MMU_FLAG_PERM_EXECUTE) != 0 && VDso::vmo_is_vdso(vmo)
            });

            let created = if let Some(vmo) = vmo {
                // Check that VMOs that back kernel mappings start off with their pages pinned,
                // unless the dynamic flag has been set to opt out of this specific check.
                debug_assert!(
                    self.aspace().is_user()
                        || self.aspace().is_guest_physical()
                        || vmar_flags & flag::DEBUG_DYNAMIC_KERNEL_MAPPING != 0
                        || vmo.debug_is_range_pinned(vmo_offset, size as u64)
                );
                VmMapping::create(
                    self,
                    false,
                    new_base.0,
                    size,
                    vmar_flags,
                    vmo,
                    if is_upper_bound { 0 } else { vmo_offset },
                    arch_mmu_flags,
                    Mergeable::No,
                )
                .map(OwnedVmAddressRegionOrMapping::from)
            } else {
                // SAFETY: The region is initialized by `RefPtr::pin_init`, in storage that
                // `allocate_uninit` returned.
                let init = unsafe {
                    VmAddressRegion::new(
                        new_base.0,
                        size,
                        vmar_flags,
                        RegionOwner::Child(self),
                        name,
                    )
                };
                RefPtr::pin_init(init)
                    .ok()
                    .inspect(|vmar| vmar.trace_new())
                    .map(OwnedVmAddressRegionOrMapping::from)
            };

            let Some(created) = created else {
                hint::cold_path();
                return Err(Status::NO_MEMORY);
            };
            vmar = created;

            ksync::lock!(let mut guard = self.lock().lock());
            let aspace_token = guard.as_mut().token_mut();

            if is_vdso_code {
                hint::cold_path();
                // For an executable mapping of the vDSO, allow only one per process
                // and only for the valid range of the image.
                if self.aspace().vdso_code_mapping_locked(aspace_token).is_some()
                    || !VDso::valid_code_mapping(vmo_offset, size)
                {
                    hint::cold_path();
                    return Err(Status::ACCESS_DENIED);
                }
                let VmAddressRegionOrMapping::Mapping(mapping) = vmar.as_ref() else {
                    panic!("vDSO code mapping is a mapping");
                };
                let mapping = RefPtr::from_ref(mapping);
                self.aspace().set_vdso_code_mapping_locked(aspace_token, mapping);
            }

            debug_assert!(vmar.lock_is_held());
            debug_assert!(vmar.region_lock_is_held());
            // SAFETY: `vmar` was just constructed in `LifeCycleState::NotReady` with live parent
            // `self` (and, if a mapping, has not yet been inserted into its backing VMO's mapping
            // list), and a local `RefPtr` holds an owning reference to it across the call.
            // `is_range_available` or `alloc_spot_locked_region` verified that no child of `self`
            // has base `new_base`, and `region_guard` has been held continuously since.
            unsafe { vmar.as_ref().activate(region_token, aspace_token) }?;
            // Propagate any memory priority settings. This should only fail if not alive, but we
            // hold the lock and just made it alive, so that cannot happen.
            let priority = self.memory_priority_locked(aspace_token);
            vmar.common_canary().assert();
            // A new child starts with `MemoryPriority::Default`, so only a High parent has anything
            // to propagate.
            if priority != MemoryPriority::Default {
                match vmar.as_ref() {
                    VmAddressRegionOrMapping::Mapping(downcast_mapping) => {
                        downcast_mapping.set_memory_priority_locked(aspace_token, priority);
                    }
                    VmAddressRegionOrMapping::Region(downcast_vmar) => {
                        let status =
                            downcast_vmar.set_memory_priority_locked(aspace_token, priority);
                        debug_assert!(
                            status.is_ok(),
                            "status: {}",
                            Status::result_into_raw(status)
                        );
                    }
                }
            }
            (new_base, priority)
        };

        if memory_priority == MemoryPriority::High {
            hint::cold_path();
            vmar.as_ref().commit_high_memory_priority();
        }
        Ok((vmar, new_base))
    }

    /// Creates a subregion of this region
    pub fn create_sub_vmar(
        &self,
        offset: usize,
        size: usize,
        align_pow2: u8,
        vmar_flags: u32,
        name: &NameArray<ZX_MAX_NAME_LEN>,
    ) -> Result<RefPtr<VmAddressRegion>, Status> {
        if !kernel_page::is_page_rounded(size) {
            hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }

        // Check that only allowed flags have been set
        if vmar_flags
            & !(flag::SPECIFIC
                | flag::CAN_MAP_SPECIFIC
                | flag::COMPACT
                | flag::CAN_RWX_FLAGS
                | flag::OFFSET_IS_UPPER_LIMIT)
            != 0
        {
            hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }

        // SAFETY: `size` is page aligned, `vmo` is `None`, and `vmar_flags` does not contain
        // `flag::SPECIFIC_OVERWRITE`.
        let (res, _base) = unsafe {
            self.create_sub_vmar_internal(
                offset,
                size,
                align_pow2,
                vmar_flags,
                None,
                0,
                ARCH_MMU_FLAG_INVALID,
                name,
            )
        }?;
        Ok(res.into_region_or_mapping().ok().expect("res is a region"))
    }

    /// Creates a [`VmMapping`] within this region.
    ///
    /// To avoid leaks, this should be paired with a call to
    /// [`VmMapping::destroy`] if desired; dropping `MapResult::mapping` will not
    /// destroy the mapping.
    ///
    /// Panics if `vmar_flags` contains `flag::SPECIFIC_OVERWRITE`; use
    /// [`Self::create_vm_mapping`] to overwrite.
    #[expect(clippy::too_many_arguments)]
    #[inline]
    pub fn create_vm_mapping_no_overwrite(
        &self,
        mapping_offset: usize,
        size: usize,
        align_pow2: u8,
        vmar_flags: u32,
        vmo: RefPtr<VmObject>,
        vmo_offset: u64,
        arch_mmu_flags: ArchMmuFlags,
    ) -> Result<MapResult, Status> {
        assert!(vmar_flags & flag::SPECIFIC_OVERWRITE == 0);
        // SAFETY: `vmar_flags` does not contain `flag::SPECIFIC_OVERWRITE`.
        unsafe {
            self.create_vm_mapping(
                mapping_offset,
                size,
                align_pow2,
                vmar_flags,
                vmo,
                vmo_offset,
                arch_mmu_flags,
            )
        }
    }

    /// Creates a [`VmMapping`] within this region.
    ///
    /// To avoid leaks, this should be paired with a call to
    /// [`VmMapping::destroy`] if desired; dropping `MapResult::mapping` will not
    /// destroy the mapping.
    ///
    /// # Safety
    ///
    /// If `vmar_flags` contains `flag::SPECIFIC_OVERWRITE`, nothing may access
    /// `[self.base() + mapping_offset, self.base() + mapping_offset + size)`, or the rest of any
    /// page (including any large page) it partly covers, in a way that relies on it staying mapped,
    /// and no Rust reference into that memory may be live.
    #[expect(clippy::too_many_arguments)]
    pub unsafe fn create_vm_mapping(
        &self,
        mapping_offset: usize,
        size: usize,
        align_pow2: u8,
        mut vmar_flags: u32,
        vmo: RefPtr<VmObject>,
        vmo_offset: u64,
        arch_mmu_flags: ArchMmuFlags,
    ) -> Result<MapResult, Status> {
        ltracef!("{:p} {:#x} {:#x} {:x}\n", self, mapping_offset, size, vmar_flags);

        // Check that only allowed flags have been set
        if vmar_flags
            & !(flag::USER_MAPPING_FLAGS | flag::CAN_RWX_FLAGS | flag::DEBUG_DYNAMIC_KERNEL_MAPPING)
            != 0
        {
            hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }

        // Validate that arch_mmu_flags does not contain any prohibited flags
        if !self.is_valid_mapping_flags(arch_mmu_flags) {
            hint::cold_path();
            return Err(Status::ACCESS_DENIED);
        }

        if !kernel_page::is_page_rounded(vmo_offset as usize) {
            hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }

        let mapping_size = kernel_page::round_up(size);
        // Make sure that rounding up the page size did not overflow.
        if mapping_size < size {
            hint::cold_path();
            return Err(Status::OUT_OF_RANGE);
        }
        // Make sure that a mapping of this size wouldn't overflow the vmo offset.
        let Some(vmo_end) = vmo_offset.checked_add(mapping_size as u64) else {
            hint::cold_path();
            return Err(Status::OUT_OF_RANGE);
        };

        // For physical VMOs, the mapping must be within the VMO.
        if !vmo.is_paged() {
            hint::cold_path();
            if vmo_end > vmo.size() {
                return Err(Status::OUT_OF_RANGE);
            }
        }

        // Can't create fault-beyond-stream-size mapping of physical or contiguous VMOs. There is
        // currently no use case for this as the stream size of these VMOs is always zero, so the
        // mapping would always fault. In this case, sys_vmar_map should have returned
        // Status::NOT_SUPPORTED.
        debug_assert!(
            vmar_flags & flag::FAULT_BEYOND_STREAM_SIZE == 0
                || vmo.as_paged().is_some_and(|p| !p.is_contiguous())
        );

        // If we're mapping it with a specific permission, we should allow
        // future protect() calls on the mapping to keep that permission.
        if (arch_mmu_flags & ARCH_MMU_FLAG_PERM_READ) != 0 {
            vmar_flags |= flag::CAN_MAP_READ;
        }
        if (arch_mmu_flags & ARCH_MMU_FLAG_PERM_WRITE) != 0 {
            vmar_flags |= flag::CAN_MAP_WRITE;
        }
        if (arch_mmu_flags & ARCH_MMU_FLAG_PERM_EXECUTE) != 0 {
            vmar_flags |= flag::CAN_MAP_EXECUTE;
        }

        // SAFETY: `mapping_size` and `vmo_offset` are page aligned, and
        // `vmo_offset + mapping_size as u64` does not overflow. If `vmar_flags` contains
        // `flag::SPECIFIC_OVERWRITE`, the caller guarantees that nothing relies on the range, or on
        // the rest of any page it partly covers, staying mapped, and that no Rust reference into
        // it is live; `mapping_size` only extends `size` to the end of its last page.
        let (res, base) = unsafe {
            self.create_sub_vmar_internal(
                mapping_offset,
                mapping_size,
                align_pow2,
                vmar_flags,
                Some(vmo),
                vmo_offset,
                arch_mmu_flags,
                // Only sub-VMARs are named.
                &NameArray::EMPTY,
            )
        }?;
        let mapping = res.into_region_or_mapping().err().expect("res is a mapping");
        Ok(MapResult { mapping, base: base.0 })
    }

    /// Create a new `VmMapping` within this region, overwriting any existing
    /// mappings that are in the way.  If the range crosses a subregion, the call
    /// fails.
    ///
    /// # Safety
    ///
    /// `self` is in `LifeCycleState::Alive`, `size` is not zero, and `base` and `size` are page
    /// aligned. `vmo_offset` is page aligned and `vmo_offset + size as u64` does not overflow.
    /// Nothing may access `[base, base + size)`, or the rest of any large page it partly covers, in
    /// a way that relies on it staying mapped, and no Rust reference into that memory may be live.
    #[cold]
    #[inline(never)]
    #[expect(clippy::too_many_arguments)]
    unsafe fn overwrite_vm_mapping_locked(
        &self,
        region_token: &mut LockToken<'_, VmAspaceRegionLockClass>,
        aspace_token: &mut LockToken<'_, VmAspaceLockClass>,
        base: VAddr,
        size: usize,
        vmar_flags: u32,
        vmo: RefPtr<VmObject>,
        vmo_offset: u64,
        arch_mmu_flags: ArchMmuFlags,
    ) -> Result<OwnedVmAddressRegionOrMapping, Status> {
        self.canary.assert();

        let Some(vmar) = VmMapping::create(
            self,
            false,
            base.0,
            size,
            vmar_flags,
            vmo,
            vmo_offset,
            arch_mmu_flags,
            Mergeable::No,
        ) else {
            hint::cold_path();
            return Err(Status::NO_MEMORY);
        };

        // SAFETY: `size` is not zero, `base` and `size` are page aligned, nothing relies on
        // `[base, base + size)`, or on the rest of any large page it partly covers, staying mapped,
        // and no Rust reference into that memory is live.
        unsafe {
            self.unmap_internal_locked(
                region_token,
                aspace_token,
                base,
                size,
                false, /* can_destroy_regions */
            )
        }?;

        debug_assert!(vmar.lock_is_held());
        debug_assert!(vmar.region_lock_is_held());
        // SAFETY: `vmar` was just constructed in `LifeCycleState::NotReady` with live parent
        // `self` and has not yet been inserted into its backing VMO's mapping list, and a local
        // `RefPtr` holds an owning reference to it across the call. `unmap_internal_locked` just
        // cleared `[base, base + size)` under the held locks, and `size != 0`, so no child of
        // `self` has base `base`.
        if let Err(status) = unsafe { vmar.activate(region_token, aspace_token) } {
            hint::cold_path();
            // Activation can fail if an allocation needed to happen. Nothing can be done to
            // rollback here so the only option is to propagate the `Status::NO_MEMORY` up. If this
            // is happening in response to a user request then they will most likely panic, as
            // users have no ability to resolve `Status::NO_MEMORY`.
            assert!(status == Status::NO_MEMORY);
            return Err(status);
        }

        // Propagate any memory priority settings. This should only fail if not alive, but we hold
        // the lock and just made it alive, so that cannot happen. The new mapping starts Default.
        let priority = self.memory_priority_locked(aspace_token);
        if priority != MemoryPriority::Default {
            vmar.set_memory_priority_locked(aspace_token, priority);
        }

        Ok(vmar.into())
    }

    /// Applies the given memory priority to this VMAR, which may or may not result in a change. Up
    /// to the derived type to know how to apply and update the memory priority.
    fn set_memory_priority_locked(
        &self,
        token: &mut LockToken<'_, VmAspaceLockClass>,
        priority: MemoryPriority,
    ) -> Result<(), Status> {
        if self.state_locked(token) != LifeCycleState::Alive {
            hint::cold_path();
            debug_assert!(self.memory_priority_locked(token) == MemoryPriority::Default);
            return Err(Status::BAD_STATE);
        }

        // Do our own priority change.
        // As a region we only need to inform the `VmAspace` of the change.
        self.change_memory_priority_locked(token, priority);

        // Enumerate all of the subregions below us.
        // SAFETY: The aspace lock is held and no region list is modified for the enumerator's
        // lifetime.
        let mut enumerator = unsafe {
            VmAddressRegionEnumerator::<VmarsAndMappings>::new(self, 0, usize::MAX, token)
        };
        // SAFETY: The aspace lock (`token`) remains held and `subregions` is not modified in this
        // loop, so `next` stays live for the duration of each iteration.
        while let Some((next, _)) = unsafe { enumerator.next_unbound(token) } {
            match next {
                VmAddressRegionOrMapping::Mapping(map) => {
                    map.set_memory_priority_locked(token, priority);
                }
                VmAddressRegionOrMapping::Region(region) => {
                    region.change_memory_priority_locked(token, priority);
                }
            }
        }
        Ok(())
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
        mut at: Option<&mut RegionCursorMut<'_>>,
    ) -> Result<(), Status> {
        this.canary.assert();
        ltracef!("{:p} '{}'\n", &**this, this.name());
        // The statics `KERNEL_ROOT_VMAR` and `KERNEL_HEAP_VMAR` must never be destroyed.
        assert!(!ptr::eq(&*this, KERNEL_ROOT_VMAR.as_ptr()));
        assert!(!ptr::eq(&*this, KERNEL_HEAP_VMAR.as_ptr()));
        if this.state_locked(aspace_token) != LifeCycleState::Alive {
            hint::cold_path();
            return Err(Status::BAD_STATE);
        }

        // Remove any applied memory priority. A zero high-priority count means that no region or
        // mapping of this aspace is High, so there is nothing to remove.
        if this.aspace().is_high_memory_priority() {
            let status = this.set_memory_priority_locked(aspace_token, MemoryPriority::Default);
            debug_assert!(status.is_ok());
        }

        debug_assert!(this.lock_is_held());
        debug_assert!(this.region_lock_is_held());
        // The `cur` reference prevents regions from being destructed after dropping
        // the last reference to them when removing from their parent.
        let this_ptr: *const VmAddressRegion = &*this;
        // SAFETY: `this` is live and both locks are held while `itr` is used, and the region list
        // of `this` is reached only through `itr` while it points into it.
        let mut itr = RegionCursorMut(unsafe { this.tree_mut_unchecked() }.first_mut());
        // A root has no parent to keep it alive once the descent drops `current`, while its
        // descendants still point at it.
        let _root_keep_alive = this.parent_locked(aspace_token).is_none().then(|| this.clone());
        let mut cur: Option<RefPtr<VmAddressRegion>> = Some(this);
        while let Some(current) = cur {
            // Iterate through children destroying mappings. If we find a
            // subregion, stop so we can traverse down.
            let mut child_region: Option<RefPtr<VmAddressRegion>> = None;
            while child_region.is_none()
                && let Some(child) = itr.get()
            {
                // Check every child's canary, mapping or region: the priority walk above, which
                // also checks them, does not run when nothing in the aspace is High.
                child.common_canary().assert();
                match child {
                    VmAddressRegionOrMapping::Mapping(mapping) => {
                        debug_assert!(child.lock_is_held());
                        debug_assert!(child.region_lock_is_held());
                        // `destroy_locked` should remove this child from our list on success.
                        // SAFETY: `itr` points at `mapping` in the region list of `current`, its
                        // parent. `itr` is exclusive and does not alias any other cursor or
                        // reference into that list for the duration of the call: the list is
                        // reached only through `itr`, `at` points into the list of the parent of
                        // `this`, not into this one, and `child` and `mapping`, borrowed from
                        // `itr`, are not used after the `RefPtr` is made from `mapping`.
                        match unsafe {
                            VmMapping::destroy_locked(
                                RefPtr::from_ref(mapping),
                                region_token,
                                aspace_token,
                                Some(&mut itr),
                            )
                        } {
                            Ok(()) => {}
                            Err(status) => {
                                // TODO(teisenbe): Do we want to handle this case differently?
                                return Err(status);
                            }
                        }
                    }
                    VmAddressRegionOrMapping::Region(region) => {
                        child_region = Some(RefPtr::from_ref(region));
                    }
                }
            }

            if let Some(child) = child_region {
                // If we found a child region, traverse down the tree.
                // SAFETY: `child` is live and both locks are held while `itr` is used, and the
                // region list of `child` is reached only through `itr` while it points into it.
                itr = RegionCursorMut(unsafe { child.tree_mut_unchecked() }.first_mut());
                cur = Some(child);
            } else {
                // All children are destroyed, so now destroy the current node.
                let parent = current.parent_locked(aspace_token);
                // SAFETY: `parent_locked` is either `None` or points to a live parent
                // `VmAddressRegion`.
                let parent = parent.map(|parent| unsafe { parent.as_ref() });
                if let Some(parent) = parent {
                    debug_assert!(parent.lock_is_held());
                    debug_assert!(parent.region_lock_is_held());
                    if !ptr::eq(&*current, this_ptr) {
                        // SAFETY: `parent` is live and both locks are held while `itr` is used,
                        // and the region list of `parent`, which no other cursor points into, is
                        // reached only through `itr` while it points into it.
                        itr = RegionCursorMut(unsafe { parent.tree_mut_unchecked() }.first_mut());
                        // SAFETY: `current` was found at the front of the region list of `parent`
                        // after every child before it was removed, and that list has not been
                        // modified since, so `itr` points at `current`, and `current` keeps it
                        // alive across removal.
                        unsafe { itr.remove() };
                    } else if let Some(at) = at.take() {
                        // SAFETY: This loop modified only the region lists of `this` and of its
                        // descendants, so `*at` still points at `current`, which is `this`, and
                        // `current` keeps it alive across removal.
                        unsafe { at.remove() };
                    } else {
                        // SAFETY: `current` is a child of `parent` and keeps itself alive.
                        unsafe { parent.remove_region(region_token, aspace_token, &current) };
                    }
                }
                // SAFETY: The cursor over the children of `current` started at its first child,
                // moved only to the successor of each child removed, and reached the end, so
                // `current` has no children left, and it is no longer in the subregions of its
                // parent.
                unsafe { current.mark_dead_locked(region_token, aspace_token) };

                // If we destroyed the original node, stop. Otherwise traverse
                // up the tree and keep destroying.
                if ptr::eq(&*current, this_ptr) {
                    // `current` may be the last reference to `this`, and dropping it frees `this`
                    // and its region list, which `itr` points into. `itr` has no `Drop` and is
                    // not used again, because the loop ends here.
                    drop(current);
                    break;
                }
                cur = parent.map(RefPtr::from_ref);
            }
        }
        Ok(())
    }

    /// Returns the name of this region.
    pub fn name(&self) -> &NameArray<ZX_MAX_NAME_LEN> {
        &self.name
    }

    /// Returns true if this region has a parent region.
    pub fn has_parent(&self) -> bool {
        ksync::lock!(let guard = self.lock().lock());
        self.parent_locked(guard.token()).is_some()
    }

    /// Finds the child region that contains the given `addr`. If `addr` is in a gap,
    /// returns `None`. This is a non-recursive search.
    pub fn find_region(&self, addr: VAddr) -> Option<OwnedVmAddressRegionOrMapping> {
        ksync::lock!(let guard = self.lock().lock());
        self.find_region_locked(guard.token(), addr)
    }

    pub fn find_region_locked(
        &self,
        token: &LockToken<'_, VmAspaceLockClass>,
        addr: VAddr,
    ) -> Option<OwnedVmAddressRegionOrMapping> {
        if self.state_locked(token) != LifeCycleState::Alive {
            hint::cold_path();
            return None;
        }
        self.find_subregion(token, addr).map(VmAddressRegionOrMapping::to_owned)
    }

    /// Recursively compute the amount of attributed memory within this region.
    pub fn get_attributed_memory(&self) -> AttributionCounts {
        self.canary.assert();

        ksync::lock!(let mut guard = self.lock().lock());
        if !self.is_alive_locked(guard.token()) {
            return AttributionCounts::default();
        }

        let mut page_counts = AttributionCounts::default();

        // Enumerate all of the subregions below us & count allocated pages.
        // SAFETY: The aspace lock is held, and no region list is modified, except while the
        // enumerator is paused.
        let mut enumerator = unsafe {
            VmAddressRegionEnumerator::<MappingsOnly>::new(self, 0, usize::MAX, guard.token())
        };
        while let Some((next, _)) = enumerator.next(guard.token()) {
            let map = RefPtr::from_ref(next);
            enumerator.pause(guard.token());
            page_counts += map.get_attributed_memory_locked(guard.as_mut());
            drop(map);
            // SAFETY: The aspace lock is held, and no region list is modified, until the
            // enumerator is paused again or dropped.
            unsafe { enumerator.resume(guard.token()) };
            if !self.is_alive_locked(guard.token()) {
                break;
            }
        }

        page_counts
    }

    /// Recursively traverses the regions for a given virtual address and returns a reference to a
    /// mapping if one is found. The returned reference is only valid as long as the aspace lock
    /// remains held.
    pub fn find_mapping_locked<'a>(
        &'a self,
        token: &'a LockToken<'_, VmAspaceLockClass>,
        va: VAddr,
    ) -> Option<&'a VmMapping> {
        self.canary.assert();

        let mut vmar = self;
        debug_assert!(vmar.lock_is_held());
        loop {
            let next = vmar.find_subregion(token, va)?;
            vmar = match next {
                VmAddressRegionOrMapping::Mapping(mapping) => return Some(mapping),
                VmAddressRegionOrMapping::Region(region) => region,
            };
        }
    }

    /// If the allocation between the given children can be met this returns a virtual address of
    /// the base address of that allocation, otherwise a `None` is returned.
    #[expect(clippy::too_many_arguments)]
    #[inline]
    fn check_gap_locked_region(
        &self,
        _region_token: &LockToken<'_, VmAspaceRegionLockClass>,
        prev: Option<VmAddressRegionOrMapping<'_>>,
        next: Option<VmAddressRegionOrMapping<'_>>,
        search_base: VAddr,
        align: usize,
        region_size: usize,
        min_gap: usize,
        arch_mmu_flags: ArchMmuFlags,
    ) -> Option<VAddr> {
        let search_base = search_base.0;

        // compute the starting address of the gap
        // first byte of a gap
        let mut gap_beg = if let Some(prev) = prev {
            prev.base().0.checked_add(prev.size())?.checked_add(min_gap)?
        } else {
            self.base().0
        };

        // compute the ending address of the gap
        // last byte of a gap
        let gap_end = if let Some(next) = next {
            if gap_beg == next.base().0 {
                hint::cold_path();
                return None; // no gap between regions
            }
            next.base().0.checked_sub(1)?.checked_sub(min_gap)?
        } else {
            if gap_beg.wrapping_sub(self.base().0) == self.size() {
                hint::cold_path();
                return None; // no gap at the end of address space.
            }
            self.base().0.checked_add(self.size() - 1)?
        };

        debug_assert!(gap_end > gap_beg);

        // trim it to the search range
        if gap_end <= search_base {
            hint::cold_path();
            return None;
        }
        if gap_beg < search_base {
            gap_beg = search_base;
        }

        debug_assert!(gap_end > gap_beg);

        ltracef_level!(
            2,
            "search base {:#x} gap_beg {:#x} end {:#x}\n",
            search_base,
            gap_beg,
            gap_end
        );

        let va = self.aspace().arch_aspace().pick_spot(
            gap_beg,
            gap_end,
            align,
            region_size,
            arch_mmu_flags,
        );

        if va < gap_beg {
            hint::cold_path();
            return None; // address wrapped around
        }

        if va >= gap_end || (gap_end - va).wrapping_add(1) < region_size {
            hint::cold_path();
            return None; // not enough room
        }

        Some(VAddr(va))
    }

    /// search for a spot to allocate for a region of a given size
    ///
    /// Perform allocations for VMARs. This allocator works by choosing uniformly at random from a
    /// set of positions that could satisfy the allocation. The set of positions are the 'left'
    /// most positions of the address space and are capped by the address entropy limit. The
    /// entropy limit is retrieved from the address space, and can vary based on whether the user
    /// has requested compact allocations or not.
    fn alloc_spot_locked_region(
        &self,
        region_token: &LockToken<'_, VmAspaceRegionLockClass>,
        size: usize,
        mut align_pow2: u8,
        arch_mmu_flags: ArchMmuFlags,
        upper_limit: VAddr,
    ) -> Result<VAddr, Status> {
        ltracef!(
            "size={} align_pow2={} arch_mmu_flags={:x} upper_limit={:x}\n",
            size,
            align_pow2,
            arch_mmu_flags,
            upper_limit.0
        );
        self.canary.assert();
        debug_assert!(size > 0 && kernel_page::is_page_rounded(size));

        ltracef_level!(
            2,
            "aspace {:p} size {:#x} align {} upper_limit {:#x}\n",
            self,
            size,
            align_pow2,
            upper_limit.0
        );

        align_pow2 = align_pow2.max(kernel_page::SHIFT as u8);
        let entropy = self.aspace().aslr_entropy_bits(self.flags() & flag::COMPACT != 0);
        let prng = self.aspace().is_aslr_enabled().then(|| self.aspace().aslr_prng());

        let alloc_spot = self.get_alloc_spot(
            region_token,
            align_pow2,
            entropy,
            size,
            self.base(),
            self.size(),
            prng,
            upper_limit,
        )?;

        // Sanity check that the allocation fits.
        let alloc_last_byte = alloc_spot.0.checked_add(size - 1).expect("allocation end overflows");
        let (before, after) = self.upper_bound_neighbours(region_token, VAddr(alloc_last_byte));

        let align = 1usize << align_pow2;
        Ok(self
            .check_gap_locked_region(
                region_token,
                before,
                after,
                alloc_spot,
                align,
                size,
                0,
                arch_mmu_flags,
            )
            .expect("Unexpected allocation failure"))
    }

    /// Transition from `NotReady` to `Alive`, and add references to `self` to related
    /// structures.
    /// On error no state is changed and no references are added.
    ///
    /// # Safety
    ///
    /// `self` must be in `LifeCycleState::NotReady` with a live parent `VmAddressRegion`, no child
    /// of the parent has the same base as `self`, and `self` is kept alive by another owning
    /// reference for the duration of the call.
    pub(super) unsafe fn activate(
        &self,
        region_token: &mut LockToken<'_, VmAspaceRegionLockClass>,
        aspace_token: &mut LockToken<'_, VmAspaceLockClass>,
    ) -> Result<(), Status> {
        debug_assert!(self.state_locked(aspace_token) == LifeCycleState::NotReady);

        let parent_ptr = self.parent_locked(aspace_token).unwrap();
        // SAFETY: `parent_ptr` is valid for reads.
        let parent = unsafe { parent_ptr.as_ref() };
        debug_assert!(parent.lock_is_held());
        debug_assert!(parent.region_lock_is_held());

        // Validate we are a correct child of our parent.
        debug_assert!(parent.is_in_range(self.base(), self.size()));

        // Look for a region in the parent starting from our desired base. If any region is found,
        // make sure we do not intersect with it.
        if let Some(candidate) = parent.include_or_higher(aspace_token, self.base()).get() {
            debug_assert!(candidate.lock_is_held());
            if self.base().0.checked_add(self.size()).is_none_or(|end| candidate.base().0 < end) {
                #[cold]
                #[inline(never)]
                fn panic_overlapping_region(addr: usize) -> ! {
                    panic!("overlapping region at {:#x}", addr);
                }
                panic_overlapping_region(candidate.base().0);
            }
        }

        // SAFETY: `self` is kept alive by another owning reference for the duration of the call,
        // and no child of `parent` has the same base as `self`.
        unsafe { parent.insert_region(region_token, aspace_token, self.as_region_or_mapping())? };
        // SAFETY: `self` is in `LifeCycleState::NotReady` and was inserted into the subregions of
        // its live parent above.
        unsafe { self.set_alive_locked(region_token, aspace_token) };
        Ok(())
    }

    /// Dump debug info for this VMAR only (without descending into subregions).
    fn dump_self_locked(&self, token: &LockToken<'_, VmAspaceLockClass>, depth: u32) {
        self.canary.assert();
        debug_assert!(self.lock_is_held());
        for _ in 0..depth {
            kprint!("  ");
        }
        let subregions_size = self.tree_locked(token).calculate_utilization_slow().stored_values;
        kprint!(
            "vmar {:p} [{:#x} {:#x}] sz {:#x} ref {} state {} '{:cs}' subregions {}\n",
            self as *const _,
            self.base().0,
            self.base().0 + (self.size() - 1),
            self.size(),
            self.ref_count().ref_count_debug(),
            self.state_locked(token) as i32,
            self.name(),
            subregions_size,
        );
    }

    /// Dump debug info.
    pub fn dump_locked(&self, token: &LockToken<'_, VmAspaceLockClass>, depth: u32, verbose: bool) {
        self.dump_self_locked(token, depth);

        // SAFETY: `token` holds the aspace lock until `enumerator` is dropped, and the loop has
        // only shared tokens, so it cannot modify any region list.
        let mut enumerator = unsafe {
            VmAddressRegionEnumerator::<VmarsAndMappings>::new(self, 0, usize::MAX, token)
        };
        while let Some((child, relative_depth)) = enumerator.next(token) {
            debug_assert!(child.lock_is_held());
            let child_depth = depth + relative_depth;
            match child {
                VmAddressRegionOrMapping::Region(region) => {
                    region.dump_self_locked(token, child_depth);
                }
                VmAddressRegionOrMapping::Mapping(mapping) => {
                    mapping.dump_locked(token, child_depth, verbose);
                }
            }
        }
    }

    fn commit_high_memory_priority(&self) {
        self.canary.assert();

        ksync::lock!(let mut guard = self.lock().lock());
        // Capture the validation that we need to do whenever the lock is acquired.
        let validate = |token: &LockToken<'_, VmAspaceLockClass>| -> bool {
            if self.state_locked(token) != LifeCycleState::Alive {
                hint::cold_path();
                return false;
            }

            if self.memory_priority_locked(token) != MemoryPriority::High {
                hint::cold_path();
                return false;
            }

            true
        };
        if !validate(guard.token()) {
            return;
        }

        // SAFETY: The aspace lock is held, and no region list is modified, except while the
        // enumerator is paused.
        let mut enumerator = unsafe {
            VmAddressRegionEnumerator::<MappingsOnly>::new(self, 0, usize::MAX, guard.token())
        };
        while let Some((region_or_mapping, _)) = enumerator.next(guard.token()) {
            // Presently we hold the lock, so we know that `region_or_mapping` is valid, but we want
            // to use this outside of the lock later on, and so we must upgrade it to a `RefPtr`.
            let mapping = RefPtr::from_ref(region_or_mapping);
            enumerator.pause(guard.token());
            guard.as_mut().call_unlocked(move || {
                mapping.commit_high_memory_priority();
                drop(mapping);
            });
            // Since the lock was dropped we must re-validate before doing anything else.
            if !validate(guard.token()) {
                return;
            }
            // SAFETY: The aspace lock is held, and no region list is modified, until the enumerator
            // is paused again or dropped.
            unsafe { enumerator.resume(guard.token()) };
        }
    }

    /// Applies the given memory priority to this region and all subregions.
    pub fn set_memory_priority(&self, priority: MemoryPriority) -> Result<(), Status> {
        self.canary.assert();
        let have_children = {
            ksync::lock!(let mut guard = self.lock().lock());
            if let Err(status) =
                self.set_memory_priority_locked(guard.as_mut().token_mut(), priority)
            {
                hint::cold_path();
                return Err(status);
            }
            !self.is_empty(guard.token())
        };
        // If a high memory priority was set, perform another pass through any mappings to commit
        // it, unless we know we didn't have any children at the point we set the priority to avoid
        // a needless lock acquisition and pass.
        if priority == MemoryPriority::High && have_children {
            self.commit_high_memory_priority();
        }
        Ok(())
    }

    /// Unmap a subset of the region of memory in the containing address space,
    /// returning it to this region to allocate. If a subregion is entirely in
    /// the range, and `op_children` is `Yes`, that subregion is destroyed. If a subregion is
    /// partially in the range, `unmap()` will fail.
    ///
    /// # Safety
    ///
    /// Nothing may access `[base, base + size)`, or the rest of any page (including any large
    /// page) it partly covers, in a way that relies on it staying mapped, and no Rust reference
    /// into that memory may be live.
    pub unsafe fn unmap(
        &self,
        base: VAddr,
        size: usize,
        op_children: VmAddressRegionOpChildren,
    ) -> Result<(), Status> {
        self.canary.assert();

        let size = size.wrapping_add(kernel_page::MASK) & !kernel_page::MASK;
        if size == 0 || !kernel_page::is_page_rounded(base.0) {
            hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }

        ksync::lock!(let mut region_guard = self.region_lock().lock());
        ksync::lock!(let mut guard = self.lock().lock());
        if self.state_locked(guard.token()) != LifeCycleState::Alive {
            hint::cold_path();
            return Err(Status::BAD_STATE);
        }

        // SAFETY: `size` is not zero, `base` and `size` are page aligned, nothing relies on
        // `[base, base + size)`, or on the rest of any large page it partly covers, staying
        // mapped, and no Rust reference into that memory is live.
        unsafe {
            self.unmap_internal_locked(
                region_guard.as_mut().token_mut(),
                guard.as_mut().token_mut(),
                base,
                size,
                op_children == VmAddressRegionOpChildren::Yes, /* can_destroy_regions */
            )
        }
    }

    /// Implementation for `unmap()` and `overwrite_vm_mapping_locked()` that does not acquire
    /// the region and aspace locks. If `can_destroy_regions` is true, then this may destroy
    /// VMARs that it completely covers.
    ///
    /// # Safety
    ///
    /// `size` is not zero, `base` and `size` are page aligned, nothing may access
    /// `[base, base + size)`, or the rest of any large page it partly covers, in a way that relies
    /// on it staying mapped, and no Rust reference into that memory may be live.
    unsafe fn unmap_internal_locked(
        &self,
        region_token: &mut LockToken<'_, VmAspaceRegionLockClass>,
        aspace_token: &mut LockToken<'_, VmAspaceLockClass>,
        base: VAddr,
        size: usize,
        can_destroy_regions: bool,
    ) -> Result<(), Status> {
        if !self.is_in_range(base, size) {
            hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }

        if self.is_empty(aspace_token) {
            return Ok(());
        }

        // Any unmap spanning the vDSO code mapping is verboten.
        if self.aspace().intersects_vdso_code_locked(aspace_token, base, size) {
            hint::cold_path();
            return Err(Status::ACCESS_DENIED);
        }

        debug_assert!(size > 0);
        let end_addr_byte = base.0.checked_add(size - 1).expect("range end overflows");

        // Check if we're partially spanning a subregion, or aren't allowed to
        // destroy regions and are spanning a region, and bail if we are.
        // SAFETY: `self` is live and both locks are held while `next` is used. The region list of
        // `self` is reached other than through `next` only by `VmMapping::unmap_locked` when `next`
        // is dropped before the call, that is when `unmap_end_byte` is `end_addr_byte` and not
        // `curr_end_byte`, and the loop then breaks or returns.
        let mut next =
            RegionCursorMut::include_or_higher(unsafe { self.tree_mut_unchecked() }, base);
        let mut itr = next.as_cursor();
        while let Some(curr) = itr.get() {
            if curr.base().0 > end_addr_byte {
                break;
            }
            debug_assert!(curr.lock_is_held());
            debug_assert!(curr.size() > 0);
            let itr_end_byte =
                curr.base().0.checked_add(curr.size() - 1).expect("region end overflows");
            if !curr.is_mapping()
                && (!can_destroy_regions || curr.base().0 < base.0 || itr_end_byte > end_addr_byte)
            {
                hint::cold_path();
                return Err(Status::INVALID_ARGS);
            }
            itr.move_next();
        }

        while let Some(curr_region) = next.get() {
            if curr_region.base().0 > end_addr_byte {
                break;
            }

            debug_assert!(curr_region.lock_is_held());
            debug_assert!(curr_region.region_lock_is_held());

            assert!(curr_region.size() > 0);
            let curr_end_byte = curr_region
                .base()
                .0
                .checked_add(curr_region.size() - 1)
                .expect("region end overflows");
            let unmap_base = curr_region.base().0.max(base.0);
            let unmap_end_byte = curr_end_byte.min(end_addr_byte);
            assert!(unmap_base <= unmap_end_byte);
            let unmap_size =
                (unmap_end_byte - unmap_base).checked_add(1).expect("unmap size overflows");
            if unmap_base == curr_region.base().0 && unmap_size == curr_region.size() {
                // SAFETY: `next` points at `curr_region` in the region list of `self`, its parent.
                // `next` is exclusive and does not alias any other cursor or reference into that
                // list for the duration of the call: `itr`, the only other cursor, is not used
                // after the first loop, and `curr_region`, borrowed from `next`, is not used after
                // the `RefPtr` is made from it.
                if let Err(status) = unsafe {
                    curr_region.to_owned().destroy_locked(
                        region_token,
                        aspace_token,
                        Some(&mut next),
                    )
                } {
                    hint::cold_path();
                    debug_assert!(status == Status::NO_MEMORY);
                    return Err(status);
                }
            } else {
                // Already validated in the loop above that the only kind of region we can partially
                // span is a mapping.
                let mapping = RefPtr::from_ref(
                    curr_region.mapping_ref().expect("partially spanned region must be a mapping"),
                );
                // Unmapping can fail if an allocation needed to happen. Nothing can be done to
                // rollback here so the only option is to propagate the `Status::NO_MEMORY` up. If
                // this is happening in response to a user request then they will most likely panic,
                // as users have no ability to resolve `Status::NO_MEMORY`.
                // `next` is passed only if the unmapped range ends at the end of `mapping`.
                let ends_at_mapping_end = unmap_end_byte == curr_end_byte;
                // A prefix or middle unmap splits `mapping` and so ends the range, as
                // `unmap_end_byte` is then `end_addr_byte`, and the loop breaks below.
                debug_assert!(ends_at_mapping_end || unmap_end_byte == end_addr_byte);
                if ends_at_mapping_end {
                    // SAFETY: `unmap_size` is not zero, `unmap_base` and `unmap_size` are page
                    // aligned, `[unmap_base, unmap_base + unmap_size)` is a strict subrange of
                    // `mapping`, and nothing relies on that range, or on the rest of any large
                    // page it partly covers, staying mapped, and no Rust reference into that
                    // memory is live. `next` points at `mapping` in the region list of `self`,
                    // its parent. It is exclusive and does not alias any other cursor or
                    // reference into that list for the duration of the call: `itr` is not used
                    // after the first loop, and `curr_region`, borrowed from `next`, is not used
                    // after `mapping` is made from it (`mapping` is an owned `RefPtr`).
                    if let Err(status) = unsafe {
                        VmMapping::unmap_locked(
                            &mapping,
                            region_token,
                            aspace_token,
                            unmap_base,
                            unmap_size,
                            Some(&mut next),
                        )
                    } {
                        hint::cold_path();
                        assert!(status == Status::NO_MEMORY);
                        return Err(status);
                    }
                    if unmap_end_byte == end_addr_byte {
                        break;
                    }
                } else {
                    // The split may leave `next` dangling, so move it out of scope before the
                    // call, where the compiler rejects any later use. The loop breaks right
                    // after, as `unmap_end_byte` is `end_addr_byte`.
                    #[expect(clippy::drop_non_drop, reason = "ends the cursor's scope on purpose")]
                    drop(next);
                    // SAFETY: `unmap_size` is not zero, `unmap_base` and `unmap_size` are page
                    // aligned, `[unmap_base, unmap_base + unmap_size)` is a strict subrange of
                    // `mapping`, and nothing relies on that range, or on the rest of any large
                    // page it partly covers, staying mapped, and no Rust reference into that
                    // memory is live. No cursor is passed, and `next` is dropped.
                    if let Err(status) = unsafe {
                        VmMapping::unmap_locked(
                            &mapping,
                            region_token,
                            aspace_token,
                            unmap_base,
                            unmap_size,
                            None,
                        )
                    } {
                        hint::cold_path();
                        assert!(status == Status::NO_MEMORY);
                        return Err(status);
                    }
                    break;
                }
            }
        }

        Ok(())
    }

    /// Change protections on a subset of the region of memory in the containing
    /// address space. If the requested range overlaps with a subregion and `op_children` is `No`,
    /// `protect()` will fail, otherwise the mapping permissions in the subregion may only be
    /// reduced.
    ///
    /// # Safety
    ///
    /// The virtual address range `[base, base + size)`, and the rest of any page it partly covers,
    /// may have its permissions changed. Nothing may access that memory, or the rest of any large
    /// page it partly covers, in a way that relies on it staying mapped, and no Rust reference
    /// into it may be live.
    pub unsafe fn protect(
        &self,
        base: VAddr,
        size: usize,
        new_arch_mmu_flags: ArchMmuFlags,
        op_children: VmAddressRegionOpChildren,
    ) -> Result<(), Status> {
        self.canary.assert();

        let size = size.wrapping_add(kernel_page::MASK) & !kernel_page::MASK;
        if size == 0 || !kernel_page::is_page_rounded(base.0) {
            hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }

        ksync::lock!(let mut guard = self.lock().lock());
        let token = guard.as_mut().token_mut();
        if self.state_locked(token) != LifeCycleState::Alive {
            hint::cold_path();
            return Err(Status::BAD_STATE);
        }

        if !self.is_in_range(base, size) {
            hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }

        // Do not allow changing caching.
        if (new_arch_mmu_flags & ARCH_MMU_FLAG_CACHE_MASK) != 0 {
            hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }

        // The last byte of the range.
        let end_addr_byte = base.0.checked_add(size - 1).expect("range end overflows");

        // Check part of the range is not mapped, or the new permissions are invalid for some
        // mapping in the range.
        {
            let token = &*token;
            // SAFETY: The aspace lock is held and no region list is modified for the enumerator's
            // lifetime.
            let mut enumerator = unsafe {
                VmAddressRegionEnumerator::<MappingsOnly>::new(self, base.0, end_addr_byte, token)
            };
            let mut expected = base.0;
            while let Some((mapping, _)) = enumerator.next(token) {
                if mapping.base().0 > expected {
                    hint::cold_path();
                    return Err(Status::NOT_FOUND);
                }
                // The end of the mapping, which wraps to 0 for a mapping that ends at the top of
                // the address space, where no mapping follows.
                let end = mapping.base().0.wrapping_add(mapping.size());
                if !mapping.is_valid_mapping_flags(new_arch_mmu_flags) {
                    hint::cold_path();
                    return Err(Status::ACCESS_DENIED);
                }
                if self
                    .aspace()
                    .vdso_code_mapping_locked(token)
                    .is_some_and(|m| ptr::eq(m, mapping))
                {
                    hint::cold_path();
                    return Err(Status::ACCESS_DENIED);
                }
                if mapping.parent_locked(token) != Some(NonNull::from(self)) {
                    if op_children == VmAddressRegionOpChildren::No {
                        hint::cold_path();
                        return Err(Status::INVALID_ARGS);
                    }
                    // As this is a subregion we cannot increase its mapping flags, even if they
                    // might otherwise be permissible. A mapping might have multiple different
                    // protect regions so need to check all of them within the protection range.
                    // Already know that `expected` is within the mapping, calculate a length that
                    // is within the range of `mapping`.
                    let len = end_addr_byte.min(end.wrapping_sub(1)) - expected + 1;
                    mapping.enumerate_protection_ranges_locked(
                        token,
                        expected,
                        len,
                        move |_, _, flags| {
                            if (flags & new_arch_mmu_flags) != new_arch_mmu_flags {
                                hint::cold_path();
                                return Err(Status::ACCESS_DENIED);
                            }
                            Err(Status::NEXT)
                        },
                    )?;
                }
                expected = end;
            }
            // `expected == base.0` if no mapping was found: after a mapping `expected` is above
            // `base`, or 0 if that mapping ends at the top of the address space, as `base` is then
            // above 0. Otherwise `expected - 1` is the last byte covered.
            if expected == base.0 || expected.wrapping_sub(1) < end_addr_byte {
                hint::cold_path();
                return Err(Status::NOT_FOUND);
            }
        }

        // SAFETY: The aspace lock is held and no region list is modified for the enumerator's
        // lifetime.
        let mut enumerator = unsafe {
            VmAddressRegionEnumerator::<MappingsOnly>::new(self, base.0, end_addr_byte, token)
        };
        // SAFETY: The aspace lock (`token`) remains held and no region list is modified in this
        // loop, so `mapping` stays live for the duration of each iteration.
        while let Some((mapping, _)) = unsafe { enumerator.next_unbound(token) } {
            // The last byte of the current region.
            let curr_end_byte =
                mapping.base().0.checked_add(mapping.size() - 1).expect("mapping end overflows");
            let protect_base = mapping.base().0.max(base.0);
            let protect_end_byte = curr_end_byte.min(end_addr_byte);
            let protect_size =
                (protect_end_byte - protect_base).checked_add(1).expect("protect size overflows");

            // We need to mutate permissions on all the mappings in the requested range atomically
            // (except for failure due to `Status::NO_MEMORY`) and so the lock must be held
            // throughout.
            // SAFETY: `mapping` is `Alive`, as is every child the enumerator yields.
            // `protect_size` is not zero, `protect_base` and `protect_size` are page aligned,
            // `[protect_base, protect_base + protect_size)` is within `mapping` and may have its
            // permissions changed, and `new_arch_mmu_flags` has no cache flags and is valid for
            // `mapping`. Nothing relies on that range, or on the rest of any large page it partly
            // covers, staying mapped, and no Rust reference into that memory is live.
            if let Err(status) = unsafe {
                mapping.protect_locked(token, protect_base, protect_size, new_arch_mmu_flags)
            } {
                hint::cold_path();
                // We can error out only due to failed allocations. Other error conditions should
                // have already been checked above.
                assert!(status == Status::NO_MEMORY);
                // TODO(teisenbe): Try to work out a way to guarantee success, or
                // provide a full unwind?
                return Err(status);
            }
        }

        Ok(())
    }

    /// Apply `op` to VMO mappings in the specified range of pages.
    pub fn range_op(
        &self,
        op: RangeOpType,
        base: VAddr,
        len: usize,
        op_children: VmAddressRegionOpChildren,
        buffer: UserInOutPtr<u8>,
        buffer_size: usize,
    ) -> Result<(), Status> {
        self.canary.assert();
        if !buffer.is_null() || buffer_size != 0 {
            hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }
        let len = len.wrapping_add(kernel_page::MASK) & !kernel_page::MASK;
        if len == 0 || !kernel_page::is_page_rounded(base.0) {
            hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }

        if !self.is_in_range(base, len) {
            hint::cold_path();
            return Err(Status::OUT_OF_RANGE);
        }

        let (last_addr, overflowed) = base.0.overflowing_add(len);
        assert!(!overflowed);

        ksync::lock!(let mut guard = self.lock().lock());
        // Capture the validation that we need to do whenever the lock is acquired.
        let validate = |token: &LockToken<'_, VmAspaceLockClass>| -> Result<(), Status> {
            if self.state_locked(token) != LifeCycleState::Alive {
                hint::cold_path();
                return Err(Status::BAD_STATE);
            }

            // Don't allow any operations on the vDSO code mapping.
            if self.aspace().intersects_vdso_code_locked(token, base, len) {
                hint::cold_path();
                return Err(Status::ACCESS_DENIED);
            }
            Ok(())
        };
        validate(guard.token())?;

        // SAFETY: The aspace lock is held, and no region list is modified, except while the
        // enumerator is paused.
        let mut enumerator = unsafe {
            VmAddressRegionEnumerator::<MappingsOnly>::new(self, base.0, last_addr, guard.token())
        };
        let mut expected = base.0;
        while let Some((region_or_mapping, _)) = enumerator.next(guard.token()) {
            // Presently we hold the lock, so we know that `region_or_mapping` is valid, but we want
            // to use this outside of the lock later on, and so we must upgrade it to a `RefPtr`.
            let mapping = RefPtr::from_ref(region_or_mapping);

            // It's possible the mapping's base is less than `expected` if the first mapping is not
            // precisely aligned to the start of our range. After that its base should always be
            // `expected`, and if it's greater then there is a gap and this is considered an error.
            if mapping.base().0 > expected {
                hint::cold_path();
                return Err(Status::BAD_STATE);
            }
            // We should only have been called if we were at least partially in range.
            debug_assert!(mapping.is_in_range(VAddr(expected), 1));
            let mapping_offset = expected - mapping.base().0;
            let vmo_offset = mapping.object_offset() + mapping_offset as u64;

            // Should only have been called for a non-zero range.
            debug_assert!(last_addr > expected);

            let total_remain = last_addr - expected;
            debug_assert!(mapping.size() > mapping_offset);
            let max_in_mapping = mapping.size() - mapping_offset;

            let size = total_remain.min(max_in_mapping);

            let vmo = mapping.live_object_locked(guard.token()).clone();

            enumerator.pause(guard.token());
            // The commit, decommit and prefetch ops check the maximal permissions of the mapping
            // and can be thought of as acting as if they perform a protect to add read or write
            // permissions. Since protect to add permissions through a parent VMAR is not valid we
            // similarly forbid this notional protect by not allowing these operations if acting
            // through a sub-VMAR, regardless of whether `op_children` is otherwise allowed.
            if (matches!(op, RangeOpType::Commit | RangeOpType::Decommit | RangeOpType::Prefetch)
                || op_children == VmAddressRegionOpChildren::No)
                && mapping.parent_locked(guard.token()) != Some(NonNull::from(self))
            {
                hint::cold_path();
                return Err(Status::INVALID_ARGS);
            }
            // The zero op requires that the memory in the target range is currently writable.
            if op == RangeOpType::Zero
                && mapping.parent_locked(guard.token()) != Some(NonNull::from(self))
            {
                mapping.enumerate_protection_ranges_locked(
                    guard.token(),
                    expected,
                    size,
                    |_, _, flags| {
                        if (flags & ARCH_MMU_FLAG_PERM_WRITE) == 0 {
                            hint::cold_path();
                            return Err(Status::ACCESS_DENIED);
                        }
                        Err(Status::NEXT)
                    },
                )?;
            }

            let result = guard.as_mut().call_unlocked(move || {
                let result =
                    Self::range_op_on_mapping(op, &mapping, &vmo, mapping_offset, vmo_offset, size);
                // Drop our references while the lock is released: the mapping may have been
                // destroyed and the VMO closed meanwhile, leaving these as the last references.
                drop(vmo);
                drop(mapping);
                result
            });
            // Since the lock was dropped we must re-validate before doing anything else.
            validate(guard.token())?;
            // SAFETY: The aspace lock is held, and no region list is modified, until the enumerator
            // is paused again or dropped.
            unsafe { enumerator.resume(guard.token()) };

            result?;
            expected += size;
        }

        // Check if there was a gap right at the end of the range.
        if expected < last_addr {
            hint::cold_path();
            return Err(Status::BAD_STATE);
        }
        Ok(())
    }

    /// Applies `op` to `size` bytes of `mapping` from `mapping_offset`, which maps `vmo` from
    /// `vmo_offset`. This is a separate function so that `range_op` can move its references to
    /// the mapping and VMO into the unlocked call and drop them there, not under the aspace lock.
    ///
    /// The aspace lock must not be held.
    fn range_op_on_mapping(
        op: RangeOpType,
        mapping: &VmMapping,
        vmo: &VmObject,
        mapping_offset: usize,
        vmo_offset: u64,
        size: usize,
    ) -> Result<(), Status> {
        debug_assert!(!mapping.lock_is_held());
        // For fault-beyond-stream-size mappings, ensure there are no gaps due to the stream
        // size being less than the end of the mapping. User synchronization is required
        // for the observable result to be defined, as the stream size is a user managed
        // property & not guaranteed atomic to the VMO.
        if mapping.flags() & flag::FAULT_BEYOND_STREAM_SIZE != 0 {
            let paged = vmo.as_paged().expect("vmo must be paged");
            let stream_size = paged.saturating_stream_size().expect("stream_size must be set");
            if vmo_offset > stream_size {
                hint::cold_path();
                return Err(Status::OUT_OF_RANGE);
            }
            if size as u64 > stream_size - vmo_offset {
                hint::cold_path();
                return Err(Status::OUT_OF_RANGE);
            }
        }
        match op {
            RangeOpType::Commit => {
                if !mapping.is_valid_mapping_flags(ARCH_MMU_FLAG_PERM_WRITE) {
                    hint::cold_path();
                    Err(Status::ACCESS_DENIED)
                } else {
                    vmo.commit_range(vmo_offset, size as u64)?;
                    mapping.map_range(
                        mapping_offset,
                        size,
                        /*commit=*/ false,
                        /*ignore_existing=*/ true,
                    )
                }
            }
            RangeOpType::Decommit => {
                // Decommit zeroes pages of the VMO, equivalent to writing to it.
                // Check that the mapping is currently writable, or could be made
                // writable.
                if !mapping.is_valid_mapping_flags(ARCH_MMU_FLAG_PERM_WRITE) {
                    hint::cold_path();
                    Err(Status::ACCESS_DENIED)
                } else {
                    vmo.decommit_range(vmo_offset, size as u64)
                }
            }
            RangeOpType::MapRange => mapping.map_range(
                mapping_offset,
                size,
                /*commit=*/ false,
                /*ignore_existing=*/ true,
            ),
            RangeOpType::Zero => {
                if !mapping.is_valid_mapping_flags(ARCH_MMU_FLAG_PERM_WRITE) {
                    hint::cold_path();
                    Err(Status::ACCESS_DENIED)
                } else {
                    vmo.zero_range(vmo_offset, size as u64)
                }
            }
            RangeOpType::AlwaysNeed => {
                vmo.hint_range(vmo_offset, size as u64, EvictionHint::AlwaysNeed)?;
                mapping.map_range(
                    mapping_offset,
                    size,
                    /*commit=*/ false,
                    /*ignore_existing=*/ true,
                )
            }
            RangeOpType::DontNeed => {
                vmo.hint_range(vmo_offset, size as u64, EvictionHint::DontNeed)
            }
            RangeOpType::Prefetch => {
                if !mapping.is_valid_mapping_flags(ARCH_MMU_FLAG_PERM_READ) {
                    hint::cold_path();
                    Err(Status::ACCESS_DENIED)
                } else {
                    vmo.prefetch_range(vmo_offset, size as u64)?;
                    mapping.map_range(
                        mapping_offset,
                        size,
                        /*commit=*/ false,
                        /*ignore_existing=*/ true,
                    )
                }
            }
        }
    }

    /// Reserves a memory region within this VMAR. The region is already mapped in the page table
    /// with `arch_mmu_flags`. The VMAR creates a VmMapping for the region even though no physical
    /// pages need to be allocated for it.
    ///
    /// # Safety
    ///
    /// `self` is in the kernel aspace, only the current CPU is online, and `arch_mmu_flags` must
    /// be valid kernel MMU flags for `[base, base + size)`. Nothing may access
    /// `[base, base + size)` in a way that `arch_mmu_flags` does not permit; no Rust reference
    /// into `[base, base + size)` may be live if `arch_mmu_flags` grants no permissions, and no
    /// mutable Rust reference into it may be live if `arch_mmu_flags` is not writable. If
    /// splitting a partly covered large page may perform break-before-make, nothing may access
    /// the rest of that large page in a way that relies on it staying mapped, and no Rust
    /// reference into the rest of that large page may be live.
    pub unsafe fn reserve_space(
        &self,
        name: &NameArray<ZX_MAX_NAME_LEN>,
        base: VAddr,
        size: usize,
        arch_mmu_flags: ArchMmuFlags,
    ) -> Result<(), Status> {
        self.canary.assert();
        assert!(kernel_page::is_page_rounded(base.0) && kernel_page::is_page_rounded(size));
        if !self.is_in_range(base, size) {
            hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }
        let offset = base.0 - self.base().0;
        // We need a zero-length VMO to pass into create_vm_mapping so that a VmMapping would be
        // created. The VmMapping is already mapped to physical pages in start.S.
        // We would never call map_range on the VmMapping, thus the VMO would never actually
        // allocate any physical pages and we would never modify the PTE except for the permission
        // change below caused by protect.
        let vmo = VmObjectPaged::create(pmm::ALLOC_FLAG_ANY, 0, 0)?;
        let _ = vmo.vmo().set_name(name);

        // Set the cache policy on the VMO to match arch_mmu_flags to squelch a warning elsewhere
        // when the mapping is created.
        let cache_policy = match arch_mmu_flags & ARCH_MMU_FLAG_CACHE_MASK {
            ARCH_MMU_FLAG_UNCACHED => Some(ZX_CACHE_POLICY_UNCACHED),
            ARCH_MMU_FLAG_UNCACHED_DEVICE => Some(ZX_CACHE_POLICY_UNCACHED_DEVICE),
            ARCH_MMU_FLAG_WRITE_COMBINING => Some(ZX_CACHE_POLICY_WRITE_COMBINING),
            ARCH_MMU_FLAG_CACHED => None, // nop
            _ => panic!("unhandled arch_mmu_flags {:#x}", arch_mmu_flags),
        };
        if let Some(cache_policy) = cache_policy {
            // SAFETY: `vmo` is a newly created zero-length, non-resizable `VmObjectPaged` that
            // never owns physical pages, and any mapping of `vmo` enforces `cache_policy`.
            let _ = unsafe { vmo.set_mapping_cache_policy(cache_policy as ArchMmuFlags) };
        }

        // allocate a region and put it in the aspace list.
        // Need to set flag::DEBUG_DYNAMIC_KERNEL_MAPPING since we are 'cheating' with this
        // fake zero-length VMO and so the checks that the pages in that VMO are pinned would
        // otherwise fail.
        let _r = self.create_vm_mapping_no_overwrite(
            offset,
            size,
            0,
            flag::SPECIFIC | flag::DEBUG_DYNAMIC_KERNEL_MAPPING,
            VmObjectPaged::into_vm_object(vmo),
            0,
            arch_mmu_flags,
        )?;
        // Directly invoke a protect on the hardware aspace to modify the protection of the existing
        // mappings. If the desired protection flags is "no permissions" then we need to use unmap
        // instead of protect since a mapping with no permissions is not valid on most
        // architectures.
        let arch_aspace = self.aspace().arch_aspace();
        if (arch_mmu_flags & ARCH_MMU_FLAG_PERM_RWX_MASK) == 0 {
            // SAFETY: The kernel aspace is initialized and not unified, `[base, base + size)` is
            // within it, nothing relies on the range staying mapped, and no Rust reference into it
            // is live. If splitting a partly covered large page performs break-before-make, nothing
            // relies on the rest of that large page staying mapped and no Rust reference into it
            // is live.
            unsafe { arch_aspace.unmap(base.0, size / kernel_page::SIZE, ARCH_UNMAP_OPTION_NONE) }
        } else {
            // This method should only be called during early system init prior to the bringup of
            // other CPUs. In this case it is safe to allow the protect operations to temporarily
            // enlarge.
            if cfg!(debug_assertions) {
                let online = get_online_mask();
                let curr = curr_cpu_num();
                debug_assert!(
                    (online & !cpu_num_to_mask(curr)) == 0,
                    "Online mask {} has more than current cpu {}",
                    online,
                    curr
                );
            }
            // SAFETY: The kernel aspace is initialized and not unified, and `arch_mmu_flags` are
            // valid kernel MMU flags for `[base, base + size)`. Only the current CPU is online,
            // and if splitting a partly covered large page performs break-before-make, nothing
            // relies on the rest of that large page staying mapped and no Rust reference into it
            // is live.
            unsafe {
                arch_aspace.protect(
                    base.0,
                    size / kernel_page::SIZE,
                    arch_mmu_flags,
                    ARCH_UNMAP_OPTION_ENLARGE,
                )
            }
        }
    }

    /// Traverses this vmar (and any sub-vmars) starting at this node, in depth-first pre-order. See
    /// `VmEnumerator` for more details. If this vmar is not alive (in the `LifeCycleState` sense)
    /// or otherwise not enumerable this returns `Err(Status::BAD_STATE)`, otherwise the result of
    /// enumeration is returned.
    pub fn enumerate_children<E: VmEnumerator + ?Sized>(&self, ve: &mut E) -> Result<(), Status> {
        self.canary.assert();
        ksync::lock!(let mut guard = self.lock().lock());
        if self.state_locked(guard.token()) != LifeCycleState::Alive {
            hint::cold_path();
            return Err(Status::BAD_STATE);
        }
        match ve.on_vm_address_region(self, 0, guard.as_mut()) {
            Status::NEXT => {}
            Status::STOP => return Ok(()),
            status => return Err(status),
        }
        // SAFETY: The aspace lock is held, and no region list is modified, except while the
        // enumerator is paused.
        let mut enumerator = unsafe {
            VmAddressRegionEnumerator::<VmarsAndMappings>::new(self, 0, usize::MAX, guard.token())
        };
        while let Some((region_or_mapping, depth)) = enumerator.next(guard.token()) {
            let region_or_mapping = region_or_mapping.to_owned();
            enumerator.pause(guard.token());
            let status = match region_or_mapping.as_ref() {
                VmAddressRegionOrMapping::Mapping(mapping) => {
                    ve.on_vm_mapping(mapping, self, depth, guard.as_mut())
                }
                VmAddressRegionOrMapping::Region(vmar) => {
                    ve.on_vm_address_region(vmar, depth, guard.as_mut())
                }
            };
            drop(region_or_mapping);
            match status {
                Status::NEXT => {}
                Status::STOP => return Ok(()),
                status => return Err(status),
            }
            // SAFETY: The aspace lock is held, and no region list is modified, until the enumerator
            // is paused again or dropped.
            unsafe { enumerator.resume(guard.token()) };
        }
        Ok(())
    }
}

/// Guard passed to [`VmEnumerator`] callbacks representing the held root `VmAspace` lock.
pub type VmAspaceGuard<'a> = KMutexGuard<'a, VmAspaceLockClass, TrackedCriticalMutex>;

/// Interface for walking a `VmAspace`-rooted `VmAddressRegion`/`VmMapping` tree.
/// Implement this trait and pass an instance to `VmAddressRegion::enumerate_children()`.
/// `VmAddressRegion::enumerate_children()` will call the `on_*` methods in depth-first pre-order.
/// `Status::NEXT` and `Status::STOP` can be used to control iteration, with any other
/// status becoming the return value of this method. The root `VmAspace`'s lock is held during the
/// traversal and passed in to the callbacks as `guard`. A callback is permitted to temporarily drop
/// the lock, using `call_unlocked`; `enumerate_children` holds a `RefPtr` across each callback so
/// the passed references remain valid, with the caveat that after dropping the lock they might
/// refer to a dead, aka unmapped, object.
pub trait VmEnumerator {
    /// `depth` will be 0 for the root `VmAddressRegion`.
    fn on_vm_address_region(
        &mut self,
        _vmar: &VmAddressRegion,
        _depth: u32,
        _guard: Pin<&mut VmAspaceGuard<'_>>,
    ) -> Status {
        Status::NEXT
    }

    /// `vmar` is the parent of `map`.
    fn on_vm_mapping(
        &mut self,
        _map: &VmMapping,
        _vmar: &VmAddressRegion,
        _depth: u32,
        _guard: Pin<&mut VmAspaceGuard<'_>>,
    ) -> Status {
        Status::NEXT
    }
}

/// A list of regions ordered by virtual address.
///
/// TODO(https://fxbug.dev/503042881): The subregion helpers on `VmAddressRegion` are object
/// reference focused instead of cursor focused, which leads to a lot of theoretically redundant
/// `find` operations on the btree. These helpers, and the VMAR logic using them, should be
/// re-designed to be more cursor based.
type Tree = btree::BTree<usize, OwnedVmAddressRegionOrMapping, VmAddressRegionObserver>;
type Items<'a> = btree::LeafIter<'a, usize, OwnedVmAddressRegionOrMapping>;
type Owned = OwnedVmAddressRegionOrMapping;

zr::static_assert!(size_of::<Tree>() == 8);

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Tree>()
};

/// A cursor into a VMAR's region list.
#[derive(Clone, Copy)]
pub(super) struct RegionCursor<'a>(btree::Cursor<'a, usize, Owned, VmAddressRegionObserver>);

zr::static_assert!(size_of::<RegionCursor<'_>>() == 16);

impl<'a> RegionCursor<'a> {
    /// Returns a cursor that is not valid and points into no region list.
    #[inline]
    pub(super) const fn empty() -> Self {
        Self(btree::Cursor::empty())
    }

    /// Find the region that contains `base`, or if that doesn't exist, the first region that
    /// contains an address greater than `base`.
    fn include_or_higher(tree: &'a Tree, base: VAddr) -> Self {
        // Find the last region with a base at most `base`, which is the one that contains `base`
        // if any does.
        let mut itr = Self(tree.find_le(&base.0));
        if itr.excludes(base) {
            itr.move_next();
        }
        itr
    }

    /// Returns whether the cursor is before the first region, or `base` is above the region at
    /// the cursor.
    #[inline]
    fn excludes(&self, base: VAddr) -> bool {
        match self.get() {
            // The cursor is before the first region, so it excludes `base`; the caller moves it
            // forward to the first region.
            None => true,
            // If `base` isn't in this region, ignore it.
            Some(region) => base.0 >= region.base().0 && base.0 - region.base().0 >= region.size(),
        }
    }

    /// Returns a cursor to the first region with base strictly greater than `addr`, or an end
    /// cursor if no such region exists.
    #[inline]
    fn upper_bound(tree: &'a Tree, addr: VAddr) -> Self {
        Self(tree.upper_bound(&addr.0))
    }

    /// Returns the region or mapping at the cursor, or `None` if the cursor is not valid.
    ///
    /// This does not check the canary. Callers should consider calling `common_canary().assert()`
    /// on the result.
    #[inline]
    pub(super) fn get(&self) -> Option<VmAddressRegionOrMapping<'a>> {
        self.0.get().map(|(_, region)| region.as_ref())
    }

    #[inline]
    pub(super) fn is_valid(&self) -> bool {
        self.0.is_valid()
    }

    #[inline]
    pub(super) fn move_next(&mut self) {
        self.0.move_next();
    }

    /// Returns the cursor with the lifetime `'b` in place of `'a`, so that it can be stored in a
    /// structure that outlives the borrow of the region list it was found in.
    ///
    /// # Safety
    ///
    /// Let `vmar` be the VMAR whose region list the cursor points into (the cursor is empty, and
    /// the contract holds trivially, if it points into none). For every use of the result, of a
    /// copy of it, and of any region it returns, each of the following holds:
    ///
    /// 1. `vmar` is live, and is not freed before the use ends.
    /// 2. The aspace lock of `vmar.aspace()`, or its region lock, is held.
    /// 3. The region list of `vmar` is not modified, so the leaves the cursor moves over stay live
    ///    and unchanged.
    /// 4. The use ends before the lock is dropped or the region list may be modified, such as
    ///    before the enumerator pauses, at which point the cursor must have been replaced or
    ///    cleared: no use outlives the window in which 1 to 3 hold, even though `'b` does.
    #[inline]
    pub(super) unsafe fn unbind<'b>(self) -> RegionCursor<'b> {
        // SAFETY: `RegionCursor<'a>` and `RegionCursor<'b>` differ only in a lifetime, which has
        // no representation, so they have the same layout. The caller proves items 1 to 4, which
        // are all that `'a` stood for: the region list is live, locked and unmodified for each use.
        unsafe { mem::transmute::<RegionCursor<'a>, RegionCursor<'b>>(self) }
    }
}

/// An exclusive cursor into a VMAR's region list, which can remove or replace the child it points
/// at.
pub(super) struct RegionCursorMut<'a>(btree::CursorMut<'a, usize, Owned, VmAddressRegionObserver>);

impl<'a> RegionCursorMut<'a> {
    /// As [`RegionCursor::include_or_higher`], for a cursor that can remove or replace the child it
    /// points at.
    fn include_or_higher(tree: &'a mut Tree, base: VAddr) -> Self {
        // Find the last region with a base at most `base`, which is the one that contains `base`
        // if any does.
        let mut itr = Self(tree.find_le_mut(&base.0));
        if itr.as_cursor().excludes(base) {
            itr.move_next();
        }
        itr
    }

    /// Returns the region or mapping at the cursor, or `None` if the cursor is not valid.
    ///
    /// This does not check the canary. Callers should consider calling `common_canary().assert()`
    /// on the result.
    #[inline]
    fn get(&self) -> Option<VmAddressRegionOrMapping<'_>> {
        self.0.get().map(|(_, region)| region.as_ref())
    }

    #[inline]
    pub(super) fn move_next(&mut self) {
        self.0.move_next();
    }

    #[inline]
    fn as_cursor(&self) -> RegionCursor<'_> {
        RegionCursor(self.0.as_cursor())
    }

    /// Removes the child at the cursor and moves the cursor to its successor.
    ///
    /// # Safety
    ///
    /// The cursor points at a child, which is kept alive by another owning reference for the
    /// duration of the call.
    // Its tree removal and observer update would be copied into each of its callers.
    #[inline(never)]
    pub(super) unsafe fn remove(&mut self) {
        // SAFETY: The caller guarantees that the cursor points at a child.
        let removed = unsafe { self.0.remove_unchecked() };
        // The removed reference is not the last, so dropping it does not destroy the child.
        drop(removed);
    }

    /// Replace the child at the cursor in the region list with `region`.
    ///
    /// # Safety
    ///
    /// The cursor points at a child, which is kept alive by another owning reference for the
    /// duration of the call, and `region` is kept alive by its own owning reference, has the same
    /// base as that child, and does not overlap with any other child in the region list.
    #[inline(never)]
    pub(super) unsafe fn replace(&mut self, region: VmAddressRegionOrMapping<'_>) {
        // SAFETY: The caller guarantees that the cursor points at a child.
        let old = unsafe { self.0.replace_unchecked(region.to_owned()) };
        // The replaced reference is not the last, so dropping it does not destroy the child.
        drop(old);
    }
}

impl VmAddressRegion {
    #[inline]
    fn tree_locked<'a>(&'a self, _token: &'a LockToken<'_, VmAspaceLockClass>) -> &'a Tree {
        // SAFETY: `self` is live for `'a`. The aspace lock is held for `'a`, and the region list is
        // written only with both the aspace lock and the region lock held, so it is not modified
        // for `'a`.
        unsafe { &*self.subregions.get() }
    }

    #[inline]
    fn tree_locked_region<'a>(
        &'a self,
        _region_token: &'a LockToken<'_, VmAspaceRegionLockClass>,
    ) -> &'a Tree {
        // SAFETY: `self` is live for `'a`. The region lock is held for `'a`, and the region list is
        // written only with both the aspace lock and the region lock held, so it is not modified
        // for `'a`.
        unsafe { &*self.subregions.get() }
    }

    #[inline]
    fn tree_mut<'a>(
        &'a self,
        _region_token: &'a mut LockToken<'_, VmAspaceRegionLockClass>,
        _token: &'a mut LockToken<'_, VmAspaceLockClass>,
    ) -> &'a mut Tree {
        // SAFETY: Both locks are held, and the mutable token borrows keep every other reference to
        // the region list, which is reached only under one of these locks, from being made for
        // `'a`.
        unsafe { self.tree_mut_unchecked() }
    }

    /// Returns the region list of `self` for a cursor that must stay usable while the lock tokens
    /// are passed on, such as one that the callee removes or replaces at.
    ///
    /// # Safety
    ///
    /// `self` is live and the aspace lock and the region lock are held for `'a`, and for `'a` the
    /// region list of `self` is reached other than through the result only after its last use.
    #[inline]
    unsafe fn tree_mut_unchecked<'a>(&self) -> &'a mut Tree {
        // SAFETY: `self` is live and both locks are held for `'a`, and the region list is reached
        // other than through the result only after its last use.
        unsafe { &mut *self.subregions.get() }
    }

    /// Finds the child of `self` that contains `addr`, if any.
    #[inline(always)]
    fn find_subregion<'a>(
        &'a self,
        token: &'a LockToken<'_, VmAspaceLockClass>,
        addr: VAddr,
    ) -> Option<VmAddressRegionOrMapping<'a>> {
        // Find the last region with a base at most `addr`, which is the one that contains `addr`
        // if any does.
        let (_, region) = self.tree_locked(token).get_le(&addr.0)?;
        // Subregion size should never be zero unless during unmapping which should never overlap
        // with this operation.
        debug_assert!(region.size() > 0);
        let (region_end, overflowed) = region.base().0.overflowing_add(region.size() - 1);
        assert!(!overflowed);
        if region.base().0 > addr.0 || addr.0 > region_end {
            return None;
        }
        region.common_canary().assert();

        Some(region.as_ref())
    }

    /// Find the region that contains `base`, or if that doesn't exist, the first region that
    /// contains an address greater than `base`.
    pub(super) fn include_or_higher<'a>(
        &'a self,
        token: &'a LockToken<'_, VmAspaceLockClass>,
        base: VAddr,
    ) -> RegionCursor<'a> {
        RegionCursor::include_or_higher(self.tree_locked(token), base)
    }

    /// Insert `region` to the region list. On failure the region list is unmodified.
    ///
    /// # Safety
    ///
    /// `region` is kept alive by another owning reference for the duration of the call, and no
    /// child of `self` has the same base as `region`.
    #[inline]
    pub(super) unsafe fn insert_region(
        &self,
        region_token: &mut LockToken<'_, VmAspaceRegionLockClass>,
        token: &mut LockToken<'_, VmAspaceLockClass>,
        region: VmAddressRegionOrMapping<'_>,
    ) -> Result<(), Status> {
        let base = region.base();
        match self.tree_mut(region_token, token).insert_value(base.0, region.to_owned()) {
            Ok(()) => Ok(()),
            Err(err) => {
                hint::cold_path();
                debug_assert!(matches!(err, btree::InsertError::OutOfMemory(_)));
                Err(Status::NO_MEMORY)
            }
        }
    }

    /// Remove `region` from the list.
    ///
    /// # Safety
    ///
    /// `region` is a child of `self` and is kept alive by another owning reference for the
    /// duration of the call.
    pub(super) unsafe fn remove_region(
        &self,
        region_token: &mut LockToken<'_, VmAspaceRegionLockClass>,
        token: &mut LockToken<'_, VmAspaceLockClass>,
        region: &RegionOrMappingCommon,
    ) {
        // The removed reference is not the last, as the caller keeps `region` alive.
        let removed = self.tree_mut(region_token, token).remove_key(&region.base().0);
        assert!(removed);
    }

    /// Replace `prev` in the region list with `region`.
    ///
    /// # Safety
    ///
    /// `prev` is a child of `self` and is kept alive by another owning reference for the duration
    /// of the call, and `region` is kept alive by its own owning reference, has the same base as
    /// `prev`, and does not overlap with any other child of `self`.
    pub(super) unsafe fn replace_region(
        &self,
        region_token: &mut LockToken<'_, VmAspaceRegionLockClass>,
        token: &mut LockToken<'_, VmAspaceLockClass>,
        prev: &RegionOrMappingCommon,
        region: VmAddressRegionOrMapping<'_>,
    ) {
        assert!(prev.base() == region.base());
        let mut cursor =
            RegionCursorMut(self.tree_mut(region_token, token).find_mut(&prev.base().0));
        assert!(cursor.0.is_valid());
        // SAFETY: `cursor` is valid, so it points at `prev`, and the caller upholds the rest.
        unsafe { cursor.replace(region) };
    }

    /// Returns the regions immediately before and after `region`, a child of `self`.
    pub(super) fn neighbours_of<'a>(
        &'a self,
        token: &'a LockToken<'_, VmAspaceLockClass>,
        region: &RegionOrMappingCommon,
    ) -> (Option<VmAddressRegionOrMapping<'a>>, Option<VmAddressRegionOrMapping<'a>>) {
        let cursor = self.tree_locked(token).find(&region.base().0);
        debug_assert!(cursor.is_valid());
        (cursor.peek_prev().map(|(_, r)| r.as_ref()), cursor.peek_next().map(|(_, r)| r.as_ref()))
    }

    /// Returns whether the region list is empty.
    #[inline]
    pub(super) fn is_empty(&self, token: &LockToken<'_, VmAspaceLockClass>) -> bool {
        self.tree_locked(token).is_empty()
    }

    /// Check whether it would be valid to create a child in the range [base, base+size).
    fn is_range_available(
        &self,
        region_token: &LockToken<'_, VmAspaceRegionLockClass>,
        base: VAddr,
        size: usize,
    ) -> bool {
        debug_assert!(size > 0);

        // Find the first region with base > `base`. Since the region list has no
        // overlapping elements, we just need to check this one and the prior
        // child.

        let (prev, next) = self.upper_bound_neighbours(region_token, base);

        if let Some(p) = prev {
            let (prev_last_byte, overflowed) = p.base().0.overflowing_add(p.size() - 1);
            if overflowed {
                return false;
            }
            if prev_last_byte >= base.0 {
                return false;
            }
        }

        if let Some(n) = next {
            let (last_byte, overflowed) = base.0.overflowing_add(size - 1);
            if overflowed {
                return false;
            }
            if n.base().0 <= last_byte {
                return false;
            }
        }
        true
    }

    #[inline]
    pub(super) fn upper_bound_locked<'a>(
        &'a self,
        token: &'a LockToken<'_, VmAspaceLockClass>,
        addr: VAddr,
    ) -> RegionCursor<'a> {
        RegionCursor::upper_bound(self.tree_locked(token), addr)
    }

    /// Returns the regions immediately preceding and following the `upper_bound` of `addr` (i.e.,
    /// the last region with `base <= addr` and the first region with `base > addr`), if present.
    #[inline]
    fn upper_bound_neighbours<'a>(
        &'a self,
        region_token: &'a LockToken<'_, VmAspaceRegionLockClass>,
        addr: VAddr,
    ) -> (Option<VmAddressRegionOrMapping<'a>>, Option<VmAddressRegionOrMapping<'a>>) {
        let cursor = self.tree_locked_region(region_token).upper_bound(&addr.0);
        (cursor.peek_prev().map(|(_, r)| r.as_ref()), cursor.get().map(|(_, r)| r.as_ref()))
    }
}

struct FindSpotAtIndexFailed {
    candidate_spot_count: usize,
}

struct AlignedRange {
    base: usize,
    size: usize,
}

struct SpotSearch {
    target_index: usize,
    candidate_spot_count: usize,
    next_gap_start: usize,
    next_gap_overflow: bool,
    align_pow2: u8,
    size: usize,
    upper_limit: usize,
}

impl SpotSearch {
    /// Returns the number of addresses that satisfy the size and alignment in the given range,
    /// accounting for ranges that overlap the upper limit.
    #[inline(always)]
    fn spots_in_range(&self, aligned_base: usize, aligned_size: usize) -> usize {
        debug_assert!(aligned_base < self.upper_limit);

        let range_limit = aligned_base.saturating_add(aligned_size);
        let clamped_range_size = if range_limit < self.upper_limit {
            aligned_size
        } else {
            aligned_size.wrapping_sub(range_limit.wrapping_sub(self.upper_limit))
        };

        if clamped_range_size >= self.size {
            let diff = clamped_range_size.wrapping_sub(self.size);
            return diff.wrapping_shr(u32::from(self.align_pow2)).wrapping_add(1);
        }
        0
    }

    /// Returns the given range with the base aligned and the size adjusted to maintain the same
    /// end address. If the aligned base address is greater than the end address, the returned
    /// size is zero.
    #[inline(always)]
    fn align_range(&self, range_base: usize, range_size: usize) -> AlignedRange {
        let align = 1usize.wrapping_shl(u32::from(self.align_pow2));
        // Rounding up wraps to 0, as C++ `ROUNDUP` does, when `range_base` is within
        // `align - 1` of the top of the address space. `base_delta` is then
        // `2^64 - range_base`, which is at least `range_size` because the range does not wrap,
        // so `aligned_size` is 0 and the range holds no spot of the nonzero size searched for.
        let aligned_base = range_base.wrapping_add(align.wrapping_sub(1)) & !align.wrapping_sub(1);
        let base_delta = aligned_base.wrapping_sub(range_base);
        let aligned_size = range_size.saturating_sub(base_delta);
        AlignedRange { base: aligned_base, size: aligned_size }
    }

    /// Helper to process a gap and count our spots. Returns the spot if one was found.
    #[inline(always)]
    fn record_gap(&mut self, gap_base: usize, gap_size: usize) -> Option<VAddr> {
        let aligned_gap = self.align_range(gap_base, gap_size);
        if aligned_gap.base >= self.upper_limit {
            return None;
        }
        let spot_count = self.spots_in_range(aligned_gap.base, aligned_gap.size);
        self.candidate_spot_count = self.candidate_spot_count.wrapping_add(spot_count);
        if self.target_index < spot_count {
            let spot = aligned_gap
                .base
                .wrapping_add(self.target_index.wrapping_shl(u32::from(self.align_pow2)));
            return Some(VAddr(spot));
        }
        self.target_index = self.target_index.wrapping_sub(spot_count);
        None
    }

    /// Checks the gap before `min_addr` and stops if a spot is found or `upper_limit` is reached.
    #[inline(always)]
    fn check_leading_gap(&mut self, min_addr: usize) -> Result<(), Option<VAddr>> {
        let next_gap_start = self.next_gap_start;
        if next_gap_start < min_addr
            && let Some(spot) =
                self.record_gap(next_gap_start, min_addr.wrapping_sub(next_gap_start))
        {
            return Err(Some(spot));
        }
        if min_addr >= self.upper_limit { Err(None) } else { Ok(()) }
    }

    /// Called by the walk for handling an intermediate btree node.
    #[inline(always)]
    fn subtree(&mut self, state: &State) -> Result<SubtreeAction, Option<VAddr>> {
        let min_addr = state.min_addr();
        self.check_leading_gap(min_addr)?;
        if state.max_gap().is_some_and(|max_gap| max_gap < self.size) {
            // max_addr is inclusive, but next_gap_start is exclusive, so we add 1. Should this
            // overflow then that means we have reached the end of the possible address space
            // and will be handled when we check for trailing gaps at the end.
            let (next_gap_start, next_gap_overflow) = state.max_addr.overflowing_add(1);
            self.next_gap_start = next_gap_start;
            self.next_gap_overflow = next_gap_overflow;
            // This subtree has no gaps that would fit, so skip the entire subtree with
            // `SubtreeAction::Skip`.
            return Ok(SubtreeAction::Skip);
        }
        // Set next_gap_start to the start of the subtree as we are about to descend into it
        // and we previously processed any gap up to min_addr.
        self.next_gap_start = min_addr;
        Ok(SubtreeAction::Descend)
    }

    /// Called by the walk for handling leaf btree nodes.
    #[inline(always)]
    fn leaf(&mut self, state: &State, mut items: Items<'_>) -> Result<LeafAction, Option<VAddr>> {
        let min_addr = state.min_addr();
        self.check_leading_gap(min_addr)?;
        // No matter what happens, we will have processed till max_addr + 1. See `subtree` for
        // an explanation of +1 and overflow.
        let (next_gap_start, next_gap_overflow) = state.max_addr.overflowing_add(1);
        self.next_gap_start = next_gap_start;
        self.next_gap_overflow = next_gap_overflow;
        if state.max_gap().is_some_and(|max_gap| max_gap < self.size) {
            // No gaps in this leaf node that would fit, can skip the iteration and go to the
            // next node.
            return Ok(LeafAction::Continue);
        }
        let Some((_, mut prev)) = items.next() else {
            hint::cold_path();
            debug_assert!(false, "leaf is not empty");
            return Ok(LeafAction::Continue);
        };
        for (_, first) in items {
            let gap_start = prev.base().0.wrapping_add(prev.size());
            let gap_end = first.base().0;
            if gap_start < gap_end
                && let Some(spot) = self.record_gap(gap_start, gap_end.wrapping_sub(gap_start))
            {
                // Location found, can cease walking.
                return Err(Some(spot));
            }
            prev = first;
        }
        // Continue to the next node.
        Ok(LeafAction::Continue)
    }
}

impl VmAddressRegion {
    /// Returns the base address of an available spot in the address range that satisfies the given
    /// entropy, alignment, size, and upper limit requirements. If no spot is found that satisfies
    /// the given entropy (i.e. `target_index`), the number of candidate spots encountered is
    /// returned.
    ///
    /// See vm_address_region_observer.rs for an explanation of the augmented state used by
    /// this method to perform efficient tree traversal.
    #[expect(clippy::too_many_arguments)]
    fn find_spot_at_index(
        &self,
        region_token: &LockToken<'_, VmAspaceRegionLockClass>,
        target_index: usize,
        align_pow2: u8,
        size: usize,
        parent_base: VAddr,
        parent_size: usize,
        upper_limit: VAddr,
    ) -> Result<VAddr, FindSpotAtIndexFailed> {
        assert!(u32::from(align_pow2) < usize::BITS);
        let mut search = SpotSearch {
            target_index,
            // Track the number of candidate spots encountered.
            candidate_spot_count: 0,
            // As we iterate through regions we remember the end of the last allocated region as
            // the start of a potential gap.
            next_gap_start: parent_base.0,
            // Because an allocation can end at the very top of the 64-bit address space the
            // calculation of the logical start of the next gap (end + 1) could overflow. To assist
            // with debug validation we track this overflow explicitly.
            next_gap_overflow: false,
            align_pow2,
            size,
            upper_limit: upper_limit.0,
        };

        // The parent could be at the end of address space, so operate on its max_byte and not its
        // top to avoid overflow.
        let parent_max_byte = parent_base.0.wrapping_add(parent_size.wrapping_sub(1));
        // Walk the btree examining the augmented state to optimally skip irrelevant subtrees.
        let walk_res = self.tree_locked_region(region_token).walk(
            &mut search,
            SpotSearch::subtree,
            SpotSearch::leaf,
        );
        // Check if we already found a spot or if we need to consider any trailing gap.
        match walk_res {
            Err(Some(spot)) => return Ok(spot),
            Err(None) => {
                // Stopped at `upper_limit`; no trailing gap can start below `upper_limit`.
                return Err(FindSpotAtIndexFailed {
                    candidate_spot_count: search.candidate_spot_count,
                });
            }
            Ok(()) => {}
        }
        if search.next_gap_overflow {
            hint::cold_path();
            // The next gap should only overflow if the parent region is the end of the 64-bit
            // address space. There should also, therefore, not actually be any gap.
            assert!(parent_max_byte == usize::MAX);
            assert!(search.next_gap_start == 0);
        } else {
            // Any potential remaining gap has not wrapped.
            let next_gap_start = search.next_gap_start;
            if next_gap_start <= parent_max_byte {
                let remaining_size = parent_max_byte.wrapping_sub(next_gap_start).wrapping_add(1);
                if let Some(spot) = search.record_gap(next_gap_start, remaining_size) {
                    return Ok(spot);
                }
            }
        }
        Err(FindSpotAtIndexFailed { candidate_spot_count: search.candidate_spot_count })
    }

    /// Get the allocation spot that is free and large enough for the aligned size.
    #[expect(clippy::too_many_arguments)]
    fn get_alloc_spot(
        &self,
        region_token: &LockToken<'_, VmAspaceRegionLockClass>,
        align_pow2: u8,
        entropy: u8,
        size: usize,
        parent_base: VAddr,
        parent_size: usize,
        prng: Option<&Prng>,
        upper_limit: VAddr,
    ) -> Result<VAddr, Status> {
        // Ensure our candidate calculation shift will not overflow.
        debug_assert!(u32::from(entropy) < usize::BITS);

        // The number of addresses to consider based on the configured entropy.
        let max_candidate_spaces = 1usize << entropy;

        // We first pick an index in [0, max_candidate_spaces) and hope to find a spot there. If
        // the number of available spots is less than the selected index, the attempt fails,
        // returning the actual number of candidate spots found, and we try again in this smaller
        // range.
        //
        // This is mathematically equivalent to randomly picking a spot within
        // [0, candidate_spot_count) when selected_index < candidate_spot_count.
        //
        // Prove as following:
        // Define M = candidate_spot_count
        // Define N = max_candidate_spaces (M < N, otherwise we can randomly allocate any spot from
        // [0, max_candidate_spaces), thus allocate a specific slot has (1 / N) probability).
        // Define slot X0 where X0 belongs to [1, M].
        // Define event A: randomly pick a slot X in [1, N], N = X0.
        // Define event B: randomly pick a slot X in [1, N], N belongs to [1, M].
        // Define event C: randomly pick a slot X in [1, N], N = X0 when N belongs to [1, M].
        // P(C) = P(A | B)
        // Since when A happens, B definitely happens, so P(AB) = P(A)
        // P(C) = P(A) / P(B) = (1 / N) / (M / N) = (1 / M)
        // which is equal to the probability of picking a specific spot in [0, M).
        let mut selected_index = if let Some(prng) = prng {
            prng.rand_int(max_candidate_spaces as u64) as usize
        } else {
            0
        };

        let mut allocation_result = self.find_spot_at_index(
            region_token,
            selected_index,
            align_pow2,
            size,
            parent_base,
            parent_size,
            upper_limit,
        );
        if let Err(FindSpotAtIndexFailed { candidate_spot_count }) = allocation_result {
            if candidate_spot_count == 0 {
                hint::cold_path();
                return Err(Status::NO_RESOURCES);
            }

            // If the number of available spaces is smaller than the selected index, pick again
            // from the available range.
            debug_assert!(candidate_spot_count < max_candidate_spaces);
            let prng = prng.expect("index 0 failed with candidate spots");
            selected_index = prng.rand_int(candidate_spot_count as u64) as usize;
            allocation_result = self.find_spot_at_index(
                region_token,
                selected_index,
                align_pow2,
                size,
                parent_base,
                parent_size,
                upper_limit,
            );
        }

        let Ok(alloc_spot) = allocation_result else {
            panic!("no spot at the selected index");
        };
        if !is_rounded(alloc_spot.0, 1usize << align_pow2) {
            #[cold]
            #[inline(never)]
            fn panic_unaligned_spot(size: usize, align_pow2: u8, alloc_spot: usize) -> ! {
                panic!("size={size} align_pow2={align_pow2} alloc_spot={alloc_spot:x}");
            }
            panic_unaligned_spot(size, align_pow2, alloc_spot.0);
        }
        Ok(alloc_spot)
    }
}

/// # Safety
///
/// `this` points to an initialized region in storage returned by `allocate_exposed` to which no
/// reference remains, and is not used afterwards.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_vm_address_region_recycle(this: NonNull<VmAddressRegion>) {
    // SAFETY: `this` points to an initialized region in storage returned by `allocate_exposed` to
    // which no reference remains, and is not used afterwards.
    unsafe { VmAddressRegion::recycle(this) }
}

/// Unit tests for the region list of [`VmAddressRegion`].
#[cfg(ktest)]
#[unittest::suite(name = "vm_address_region_tests")]
mod tests {
    use crate::kernel::types::VAddr;
    use crate::vm::arch_vm_aspace::ARCH_MMU_FLAG_PERM_READ;
    use crate::vm::vm_address_region::{self as vmar, RegionOwner, VmAddressRegion};
    use crate::vm::vm_aspace::{Type, VmAspace, VmAspaceLockClass, VmAspaceRegionLockClass};
    use core::mem::DropGuard;
    use fbl::{NameArray, RefPtr};
    use ksync::{LockToken, lock};
    use page::SIZE as PAGE_SIZE_USIZE;
    use pin_init::stack_pin_init;
    use unittest::{
        assert_true, expect_eq, expect_err, expect_false, expect_ok, expect_true, unwrap_ok,
        unwrap_some,
    };
    use zx_status::Status;

    /// Tests `get_alloc_spot` deterministic gap selection when `prng` is `None`.
    #[test]
    fn region_list_get_alloc_spot_test() {
        let aspace = DropGuard::new(
            unwrap_some!(VmAspace::create(
                Type::User,
                &const { NameArray::from_bytes(b"test aspace") }
            )),
            |aspace| {
                let _ = aspace.destroy();
            },
        );
        let root_vmar = unwrap_some!(aspace.root_vmar());
        let size = 16 * PAGE_SIZE_USIZE;
        let vmar_flags =
            vmar::flag::CAN_MAP_SPECIFIC | vmar::flag::CAN_MAP_READ | vmar::flag::CAN_MAP_WRITE;
        let test_vmar = unwrap_ok!(root_vmar.create_sub_vmar(
            0,
            size,
            0,
            vmar_flags,
            &const { NameArray::from_bytes(b"test vmar") }
        ));
        let base = test_vmar.base();
        let align_pow2 = page::SHIFT as u8;

        let get_spot = |alloc_size: usize| {
            stack_pin_init!(let region_guard = test_vmar.region_lock().lock());
            test_vmar.get_alloc_spot(
                region_guard.token(),
                align_pow2,
                /*entropy=*/ 0,
                alloc_size,
                base,
                size,
                /*prng=*/ None,
                VAddr(usize::MAX),
            )
        };
        let insert_sub_vmar = |spot: VAddr, alloc_size: usize| {
            test_vmar.create_sub_vmar(
                spot.0 - base.0,
                alloc_size,
                0,
                vmar::flag::SPECIFIC | vmar_flags,
                &const { NameArray::from_bytes(b"sub vmar") },
            )
        };

        // Allocate 1 page, should be allocated at [+0, +PAGE_SIZE].
        let alloc_size = PAGE_SIZE_USIZE;
        let alloc_spot = unwrap_ok!(get_spot(alloc_size));
        expect_eq!(base.0, alloc_spot.0);
        let _r0 = unwrap_ok!(insert_sub_vmar(alloc_spot, alloc_size));

        // Manually insert a sub region at [+2*PAGE_SIZE, +3*PAGE_SIZE].
        let r_mid =
            unwrap_ok!(insert_sub_vmar(VAddr(base.0 + 2 * PAGE_SIZE_USIZE), PAGE_SIZE_USIZE));

        // Try to allocate 2 pages; since the gap is too small, we allocate at
        // [+3*PAGE_SIZE, +5*PAGE_SIZE].
        let alloc_size = 2 * PAGE_SIZE_USIZE;
        let alloc_spot = unwrap_ok!(get_spot(alloc_size));
        expect_eq!(base.0 + 3 * PAGE_SIZE_USIZE, alloc_spot.0);
        let _r1 = unwrap_ok!(insert_sub_vmar(alloc_spot, alloc_size));

        expect_ok!(r_mid.destroy());

        // After removing the region, we now have a gap at [+PAGE_SIZE, +3*PAGE_SIZE].
        let alloc_size = 2 * PAGE_SIZE_USIZE;
        let alloc_spot = unwrap_ok!(get_spot(alloc_size));
        expect_eq!(base.0 + PAGE_SIZE_USIZE, alloc_spot.0);
        let _r2 = unwrap_ok!(insert_sub_vmar(alloc_spot, alloc_size));

        // Now that all earlier gaps are filled, the next region should start at +5*PAGE_SIZE.
        let alloc_size = PAGE_SIZE_USIZE;
        let alloc_spot = unwrap_ok!(get_spot(alloc_size));
        expect_eq!(base.0 + 5 * PAGE_SIZE_USIZE, alloc_spot.0);
        let _r3 = unwrap_ok!(insert_sub_vmar(alloc_spot, alloc_size));

        // Allocate all the remaining space from [+6*PAGE_SIZE, base + size).
        let alloc_size = size - 6 * PAGE_SIZE_USIZE;
        let alloc_spot = unwrap_ok!(get_spot(alloc_size));
        expect_eq!(base.0 + 6 * PAGE_SIZE_USIZE, alloc_spot.0);

        expect_ok!(DropGuard::dismiss(aspace).destroy());
    }

    /// Tests `get_alloc_spot` returning `Status::NO_RESOURCES` when no gap fits.
    #[test]
    fn region_list_get_alloc_spot_no_memory_test() {
        let aspace = DropGuard::new(
            unwrap_some!(VmAspace::create(
                Type::User,
                &const { NameArray::from_bytes(b"test aspace") }
            )),
            |aspace| {
                let _ = aspace.destroy();
            },
        );
        let root_vmar = unwrap_some!(aspace.root_vmar());
        let size = 4 * PAGE_SIZE_USIZE;
        let vmar_flags =
            vmar::flag::CAN_MAP_SPECIFIC | vmar::flag::CAN_MAP_READ | vmar::flag::CAN_MAP_WRITE;
        let test_vmar = unwrap_ok!(root_vmar.create_sub_vmar(
            0,
            size,
            0,
            vmar_flags,
            &const { NameArray::from_bytes(b"test vmar") }
        ));
        let base = test_vmar.base();
        let align_pow2 = page::SHIFT as u8;

        let _sub = unwrap_ok!(test_vmar.create_sub_vmar(
            0,
            size - PAGE_SIZE_USIZE,
            0,
            vmar::flag::SPECIFIC | vmar_flags,
            &const { NameArray::from_bytes(b"sub vmar") },
        ));

        // There is only a 1 page gap, and we are asking for two pages, so `Status::NO_RESOURCES`
        // should be returned both without and with a PRNG.
        let alloc_size = 2 * PAGE_SIZE_USIZE;
        {
            stack_pin_init!(let region_guard = test_vmar.region_lock().lock());
            let res = test_vmar.get_alloc_spot(
                region_guard.token(),
                align_pow2,
                /*entropy=*/ 0,
                alloc_size,
                base,
                size,
                /*prng=*/ None,
                VAddr(usize::MAX),
            );
            expect_err!(res, Status::NO_RESOURCES);

            let res_prng = test_vmar.get_alloc_spot(
                region_guard.token(),
                align_pow2,
                /*entropy=*/ 8,
                alloc_size,
                base,
                size,
                Some(aspace.aslr_prng()),
                VAddr(usize::MAX),
            );
            expect_err!(res_prng, Status::NO_RESOURCES);
        }

        expect_ok!(DropGuard::dismiss(aspace).destroy());
    }

    /// Tests `get_alloc_spot` with a PRNG and VMAR spot allocation helpers.
    #[test]
    fn region_list_get_alloc_spot_prng_and_helpers_test() {
        let aspace = DropGuard::new(
            unwrap_some!(VmAspace::create(
                Type::User,
                &const { NameArray::from_bytes(b"test aspace") }
            )),
            |aspace| {
                let _ = aspace.destroy();
            },
        );
        let prng = aspace.aslr_prng();

        // Exercise `crypto::Prng::rand_int` bounds directly.
        expect_eq!(0, prng.rand_int(1));
        for bound in [2u64, 3, 7, 64, 1 << 20] {
            expect_true!(prng.rand_int(bound) < bound);
        }

        let root_vmar = unwrap_some!(aspace.root_vmar());
        let size = 4 * PAGE_SIZE_USIZE;
        let vmar_flags =
            vmar::flag::CAN_MAP_SPECIFIC | vmar::flag::CAN_MAP_READ | vmar::flag::CAN_MAP_WRITE;
        let test_vmar = unwrap_ok!(root_vmar.create_sub_vmar(
            0,
            size,
            0,
            vmar_flags,
            &const { NameArray::from_bytes(b"test vmar") }
        ));
        let base = test_vmar.base();
        let align_pow2 = page::SHIFT as u8;

        // Occupy [+PAGE_SIZE, +2*PAGE_SIZE), leaving 3 candidate 1-page spots:
        // [+0, +PAGE_SIZE), [+2*PAGE_SIZE, +3*PAGE_SIZE), and [+3*PAGE_SIZE, +4*PAGE_SIZE).
        let _occupied = unwrap_ok!(test_vmar.create_sub_vmar(
            PAGE_SIZE_USIZE,
            PAGE_SIZE_USIZE,
            0,
            vmar::flag::SPECIFIC | vmar_flags,
            &const { NameArray::from_bytes(b"occupied") },
        ));

        {
            stack_pin_init!(let region_guard = test_vmar.region_lock().lock());
            let token = region_guard.token();

            // With `entropy = 36`, `max_candidate_spaces = 1 << 36` while
            // `candidate_spot_count = 3`, exercising the two-pass retry path in `get_alloc_spot`
            // when `selected_index >= 3`.
            for _ in 0..8 {
                let spot = unwrap_ok!(test_vmar.get_alloc_spot(
                    token,
                    align_pow2,
                    /*entropy=*/ 36,
                    PAGE_SIZE_USIZE,
                    base,
                    size,
                    Some(prng),
                    VAddr(usize::MAX),
                ));
                expect_true!(
                    spot == base
                        || spot == VAddr(base.0 + 2 * PAGE_SIZE_USIZE)
                        || spot == VAddr(base.0 + 3 * PAGE_SIZE_USIZE)
                );
            }

            // Exercise `alloc_spot_locked_region` directly on `test_vmar`.
            let spot = unwrap_ok!(test_vmar.alloc_spot_locked_region(
                token,
                2 * PAGE_SIZE_USIZE,
                align_pow2,
                ARCH_MMU_FLAG_PERM_READ,
                VAddr(usize::MAX),
            ));
            expect_eq!(base.0 + 2 * PAGE_SIZE_USIZE, spot.0);

            let no_res = test_vmar.alloc_spot_locked_region(
                token,
                3 * PAGE_SIZE_USIZE,
                align_pow2,
                ARCH_MMU_FLAG_PERM_READ,
                VAddr(usize::MAX),
            );
            expect_err!(no_res, Status::NO_RESOURCES);

            // Exercise `upper_bound_neighbours` and `check_gap_locked_region` directly on both
            // the 1-page gap before `_occupied` and the 2-page gap after `_occupied`.
            let (before_first, after_first) =
                test_vmar.upper_bound_neighbours(token, VAddr(base.0 + PAGE_SIZE_USIZE - 1));
            expect_true!(before_first.is_none());
            expect_true!(after_first.is_some());
            expect_true!(
                test_vmar.check_gap_locked_region(
                    token,
                    before_first,
                    after_first,
                    base,
                    PAGE_SIZE_USIZE,
                    PAGE_SIZE_USIZE,
                    0,
                    ARCH_MMU_FLAG_PERM_READ,
                ) == Some(base)
            );
            expect_true!(
                test_vmar
                    .check_gap_locked_region(
                        token,
                        before_first,
                        after_first,
                        base,
                        PAGE_SIZE_USIZE,
                        2 * PAGE_SIZE_USIZE,
                        0,
                        ARCH_MMU_FLAG_PERM_READ,
                    )
                    .is_none()
            );

            let (before_second, after_second) =
                test_vmar.upper_bound_neighbours(token, VAddr(base.0 + 2 * PAGE_SIZE_USIZE));
            expect_true!(before_second.is_some());
            expect_true!(after_second.is_none());
            expect_true!(
                test_vmar.check_gap_locked_region(
                    token,
                    before_second,
                    after_second,
                    VAddr(base.0 + 2 * PAGE_SIZE_USIZE),
                    PAGE_SIZE_USIZE,
                    2 * PAGE_SIZE_USIZE,
                    0,
                    ARCH_MMU_FLAG_PERM_READ,
                ) == Some(VAddr(base.0 + 2 * PAGE_SIZE_USIZE))
            );
        }

        expect_ok!(DropGuard::dismiss(aspace).destroy());
    }

    struct TestRegionList {
        aspace: RefPtr<VmAspace>,
        regions: RefPtr<VmAddressRegion>,
    }

    impl TestRegionList {
        fn new() -> Option<Self> {
            // Destroys the aspace, which `root_vmar` keeps in a reference cycle, if
            // `RefPtr::pin_init` fails.
            let aspace = DropGuard::new(
                VmAspace::create(Type::User, &const { NameArray::from_bytes(b"test aspace") })?,
                |aspace| {
                    let _ = aspace.destroy();
                },
            );
            // SAFETY: The region is initialized by `RefPtr::pin_init`, in storage that
            // `allocate_uninit` returned.
            let init =
                unsafe { VmAddressRegion::new_root(&aspace, aspace.base(), aspace.size(), 0) };
            let regions = RefPtr::pin_init(init).ok()?;
            regions.trace_new();
            Some(Self { aspace: DropGuard::dismiss(aspace), regions })
        }

        fn insert_region(
            &self,
            region_token: &mut LockToken<'_, VmAspaceRegionLockClass>,
            token: &mut LockToken<'_, VmAspaceLockClass>,
            base: usize,
            size: usize,
        ) -> bool {
            // SAFETY: The region is initialized by `RefPtr::pin_init`, in storage that
            // `allocate_uninit` returned.
            let init = unsafe {
                VmAddressRegion::new(
                    base,
                    size,
                    0,
                    RegionOwner::Child(&self.regions),
                    &const { NameArray::from_bytes(b"test region") },
                )
            };
            let Ok(test_region) = RefPtr::pin_init(init) else {
                return false;
            };
            test_region.trace_new();
            if !self.regions.is_range_available(region_token, VAddr(base), size) {
                return false;
            }
            // SAFETY: `test_region` is kept alive by `test_region`, and no child of `self.regions`
            // overlaps `[base, base + size)`.
            unsafe {
                self.regions.insert_region(region_token, token, test_region.as_region_or_mapping())
            }
            .is_ok()
        }

        fn remove_region(
            &self,
            region_token: &mut LockToken<'_, VmAspaceRegionLockClass>,
            token: &mut LockToken<'_, VmAspaceLockClass>,
            base: usize,
        ) -> bool {
            let Some(region) = self.regions.find_subregion(token, VAddr(base)) else {
                return false;
            };
            let region = region.to_owned();
            // SAFETY: `region` is a child of `self.regions` and is kept alive by `region`.
            unsafe { self.regions.remove_region(region_token, token, &region) };
            true
        }
    }

    impl Drop for TestRegionList {
        fn drop(&mut self) {
            self.aspace.destroy().expect("aspace destroy");
        }
    }

    /// Tests `find_spot_at_index`.
    #[test]
    fn region_list_find_spot_at_index_test() {
        let test_list = unwrap_some!(TestRegionList::new());
        let regions = &*test_list.regions;
        lock!(let mut region_guard = regions.region_lock().lock());
        lock!(let mut guard = regions.lock().lock());
        let base: usize = 0xFFFF000000000000;
        let size: usize = 0x0001000000000000;
        // Set the align to be 0x1000.
        let align_pow2 = 12;
        // Allocate 1 page, should be allocated at [+0, +0x1000].
        let alloc_size = 0x1000;
        let result = regions.find_spot_at_index(
            region_guard.token(),
            /*target_index=*/ 0,
            align_pow2,
            alloc_size,
            VAddr(base),
            size,
            VAddr(usize::MAX),
        );
        let alloc_spot = unwrap_some!(result.ok());
        expect_eq!(base, alloc_spot.0);

        assert_true!(test_list.insert_region(
            region_guard.as_mut().token_mut(),
            guard.as_mut().token_mut(),
            alloc_spot.0,
            alloc_size,
        ));

        // Manually insert a sub region at [+0x2000, 0x3000].
        assert_true!(test_list.insert_region(
            region_guard.as_mut().token_mut(),
            guard.as_mut().token_mut(),
            base + 0x2000,
            alloc_size,
        ));

        // Try to allocate 2 pages, since the gap is too small, we would allocate at
        // [0x3000, 0x5000].
        let alloc_size = 0x2000;
        let result = regions.find_spot_at_index(
            region_guard.token(),
            /*target_index=*/ 0,
            align_pow2,
            alloc_size,
            VAddr(base),
            size,
            VAddr(usize::MAX),
        );
        let alloc_spot = unwrap_some!(result.ok());
        expect_eq!(base + 0x3000, alloc_spot.0);
        assert_true!(test_list.insert_region(
            region_guard.as_mut().token_mut(),
            guard.as_mut().token_mut(),
            alloc_spot.0,
            alloc_size,
        ));

        expect_true!(test_list.remove_region(
            region_guard.as_mut().token_mut(),
            guard.as_mut().token_mut(),
            base + 0x2000,
        ));

        // After we remove the region, we now have a gap at [0x1000, 0x3000].
        let alloc_size = 0x2000;
        let result = regions.find_spot_at_index(
            region_guard.token(),
            /*target_index=*/ 0,
            align_pow2,
            alloc_size,
            VAddr(base),
            size,
            VAddr(usize::MAX),
        );
        let alloc_spot = unwrap_some!(result.ok());
        expect_eq!(base + 0x1000, alloc_spot.0);
        assert_true!(test_list.insert_region(
            region_guard.as_mut().token_mut(),
            guard.as_mut().token_mut(),
            alloc_spot.0,
            alloc_size,
        ));

        // Now we have filled all the gaps, next region should start at 0x5000.
        let alloc_size = 0x1000;
        let result = regions.find_spot_at_index(
            region_guard.token(),
            /*target_index=*/ 0,
            align_pow2,
            alloc_size,
            VAddr(base),
            size,
            VAddr(usize::MAX),
        );
        let alloc_spot = unwrap_some!(result.ok());
        expect_eq!(base + 0x5000, alloc_spot.0);
        assert_true!(test_list.insert_region(
            region_guard.as_mut().token_mut(),
            guard.as_mut().token_mut(),
            alloc_spot.0,
            alloc_size,
        ));

        // Test for possible overflow cases. We try to allocate all the rest of the spaces. The
        // last region should be from [0x6000, base + size - 1], we should be able to find this
        // region and allocate all the size from it.
        let alloc_size = size - 0x6000;
        let result = regions.find_spot_at_index(
            region_guard.token(),
            /*target_index=*/ 0,
            align_pow2,
            alloc_size,
            VAddr(base),
            size,
            VAddr(usize::MAX),
        );
        let alloc_spot = unwrap_some!(result.ok());
        expect_eq!(base + 0x6000, alloc_spot.0);
    }

    /// Tests `find_spot_at_index` finding no candidate spot.
    #[test]
    fn region_list_find_spot_at_index_no_memory_test() {
        let test_list = unwrap_some!(TestRegionList::new());
        let regions = &*test_list.regions;
        lock!(let mut region_guard = regions.region_lock().lock());
        lock!(let mut guard = regions.lock().lock());
        let base: usize = 0xFFFF000000000000;
        let size: usize = 0x0001000000000000;
        // Set the align to be 0x1000.
        let align_pow2 = 12;

        assert_true!(test_list.insert_region(
            region_guard.as_mut().token_mut(),
            guard.as_mut().token_mut(),
            base,
            size - 0x1000,
        ));

        let alloc_size = 0x2000;
        // There is only a 1 page gap, and we are asking for two pages, so no candidate spot should
        // be found.
        let result = regions.find_spot_at_index(
            region_guard.token(),
            /*target_index=*/ 0,
            align_pow2,
            alloc_size,
            VAddr(base),
            size,
            VAddr(usize::MAX),
        );
        let failed = unwrap_some!(result.err());
        expect_eq!(0, failed.candidate_spot_count);
    }

    /// Tests `find_spot_at_index` with an upper limit below the first region.
    #[test]
    fn region_list_find_spot_at_index_upper_limit_test() {
        let test_list = unwrap_some!(TestRegionList::new());
        let regions = &*test_list.regions;
        lock!(let mut region_guard = regions.region_lock().lock());
        lock!(let mut guard = regions.lock().lock());
        let base: usize = 0xFFFF000000000000;
        let size: usize = 0x0001000000000000;
        // Set the align to be 0x1000.
        let align_pow2 = 12;

        assert_true!(test_list.insert_region(
            region_guard.as_mut().token_mut(),
            guard.as_mut().token_mut(),
            base + 0x8000,
            0x1000,
        ));

        let alloc_size = 0x1000;
        // The region starts above the upper limit of +0x6000, so the only candidate spots are the
        // 6 pages in [+0, +0x6000), and they are counted once.
        let result = regions.find_spot_at_index(
            region_guard.token(),
            /*target_index=*/ 5,
            align_pow2,
            alloc_size,
            VAddr(base),
            size,
            VAddr(base + 0x6000),
        );
        let alloc_spot = unwrap_some!(result.ok());
        expect_eq!(base + 0x5000, alloc_spot.0);

        let result = regions.find_spot_at_index(
            region_guard.token(),
            /*target_index=*/ 6,
            align_pow2,
            alloc_size,
            VAddr(base),
            size,
            VAddr(base + 0x6000),
        );
        let failed = unwrap_some!(result.err());
        expect_eq!(6, failed.candidate_spot_count);
    }

    /// Tests `find_subregion`.
    #[test]
    fn region_list_find_region_test() {
        let test_list = unwrap_some!(TestRegionList::new());
        let regions = &*test_list.regions;
        lock!(let mut region_guard = regions.region_lock().lock());
        lock!(let mut guard = regions.lock().lock());
        let base: usize = 0xFFFF000000000000;

        let region = regions.find_subregion(guard.token(), VAddr(base));
        expect_true!(region.is_none());

        assert_true!(test_list.insert_region(
            region_guard.as_mut().token_mut(),
            guard.as_mut().token_mut(),
            base + 0x1000,
            0x1000,
        ));

        let region = regions.find_subregion(guard.token(), VAddr(base + 1));
        expect_true!(region.is_none());

        let region = regions.find_subregion(guard.token(), VAddr(base + 0x1001));
        let region = unwrap_some!(region);
        expect_eq!(base + 0x1000, region.base().0);
        expect_eq!(0x1000, region.size());
    }

    /// Tests `include_or_higher`.
    #[test]
    fn region_list_include_or_higher_test() {
        let test_list = unwrap_some!(TestRegionList::new());
        let regions = &*test_list.regions;
        lock!(let mut region_guard = regions.region_lock().lock());
        lock!(let mut guard = regions.lock().lock());
        let base: usize = 0xFFFF000000000000;

        assert_true!(test_list.insert_region(
            region_guard.as_mut().token_mut(),
            guard.as_mut().token_mut(),
            base + 0x1000,
            0x1000,
        ));

        let itr = regions.include_or_higher(guard.token(), VAddr(base + 1));
        let region = unwrap_some!(itr.get());
        expect_eq!(base + 0x1000, region.base().0);
        expect_eq!(0x1000, region.size());

        let itr = regions.include_or_higher(guard.token(), VAddr(base + 0x1001));
        let region = unwrap_some!(itr.get());
        expect_eq!(base + 0x1000, region.base().0);
        expect_eq!(0x1000, region.size());

        let itr = regions.include_or_higher(guard.token(), VAddr(base + 0x2000));
        expect_false!(itr.is_valid());
    }

    /// Tests `upper_bound_locked`.
    #[test]
    fn region_list_upper_bound_test() {
        let test_list = unwrap_some!(TestRegionList::new());
        let regions = &*test_list.regions;
        lock!(let mut region_guard = regions.region_lock().lock());
        lock!(let mut guard = regions.lock().lock());
        let base: usize = 0xFFFF000000000000;

        assert_true!(test_list.insert_region(
            region_guard.as_mut().token_mut(),
            guard.as_mut().token_mut(),
            base + 0x1000,
            0x1000,
        ));

        let itr = regions.upper_bound_locked(guard.token(), VAddr(base + 0xFFF));
        let region = unwrap_some!(itr.get());
        expect_eq!(base + 0x1000, region.base().0);
        expect_eq!(0x1000, region.size());

        let itr = regions.upper_bound_locked(guard.token(), VAddr(base + 0x1000));
        expect_false!(itr.is_valid());
    }

    /// Tests `is_range_available`.
    #[test]
    fn region_list_is_range_available_test() {
        let test_list = unwrap_some!(TestRegionList::new());
        let regions = &*test_list.regions;
        lock!(let mut region_guard = regions.region_lock().lock());
        lock!(let mut guard = regions.lock().lock());
        let base: usize = 0xFFFF000000000000;

        assert_true!(test_list.insert_region(
            region_guard.as_mut().token_mut(),
            guard.as_mut().token_mut(),
            base + 0x1000,
            0x1000,
        ));
        assert_true!(test_list.insert_region(
            region_guard.as_mut().token_mut(),
            guard.as_mut().token_mut(),
            base + 0x3000,
            0x1000,
        ));

        let available = |base: usize, size: usize| {
            regions.is_range_available(region_guard.token(), VAddr(base), size)
        };
        expect_true!(available(base, 0x1000));
        expect_false!(available(base, 0x1001));
        expect_false!(available(base + 1, 0x1000));
        expect_true!(available(base + 0x2000, 1));
        expect_false!(available(base + 0x1FFF, 0x2000));

        expect_true!(available(0xFFFFFFFFFFFFFFFF, 1));
        expect_false!(available(base, 0x0001000000000000));
    }
}
