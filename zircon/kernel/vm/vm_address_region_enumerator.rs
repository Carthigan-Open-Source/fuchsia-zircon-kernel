// Copyright 2022 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use core::marker::PhantomData;
use core::{hint, mem, ptr};
use ksync::LockToken;

use super::vm_address_region::{
    LifeCycleState, OwnedVmAddressRegionOrMapping, RegionCursor, VmAddressRegion,
    VmAddressRegionOrMapping,
};
use super::vm_aspace::VmAspaceLockClass;
use super::vm_mapping::VmMapping;
use crate::kernel::types::VAddr;

pub(super) trait VmAddressRegionEnumeratorType {
    type Item<'b>;
    const YIELDS_VMARS: bool;

    fn from_mapping(mapping: &VmMapping) -> Self::Item<'_>;
    fn from_vmar(vmar: &VmAddressRegion) -> Option<Self::Item<'_>>;
}

/// Both vmars and mappings will be yielded in calls to `next`. Only vmars that are wholly
/// contained within the requested range will be yielded, and it is considered an error to
/// knowingly attempt an enumeration that partially overlaps any sub vmars.
pub(super) struct VmarsAndMappings;

impl VmAddressRegionEnumeratorType for VmarsAndMappings {
    type Item<'b> = VmAddressRegionOrMapping<'b>;
    const YIELDS_VMARS: bool = true;

    #[inline]
    fn from_mapping(mapping: &VmMapping) -> Self::Item<'_> {
        VmAddressRegionOrMapping::Mapping(mapping)
    }

    #[inline]
    fn from_vmar(vmar: &VmAddressRegion) -> Option<Self::Item<'_>> {
        Some(VmAddressRegionOrMapping::Region(vmar))
    }
}

/// Only mappings will be yielded in calls to `next`, and there are no restrictions on the kind
/// of range that can be specified.
pub(super) struct MappingsOnly;

impl VmAddressRegionEnumeratorType for MappingsOnly {
    type Item<'b> = &'b VmMapping;
    const YIELDS_VMARS: bool = false;

    #[inline]
    fn from_mapping(mapping: &VmMapping) -> Self::Item<'_> {
        mapping
    }

    #[inline]
    fn from_vmar(_vmar: &VmAddressRegion) -> Option<Self::Item<'_>> {
        None
    }
}

const START_DEPTH: u32 = 1;

enum PauseState {
    Unpaused,
    /// Paused before `region_or_mapping`, whose last address is `last_addr`. The last address is
    /// kept instead of the end, which is not a `usize` for a child that ends at the top of the
    /// address space.
    Paused {
        last_addr: usize,
        region_or_mapping: OwnedVmAddressRegionOrMapping,
    },
    /// Paused with nothing left to enumerate.
    PausedAtEnd,
}

/// The state of a [`VmAddressRegionEnumerator`] that does not depend on its type, so that
/// `pause` and `resume` are compiled once.
struct VmAddressRegionEnumeratorInner<'a> {
    /// # Safety
    ///
    /// While `Paused`, `region_or_mapping` is a child of `vmar` or of a VMAR below it for as long
    /// as it is alive.
    state: PauseState,
    min_addr: usize,
    max_addr: usize,
    /// # Safety
    ///
    /// `depth >= START_DEPTH`, and the VMAR whose region list `itr` points into is
    /// `depth - START_DEPTH` levels below `vmar`.
    depth: u32,
    /// Root vmar being enumerated.
    vmar: &'a VmAddressRegion,
    /// This iterator represents the object at which `next` should use to find the next item to
    /// return. An invalid `itr` therefore represents no next object, and means enumeration has
    /// finished.
    ///
    /// # Safety
    ///
    /// Empty while paused, or after enumeration has finished by ascending out of `vmar`'s region
    /// list. Otherwise a cursor into the region list of `vmar` or of a live VMAR below it, which is
    /// not modified while the enumerator is not paused.
    itr: RegionCursor<'a>,
}

/// Helper struct for performing enumeration of a VMAR.
///
/// The purpose of having a stateful enumerator is to have the option to not need to hold the aspace
/// lock over the entire enumeration, whilst guaranteeing forward progress and termination. If the
/// vmar is modified whilst enumeration is paused (due to dropping the lock or otherwise) then it is
/// not well defined whether the enumerator will return any new mappings. However, the enumerator
/// will never return `Dead` mappings, and will not return mappings in ranges it has already
/// enumerated.
///
/// Except between calls to `pause` and `resume`, the vmar should be considered immutable, and
/// sub-vmars and mappings should not be modified.
pub(super) struct VmAddressRegionEnumerator<'a, T> {
    inner: VmAddressRegionEnumeratorInner<'a>,
    _type: PhantomData<T>,
}

impl<'a, T: VmAddressRegionEnumeratorType> VmAddressRegionEnumerator<'a, T> {
    /// # Safety
    ///
    /// Until the enumerator is dropped, except between a call to `pause` and the next call to
    /// `resume`, the aspace lock is held and the region lists of `vmar` and of the VMARs below it
    /// are not modified.
    pub(super) unsafe fn new(
        vmar: &'a VmAddressRegion,
        min_addr: usize,
        max_addr: usize,
        token: &LockToken<'_, VmAspaceLockClass>,
    ) -> Self {
        // SAFETY: The cursor points into the region list of `vmar`, and each obligation of
        // `unbind` holds for every use of it:
        // 1. `vmar` is live, as the enumerator borrows it for `'a`.
        // 2. The aspace lock is held: `token` proves it now, and the contract of `new` keeps it
        //    held while the enumerator is unpaused, the only time `itr` is not empty.
        // 3. The contract of `new` gives that no region list of `vmar` or below is modified while
        //    the enumerator is unpaused.
        // 4. The cursor is stored only in `itr` (and the local `itr` below, which is used before
        //    `new` returns), and `pause` clears `itr` before the lock may be dropped or a list
        //    modified.
        let itr = unsafe { vmar.include_or_higher(token, VAddr(min_addr)).unbind() };
        if T::YIELDS_VMARS {
            // If enumerating vmars and mappings validate that, unless the range is empty, that any
            // vmar is wholly contained within the range. This will not catch all errors in users
            // potentially providing a range that only partially overlaps a vmar, but should catch
            // most accidental misuses.
            // This can only be tested here, and not when walking, since due to how pausing and
            // resuming works we may end up with a `min_addr` that is partially in a vmar, either
            // because the vmars were modified while paused or because we need to resume at a
            // mapping part way into a vmar.
            // `max_addr` is exclusive, except that `usize::MAX` ends a vmar at `2^64`, which does
            // not fit, so only then the last byte is compared.
            let size_adjust = usize::from(max_addr == usize::MAX);
            assert!(itr.get().is_none_or(|first| {
                first.is_mapping()
                    || (first.base().0 >= min_addr
                        && first.base().0 <= max_addr
                        && first.size().saturating_sub(size_adjust) <= max_addr - first.base().0)
            }));
        }
        Self {
            inner: VmAddressRegionEnumeratorInner {
                state: PauseState::Unpaused,
                min_addr,
                max_addr,
                depth: START_DEPTH,
                vmar,
                itr,
            },
            _type: PhantomData,
        }
    }

    /// Yield the next region or mapping, or `None` if enumeration has completed. Regions are
    /// yielded in depth-first pre-order. The regions are yielded as references, which are
    /// guaranteed to be valid since the lock is held. It is the caller's responsibility to keep
    /// these references alive, by upgrading to `RefPtr`s or otherwise, if they want to `pause` and
    /// drop the lock.
    pub(super) fn next<'b>(
        &mut self,
        token: &'b LockToken<'_, VmAspaceLockClass>,
    ) -> Option<(T::Item<'b>, u32)>
    where
        'a: 'b,
    {
        // SAFETY: The returned reference borrows `token`, so it is used only while the aspace lock
        // is held and the region list it is in is not modified.
        unsafe { self.next_unbound(token) }
    }

    /// `next`, with the returned reference not bound to `token`.
    ///
    /// # Safety
    ///
    /// The returned reference is used only while the aspace lock is held and the object it refers
    /// to is live.
    ///
    /// # Safety-usable invariant
    ///
    /// Every yielded region or mapping is `LifeCycleState::Alive`.
    pub(super) unsafe fn next_unbound<'b>(
        &mut self,
        token: &LockToken<'_, VmAspaceLockClass>,
    ) -> Option<(T::Item<'b>, u32)>
    where
        'a: 'b,
    {
        assert!(matches!(self.inner.state, PauseState::Unpaused));
        let mut ret = None;
        while ret.is_none() {
            let Some(curr) = self.inner.itr.get() else {
                break;
            };
            if curr.base().0 >= self.inner.max_addr {
                break;
            }

            self.inner.itr.move_next();
            debug_assert!(curr.state_locked(token) == LifeCycleState::Alive);

            curr.common_canary().assert();
            match curr {
                VmAddressRegionOrMapping::Mapping(mapping) => {
                    // If the mapping is entirely before `min_addr`, do not run `on_mapping`.
                    // This can happen when a vmar contains `min_addr` but has mappings entirely
                    // below it. (Base addresses above `max_addr` are strictly handled by the
                    // short-circuit earlier in the loop)
                    // `base + size` is not a `usize` for a mapping that ends at the top of the
                    // address space, so compare `size` with the distance from `base` to `min_addr`.
                    if mapping.base().0 < self.inner.min_addr
                        && mapping.size() <= self.inner.min_addr - mapping.base().0
                    {
                        // Mapping is out of bounds below our range, do not yield it. We do not
                        // `continue` here, as we must fall through to the ascending logic below
                        // in case this was the last child.
                    } else {
                        ret = Some((T::from_mapping(mapping), self.inner.depth));
                    }
                }
                VmAddressRegionOrMapping::Region(vmar) => {
                    // Yield the vmar if its base is greater than or equal to our min. As we only
                    // yield vmars if requested, and a condition of it being requested is that
                    // iteration not be happening part way into a VMAR, we can simply validate
                    // that the vmar base is >= our min.
                    if T::YIELDS_VMARS && vmar.base().0 >= self.inner.min_addr {
                        ret = T::from_vmar(vmar).map(|item| (item, self.inner.depth));
                    }
                    if !vmar.is_empty(token) {
                        // If the sub-VMAR is not empty, iterate through its children.
                        // Optimization: skip children entirely below `min_addr`.
                        // SAFETY: The cursor points into the region list of `vmar`, and each
                        // obligation of `unbind` holds for every use of it:
                        // 1. `vmar` is a live child of the VMAR whose region list `itr` points
                        //    into, which is the root VMAR or below it.
                        // 2. `next` runs only while unpaused (asserted on entry), with the aspace
                        //    lock of the contract held, as `token` shows.
                        // 3. The contract gives that the region lists of the root VMAR and of the
                        //    VMARs below it, which include that of `vmar`, are not modified while
                        //    unpaused.
                        // 4. The cursor goes only into `itr`, which `pause` clears before the
                        //    lock may be dropped.
                        let next_itr = unsafe {
                            vmar.include_or_higher(token, VAddr(self.inner.min_addr)).unbind()
                        };
                        if next_itr.is_valid() {
                            self.inner.itr = next_itr;
                            self.inner.depth += 1;
                            continue;
                        }
                        // If `next_itr` is invalid, all children in this sub-VMAR are < `min_addr`.
                        // We do not descend. Instead, we fall through to the ascending logic
                        // below to correctly advance to the next sibling of this sub-VMAR.
                    }
                }
            }
            if self.inner.depth > START_DEPTH && !self.inner.itr.is_valid() {
                // If we are at a depth greater than the minimum, and have reached
                // the end of a sub-VMAR range, we ascend and continue iteration.
                // SAFETY: `curr`'s parent is the VMAR whose region list `itr` points into, which is
                // live while the aspace lock is held and the region lists of the root VMAR and of
                // the VMARs below it are not modified.
                let curr_parent = unsafe { curr.parent_ref_locked(token) };
                // SAFETY: `curr` has a parent, as above.
                let mut up = unsafe { curr_parent.unwrap_unchecked() }.parent_locked(token);
                self.inner.depth -= 1;
                loop {
                    // SAFETY: `up` is the VMAR `self.inner.depth - START_DEPTH` levels below
                    // `self.inner.vmar` on the path to `curr`: on entry it is the parent of the
                    // VMAR whose region list `itr` points into, and each step to `up`'s parent
                    // decrements `self.inner.depth`, which is above `START_DEPTH`. So `up` is
                    // `self.inner.vmar` or a VMAR in its tree, which is live because the aspace
                    // lock is held and the region lists of the root VMAR and of the VMARs below it
                    // are not modified.
                    let up_vmar = unsafe { up.unwrap_unchecked().as_ref() };
                    // SAFETY: The cursor points into the region list of `up_vmar`, and each
                    // obligation of `unbind` holds for every use of it:
                    // 1. `up_vmar` is the root VMAR or a VMAR below it, and live, as above.
                    // 2. The enumerator is unpaused and the aspace lock held, as in `next` and as
                    //    `token` shows.
                    // 3. The region lists of the root VMAR and below, which include that of
                    //    `up_vmar`, are not modified while unpaused.
                    // 4. The cursor goes only into `itr`, which `pause` clears.
                    let next_itr =
                        unsafe { up_vmar.upper_bound_locked(token, curr.base()).unbind() };
                    if next_itr.is_valid() {
                        self.inner.itr = next_itr;
                        break;
                    }
                    if self.inner.depth == START_DEPTH {
                        // If we have reached the end after ascending all the way up,
                        // break out of the loop.
                        self.inner.itr = RegionCursor::empty();
                        return ret;
                    }
                    up = up_vmar.parent_locked(token);
                    self.inner.depth -= 1;
                }
            }
        }
        ret
    }

    /// Pause enumeration. Until `resume` is called `next` may not be called, but the vmar lock is
    /// permitted to be dropped, and the vmar is permitted to be modified.
    #[inline]
    pub(super) fn pause(&mut self, token: &LockToken<'_, VmAspaceLockClass>) {
        self.inner.pause(token);
    }

    /// Resume enumeration allowing `next` to be called again.
    ///
    /// # Safety
    ///
    /// Until the enumerator is dropped or paused again, the aspace lock is held and the region
    /// lists of the enumerated VMAR and of the VMARs below it are not modified.
    #[inline]
    pub(super) unsafe fn resume(&mut self, token: &LockToken<'_, VmAspaceLockClass>) {
        // SAFETY: The caller upholds the contract of `resume`.
        unsafe { self.inner.resume(token) }
    }
}

impl<'a> VmAddressRegionEnumeratorInner<'a> {
    /// See [`VmAddressRegionEnumerator::pause`].
    fn pause(&mut self, _token: &LockToken<'_, VmAspaceLockClass>) {
        // Save information of the next iteration we should return.
        // `itr` is cleared, as the region list may change while paused.
        let itr = mem::replace(&mut self.itr, RegionCursor::empty());
        let new_state = if let Some(next) = itr.get() {
            // `itr` represents the next item that needs to be checked / yielded after we
            // `resume`. We know that everything up to `itr` has already been yielded, so if `itr`
            // becomes invalid between now and `resume` we know the following:
            //  1. If `itr` was a mapping then this mapping was deleted and, even if a new mapping
            //     has since replaced it, we are not obligated to return it. As such we can skip it.
            //  2. If `itr` was a mapping then since a mapping cannot cross a vmar boundary,
            //     resuming at the end of the mapping will not result in missing a vmar.
            //  3. If `itr` was a vmar then it being deleted can only happen if the entire subtree
            //     was deleted. Now, similar to a mapping, even if a new subtree was created we are
            //     not obligated to return it and can skip.
            // For these reasons we prepare our `last_addr` to be the last address of the current
            // `itr`, meaning that if `itr` is deleted the next object to be yielded is whatever
            // starts after it. If `itr` ends at the top of the address space nothing does.
            PauseState::Paused {
                last_addr: next.base().0.wrapping_add(next.size().wrapping_sub(1)),
                region_or_mapping: next.to_owned(),
            }
        } else {
            PauseState::PausedAtEnd
        };
        // Assert after building `new_state`, so the compiler knows the old state needs no drop.
        assert!(matches!(self.state, PauseState::Unpaused));
        self.state = new_state;
    }

    /// See [`VmAddressRegionEnumerator::resume`].
    ///
    /// # Safety
    ///
    /// As for [`VmAddressRegionEnumerator::resume`].
    unsafe fn resume(&mut self, token: &LockToken<'_, VmAspaceLockClass>) {
        match mem::replace(&mut self.state, PauseState::Unpaused) {
            PauseState::Unpaused => panic!("resume called while not paused"),
            PauseState::Paused { last_addr, region_or_mapping } => {
                let itr = if !region_or_mapping.is_alive_locked(token) {
                    hint::cold_path();
                    // Generate a new iterator that starts at the right offset, but back at the
                    // top. The next call to `next()` will walk back down if necessary to find the
                    // next mapping / VMAR. If the deleted child ended at the top of the address
                    // space, nothing follows it and the iterator is empty.
                    self.depth = START_DEPTH;
                    match last_addr.checked_add(1) {
                        Some(next_offset) => {
                            self.min_addr = next_offset;
                            // SAFETY: The cursor points into the region list of `self.vmar`, and
                            // each obligation of `unbind` holds for every use of it:
                            // 1. `self.vmar` is the root VMAR of the enumeration, and live as `'a`
                            //    borrows it.
                            // 2. The state was set to `Unpaused` above, and the contract of
                            //    `resume` gives the aspace lock held, as `token` shows.
                            // 3. The contract of `resume` gives that the region lists of
                            //    `self.vmar` and of the VMARs below it are not modified until the
                            //    next `pause`.
                            // 4. The cursor goes only into `itr`, which `pause` clears.
                            unsafe {
                                self.vmar.include_or_higher(token, VAddr(self.min_addr)).unbind()
                            }
                        }
                        None => RegionCursor::empty(),
                    }
                } else {
                    let parent = region_or_mapping
                        .parent_locked(token)
                        .expect("live child must have parent");
                    // SAFETY: `parent` is the parent of the live `region_or_mapping`, and the
                    // aspace lock is held.
                    let parent = unsafe { parent.as_ref() };
                    // SAFETY: The cursor points into the region list of `parent`, and each
                    // obligation of `unbind` holds for every use of it:
                    // 1. `parent` is the live parent of a child that the enumeration reached, so
                    //    it is the root VMAR or a VMAR below it.
                    // 2. The state is `Unpaused` and the lock held, as above.
                    // 3. The contract of `resume` gives that the region lists of `self.vmar` and of
                    //    the VMARs below it are not modified until the next `pause`.
                    // 4. The cursor goes only into `itr` (and the local `itr`, used in the
                    //    assertion below), which `pause` clears.
                    let itr = unsafe {
                        parent.include_or_higher(token, region_or_mapping.base()).unbind()
                    };
                    debug_assert!(
                        itr.get().is_some_and(|r| ptr::eq(r.common(), &*region_or_mapping))
                    );
                    itr
                };
                self.itr = itr;
                // Free the refptr. Note that the actual destructors of VmAddressRegion and
                // VmMapping objects themselves do very little, so we are safe to potentially
                // invoke the destructor here.
                drop(region_or_mapping);
            }
            PauseState::PausedAtEnd => {
                // There was no refptr, meaning `itr` was already not valid, and should still not be
                // valid.
                assert!(!self.itr.is_valid());
            }
        }
    }
}

/// Unit tests for [`VmAddressRegionEnumerator`].
#[cfg(ktest)]
#[unittest::suite(name = "vm_address_region_enumerator_tests")]
mod tests {
    use super::{
        MappingsOnly, VmAddressRegionEnumerator, VmAddressRegionEnumeratorType, VmarsAndMappings,
    };
    use crate::kernel::types::VAddr;
    use crate::vm::arch_vm_aspace::ArchMmuFlags;
    use crate::vm::pmm;
    use crate::vm::scanner::AutoVmScannerDisable;
    use crate::vm::vm_address_region::{
        self as vmar, OwnedVmAddressRegionOrMapping, VmAddressRegion, VmAddressRegionOpChildren,
    };
    use crate::vm::vm_aspace::{Type, VmAspace, VmAspaceLockClass, VmAspaceMutex};
    use crate::vm::vm_mapping::VmMapping;
    use crate::vm::vm_object_paged::VmObjectPaged;
    use crate::vm_unittests::aspace_unittest::sizes::GB;
    use crate::vm_unittests::test_helper::{ARCH_RW_FLAGS, reserve_kernel_aspace_top};
    use core::marker::PhantomData;
    use core::mem::DropGuard;
    use fbl::{NameArray, RefPtr};
    use ksync::LockToken;
    use page::SIZE as PAGE_SIZE_USIZE;
    use pin_init::stack_pin_init;
    use unittest::{
        assert_ok, expect_eq, expect_err, expect_false, expect_ok, expect_true, unwrap_ok,
        unwrap_some,
    };
    use zx_status::Status;

    #[derive(Clone, Copy)]
    struct ChildRegion {
        mapping: bool,
        page_offset_begin: usize,
        page_offset_end: usize,
    }

    // Helper class for writing tests against the pausable VmAddressRegionEnumerator
    trait EnumeratorItem {
        fn region_or_mapping(&self) -> &vmar::RegionOrMappingCommon;
    }

    impl EnumeratorItem for vmar::VmAddressRegionOrMapping<'_> {
        fn region_or_mapping(&self) -> &vmar::RegionOrMappingCommon {
            self
        }
    }

    impl EnumeratorItem for &VmMapping {
        fn region_or_mapping(&self) -> &vmar::RegionOrMappingCommon {
            self
        }
    }

    struct EnumeratorTestHelper<T: VmAddressRegionEnumeratorType> {
        vmo: Option<RefPtr<VmObjectPaged>>,
        test_vmar: Option<RefPtr<VmAddressRegion>>,
        _type: PhantomData<T>,
    }

    impl<T: VmAddressRegionEnumeratorType> EnumeratorTestHelper<T> {
        fn new() -> Self {
            Self { vmo: None, test_vmar: None, _type: PhantomData }
        }

        fn init(&mut self, aspace: &RefPtr<VmAspace>) -> Result<(), Status> {
            self.destroy();
            let vmo = VmObjectPaged::create(pmm::ALLOC_FLAG_ANY, 0, GB as u64)?;
            let test_vmar = aspace.root_vmar().ok_or(Status::BAD_STATE)?.create_sub_vmar(
                0,
                GB,
                0,
                vmar::flag::CAN_MAP_SPECIFIC | vmar::flag::CAN_MAP_READ,
                &const { NameArray::from_bytes(b"test vmar") },
            )?;
            self.vmo = Some(vmo);
            self.test_vmar = Some(test_vmar);
            Ok(())
        }

        fn add_regions(&self, regions: &[ChildRegion]) -> Result<(), Status> {
            let test_vmar = self.test_vmar.as_ref().ok_or(Status::BAD_STATE)?;
            let vmo = self.vmo.as_ref().ok_or(Status::BAD_STATE)?;
            for region in regions {
                if region.page_offset_end <= region.page_offset_begin {
                    return Err(Status::INVALID_ARGS);
                }
                let offset = region.page_offset_begin * PAGE_SIZE_USIZE;
                let vaddr = VAddr(test_vmar.base().0 + offset);
                // See if there's a child VMAR that we should be making this in instead of our test
                // root.
                let mut vmar = test_vmar.clone();
                while let Some(next) = vmar
                    .find_region(vaddr)
                    .and_then(OwnedVmAddressRegionOrMapping::into_vm_address_region)
                {
                    vmar = next;
                }
                // Create either a mapping or vmar as requested.
                let size = (region.page_offset_end - region.page_offset_begin) * PAGE_SIZE_USIZE;
                let relative_offset = vaddr.0 - vmar.base().0;
                if region.mapping {
                    vmar.create_vm_mapping_no_overwrite(
                        relative_offset,
                        size,
                        0,
                        vmar::flag::CAN_MAP_READ | vmar::flag::SPECIFIC,
                        VmObjectPaged::into_vm_object(vmo.clone()),
                        0,
                        ArchMmuFlags { read: true, ..Default::default() },
                    )?;
                } else {
                    vmar.create_sub_vmar(
                        relative_offset,
                        size,
                        0,
                        vmar::flag::CAN_MAP_READ
                            | vmar::flag::SPECIFIC
                            | vmar::flag::CAN_MAP_SPECIFIC,
                        &const { NameArray::from_bytes(b"vmar") },
                    )?;
                }
            }
            Ok(())
        }

        fn enumerator<'a>(
            &'a self,
            page_offset_begin: usize,
            page_offset_end: usize,
            token: &LockToken<'_, VmAspaceLockClass>,
        ) -> Result<VmAddressRegionEnumerator<'a, T>, Status> {
            let test_vmar = self.test_vmar.as_ref().ok_or(Status::BAD_STATE)?;
            let min_addr = test_vmar.base().0 + page_offset_begin * PAGE_SIZE_USIZE;
            let max_addr = test_vmar.base().0 + page_offset_end * PAGE_SIZE_USIZE;
            // SAFETY: The tests hold the aspace lock, and modify no region list, except while the
            // enumerator is paused.
            Ok(unsafe { VmAddressRegionEnumerator::new(test_vmar, min_addr, max_addr, token) })
        }

        fn resume(
            &self,
            enumerator: &mut VmAddressRegionEnumerator<'_, T>,
            token: &LockToken<'_, VmAspaceLockClass>,
        ) {
            // SAFETY: The tests hold the aspace lock, and modify no region list, until the
            // enumerator is paused again or dropped.
            unsafe { enumerator.resume(token) };
        }

        fn expect_regions(
            &self,
            enumerator: &mut VmAddressRegionEnumerator<'_, T>,
            token: &LockToken<'_, VmAspaceLockClass>,
            regions: &[ChildRegion],
        ) -> bool
        where
            for<'b> T::Item<'b>: EnumeratorItem,
        {
            let Some(test_vmar) = self.test_vmar.as_ref() else {
                return false;
            };
            for region in regions {
                if region.page_offset_end <= region.page_offset_begin {
                    return false;
                }
                let Some((item, _depth)) = enumerator.next(token) else {
                    return false;
                };
                let region_or_mapping = item.region_or_mapping();
                if region.mapping != region_or_mapping.is_mapping() {
                    return false;
                }
                if region_or_mapping.base().0
                    != test_vmar.base().0 + region.page_offset_begin * PAGE_SIZE_USIZE
                {
                    return false;
                }
                if region_or_mapping.size()
                    != (region.page_offset_end - region.page_offset_begin) * PAGE_SIZE_USIZE
                {
                    return false;
                }
            }
            true
        }

        fn unmap(&self, page_offset_begin: usize, page_offset_end: usize) -> Result<(), Status> {
            if page_offset_end <= page_offset_begin {
                return Err(Status::INVALID_ARGS);
            }
            let test_vmar = self.test_vmar.as_ref().ok_or(Status::BAD_STATE)?;
            let vaddr = VAddr(test_vmar.base().0 + page_offset_begin * PAGE_SIZE_USIZE);
            let size = (page_offset_end - page_offset_begin) * PAGE_SIZE_USIZE;
            // Attempt to unmap, walking down into child vmars if the unmap fails due to it causing
            // a subvmar to be partially unmapped.
            let mut vmar = Some(test_vmar.clone());
            while let Some(cur_vmar) = vmar {
                // SAFETY: Unmapping test regions within our test VMAR.
                let res = unsafe { cur_vmar.unmap(vaddr, size, VmAddressRegionOpChildren::Yes) };
                if res != Err(Status::INVALID_ARGS) {
                    return res;
                }
                let Some(next) = cur_vmar.find_region(vaddr) else {
                    return res;
                };
                vmar = next.into_vm_address_region();
            }
            Err(Status::NOT_FOUND)
        }

        fn lock(&self) -> Result<&VmAspaceMutex, Status> {
            Ok(self.test_vmar.as_ref().ok_or(Status::BAD_STATE)?.lock())
        }

        fn destroy(&mut self) {
            if let Some(test_vmar) = self.test_vmar.take() {
                let _ = test_vmar.destroy();
            }
            self.vmo = None;
        }
    }

    impl<T: VmAddressRegionEnumeratorType> Drop for EnumeratorTestHelper<T> {
        fn drop(&mut self) {
            self.destroy();
        }
    }

    /// Tests pausable VmAddressRegionEnumerator across VMAR and mapping mutations.
    #[test]
    fn address_region_enumerator_test() {
        let aspace = DropGuard::new(
            unwrap_some!(VmAspace::create(
                Type::User,
                &const { NameArray::from_bytes(b"test aspace") }
            )),
            |aspace| {
                let _ = aspace.destroy();
            },
        );

        // Smoke test of a single region.
        {
            let mut test = EnumeratorTestHelper::<VmarsAndMappings>::new();
            assert_ok!(test.init(&aspace));
            expect_ok!(test.add_regions(&[ChildRegion {
                mapping: true,
                page_offset_begin: 0,
                page_offset_end: 1,
            }]));
            stack_pin_init!(let guard = unwrap_ok!(test.lock()).lock());
            let mut enumerator = unwrap_ok!(test.enumerator(0, 1, guard.token()));
            expect_true!(test.expect_regions(
                &mut enumerator,
                guard.token(),
                &[ChildRegion { mapping: true, page_offset_begin: 0, page_offset_end: 1 }],
            ));
            expect_false!(enumerator.next(guard.token()).is_some());
        }
        // Unmap while iterating a subvmar and resume in the parent.
        {
            let mut test = EnumeratorTestHelper::<VmarsAndMappings>::new();
            assert_ok!(test.init(&aspace));
            expect_ok!(test.add_regions(&[
                ChildRegion { mapping: false, page_offset_begin: 0, page_offset_end: 7 },
                ChildRegion { mapping: true, page_offset_begin: 1, page_offset_end: 2 },
                ChildRegion { mapping: true, page_offset_begin: 3, page_offset_end: 4 },
                ChildRegion { mapping: true, page_offset_begin: 5, page_offset_end: 6 },
                ChildRegion { mapping: true, page_offset_begin: 7, page_offset_end: 8 },
            ]));
            stack_pin_init!(let guard = unwrap_ok!(test.lock()).lock());
            let mut enumerator = unwrap_ok!(test.enumerator(0, 10, guard.token()));
            expect_true!(test.expect_regions(
                &mut enumerator,
                guard.token(),
                &[
                    ChildRegion { mapping: false, page_offset_begin: 0, page_offset_end: 7 },
                    ChildRegion { mapping: true, page_offset_begin: 1, page_offset_end: 2 },
                ],
            ));
            enumerator.pause(guard.token());
            // Unmap the entire subvmar we created
            expect_ok!(guard.as_mut().call_unlocked(|| -> Result<(), Status> {
                test.unmap(0, 7)?;
                Ok(())
            }));
            test.resume(&mut enumerator, guard.token());
            // Last mapping should still be there.
            expect_true!(test.expect_regions(
                &mut enumerator,
                guard.token(),
                &[ChildRegion { mapping: true, page_offset_begin: 7, page_offset_end: 8 }],
            ));
            expect_false!(enumerator.next(guard.token()).is_some());
        }
        // Pause immediately without enumerating when the start is a subvmar.
        {
            let mut test = EnumeratorTestHelper::<VmarsAndMappings>::new();
            assert_ok!(test.init(&aspace));
            expect_ok!(test.add_regions(&[
                ChildRegion { mapping: false, page_offset_begin: 0, page_offset_end: 2 },
                ChildRegion { mapping: true, page_offset_begin: 1, page_offset_end: 2 },
            ]));
            stack_pin_init!(let guard = unwrap_ok!(test.lock()).lock());
            let mut enumerator = unwrap_ok!(test.enumerator(0, 2, guard.token()));
            enumerator.pause(guard.token());
            test.resume(&mut enumerator, guard.token());
            expect_true!(test.expect_regions(
                &mut enumerator,
                guard.token(),
                &[
                    ChildRegion { mapping: false, page_offset_begin: 0, page_offset_end: 2 },
                    ChildRegion { mapping: true, page_offset_begin: 1, page_offset_end: 2 },
                ],
            ));
            expect_false!(enumerator.next(guard.token()).is_some());
        }
        // Add future mapping.
        {
            let mut test = EnumeratorTestHelper::<VmarsAndMappings>::new();
            assert_ok!(test.init(&aspace));
            expect_ok!(test.add_regions(&[
                ChildRegion { mapping: true, page_offset_begin: 0, page_offset_end: 1 },
                ChildRegion { mapping: true, page_offset_begin: 1, page_offset_end: 2 },
            ]));
            stack_pin_init!(let guard = unwrap_ok!(test.lock()).lock());
            let mut enumerator = unwrap_ok!(test.enumerator(0, 3, guard.token()));
            expect_true!(test.expect_regions(
                &mut enumerator,
                guard.token(),
                &[ChildRegion { mapping: true, page_offset_begin: 0, page_offset_end: 1 }],
            ));
            enumerator.pause(guard.token());
            expect_ok!(guard.as_mut().call_unlocked(|| -> Result<(), Status> {
                test.add_regions(&[ChildRegion {
                    mapping: true,
                    page_offset_begin: 2,
                    page_offset_end: 3,
                }])?;
                Ok(())
            }));
            test.resume(&mut enumerator, guard.token());
            expect_true!(test.expect_regions(
                &mut enumerator,
                guard.token(),
                &[
                    ChildRegion { mapping: true, page_offset_begin: 1, page_offset_end: 2 },
                    ChildRegion { mapping: true, page_offset_begin: 2, page_offset_end: 3 },
                ],
            ));
            expect_false!(enumerator.next(guard.token()).is_some());
        }
        // Replace the next mapping.
        {
            let mut test = EnumeratorTestHelper::<VmarsAndMappings>::new();
            assert_ok!(test.init(&aspace));
            expect_ok!(test.add_regions(&[
                ChildRegion { mapping: true, page_offset_begin: 0, page_offset_end: 1 },
                ChildRegion { mapping: true, page_offset_begin: 1, page_offset_end: 2 },
            ]));
            stack_pin_init!(let guard = unwrap_ok!(test.lock()).lock());
            let mut enumerator = unwrap_ok!(test.enumerator(0, 3, guard.token()));
            expect_true!(test.expect_regions(
                &mut enumerator,
                guard.token(),
                &[ChildRegion { mapping: true, page_offset_begin: 0, page_offset_end: 1 }],
            ));
            enumerator.pause(guard.token());
            expect_ok!(guard.as_mut().call_unlocked(|| -> Result<(), Status> {
                test.unmap(1, 2)?;
                test.add_regions(&[ChildRegion {
                    mapping: true,
                    page_offset_begin: 1,
                    page_offset_end: 3,
                }])?;
                Ok(())
            }));
            test.resume(&mut enumerator, guard.token());
            expect_true!(test.expect_regions(
                &mut enumerator,
                guard.token(),
                &[ChildRegion { mapping: true, page_offset_begin: 1, page_offset_end: 3 }],
            ));
            expect_false!(enumerator.next(guard.token()).is_some());
        }
        // Add earlier regions.
        {
            let mut test = EnumeratorTestHelper::<VmarsAndMappings>::new();
            assert_ok!(test.init(&aspace));
            expect_ok!(test.add_regions(&[
                ChildRegion { mapping: true, page_offset_begin: 2, page_offset_end: 3 },
                ChildRegion { mapping: true, page_offset_begin: 3, page_offset_end: 4 },
            ]));
            stack_pin_init!(let guard = unwrap_ok!(test.lock()).lock());
            let mut enumerator = unwrap_ok!(test.enumerator(0, 4, guard.token()));
            expect_true!(test.expect_regions(
                &mut enumerator,
                guard.token(),
                &[ChildRegion { mapping: true, page_offset_begin: 2, page_offset_end: 3 }],
            ));
            enumerator.pause(guard.token());
            expect_err!(
                guard.as_mut().call_unlocked(|| {
                    // The second region overlaps the mapping at page 2 and is rejected, leaving
                    // only the first region added.
                    test.add_regions(&[ChildRegion {
                        mapping: true,
                        page_offset_begin: 0,
                        page_offset_end: 1,
                    }])?;
                    test.add_regions(&[ChildRegion {
                        mapping: true,
                        page_offset_begin: 1,
                        page_offset_end: 32,
                    }])
                }),
                Status::ALREADY_EXISTS
            );
            test.resume(&mut enumerator, guard.token());
            expect_true!(test.expect_regions(
                &mut enumerator,
                guard.token(),
                &[ChildRegion { mapping: true, page_offset_begin: 3, page_offset_end: 4 }],
            ));
            expect_false!(enumerator.next(guard.token()).is_some());
        }
        // Replace current.
        {
            let mut test = EnumeratorTestHelper::<VmarsAndMappings>::new();
            assert_ok!(test.init(&aspace));
            expect_ok!(test.add_regions(&[
                ChildRegion { mapping: true, page_offset_begin: 1, page_offset_end: 2 },
                ChildRegion { mapping: true, page_offset_begin: 2, page_offset_end: 3 },
            ]));
            stack_pin_init!(let guard = unwrap_ok!(test.lock()).lock());
            let mut enumerator = unwrap_ok!(test.enumerator(0, 3, guard.token()));
            expect_true!(test.expect_regions(
                &mut enumerator,
                guard.token(),
                &[ChildRegion { mapping: true, page_offset_begin: 1, page_offset_end: 2 }],
            ));
            enumerator.pause(guard.token());
            expect_ok!(guard.as_mut().call_unlocked(|| -> Result<(), Status> {
                test.unmap(1, 2)?;
                test.add_regions(&[ChildRegion {
                    mapping: true,
                    page_offset_begin: 0,
                    page_offset_end: 2,
                }])?;
                Ok(())
            }));
            test.resume(&mut enumerator, guard.token());
            expect_true!(test.expect_regions(
                &mut enumerator,
                guard.token(),
                &[ChildRegion { mapping: true, page_offset_begin: 2, page_offset_end: 3 }],
            ));
            expect_false!(enumerator.next(guard.token()).is_some());
        }
        // Replace current and next with a single mapping.
        {
            let mut test = EnumeratorTestHelper::<VmarsAndMappings>::new();
            assert_ok!(test.init(&aspace));
            expect_ok!(test.add_regions(&[
                ChildRegion { mapping: true, page_offset_begin: 1, page_offset_end: 2 },
                ChildRegion { mapping: true, page_offset_begin: 2, page_offset_end: 3 },
            ]));
            stack_pin_init!(let guard = unwrap_ok!(test.lock()).lock());
            let mut enumerator = unwrap_ok!(test.enumerator(0, 3, guard.token()));
            expect_true!(test.expect_regions(
                &mut enumerator,
                guard.token(),
                &[ChildRegion { mapping: true, page_offset_begin: 1, page_offset_end: 2 }],
            ));
            enumerator.pause(guard.token());
            expect_ok!(guard.as_mut().call_unlocked(|| -> Result<(), Status> {
                test.unmap(1, 3)?;
                test.add_regions(&[ChildRegion {
                    mapping: true,
                    page_offset_begin: 0,
                    page_offset_end: 3,
                }])?;
                Ok(())
            }));
            test.resume(&mut enumerator, guard.token());
            expect_false!(test.expect_regions(
                &mut enumerator,
                guard.token(),
                &[ChildRegion { mapping: true, page_offset_begin: 0, page_offset_end: 3 }],
            ));
            expect_false!(enumerator.next(guard.token()).is_some());
        }
        // Start enumerating part way into a mapping.
        {
            let mut test = EnumeratorTestHelper::<MappingsOnly>::new();
            assert_ok!(test.init(&aspace));
            expect_ok!(test.add_regions(&[
                ChildRegion { mapping: false, page_offset_begin: 0, page_offset_end: 6 },
                ChildRegion { mapping: true, page_offset_begin: 0, page_offset_end: 2 },
                ChildRegion { mapping: true, page_offset_begin: 2, page_offset_end: 4 },
                ChildRegion { mapping: true, page_offset_begin: 6, page_offset_end: 7 },
            ]));
            stack_pin_init!(let guard = unwrap_ok!(test.lock()).lock());
            let mut enumerator = unwrap_ok!(test.enumerator(3, 7, guard.token()));
            enumerator.pause(guard.token());
            test.resume(&mut enumerator, guard.token());
            expect_true!(test.expect_regions(
                &mut enumerator,
                guard.token(),
                &[
                    ChildRegion { mapping: true, page_offset_begin: 2, page_offset_end: 4 },
                    ChildRegion { mapping: true, page_offset_begin: 6, page_offset_end: 7 },
                ],
            ));
            expect_false!(enumerator.next(guard.token()).is_some());
        }
        // Delete depth that was just yielded
        {
            let mut test = EnumeratorTestHelper::<VmarsAndMappings>::new();
            assert_ok!(test.init(&aspace));
            expect_ok!(test.add_regions(&[
                ChildRegion { mapping: false, page_offset_begin: 0, page_offset_end: 10 },
                ChildRegion { mapping: false, page_offset_begin: 0, page_offset_end: 9 },
                ChildRegion { mapping: false, page_offset_begin: 0, page_offset_end: 8 },
                ChildRegion { mapping: false, page_offset_begin: 0, page_offset_end: 7 },
            ]));
            stack_pin_init!(let guard = unwrap_ok!(test.lock()).lock());
            let mut enumerator = unwrap_ok!(test.enumerator(0, 10, guard.token()));
            expect_true!(test.expect_regions(
                &mut enumerator,
                guard.token(),
                &[
                    ChildRegion { mapping: false, page_offset_begin: 0, page_offset_end: 10 },
                    ChildRegion { mapping: false, page_offset_begin: 0, page_offset_end: 9 },
                ],
            ));
            enumerator.pause(guard.token());
            expect_ok!(guard.as_mut().call_unlocked(|| -> Result<(), Status> {
                test.unmap(0, 9)?;
                test.add_regions(&[
                    ChildRegion { mapping: false, page_offset_begin: 0, page_offset_end: 8 },
                    ChildRegion { mapping: false, page_offset_begin: 0, page_offset_end: 7 },
                ])?;
                Ok(())
            }));
            test.resume(&mut enumerator, guard.token());
            // Subtree was deleted and the new one will not be yielded.
            expect_false!(enumerator.next(guard.token()).is_some());
        }
        // Delete next depth to be yielded
        {
            let mut test = EnumeratorTestHelper::<VmarsAndMappings>::new();
            assert_ok!(test.init(&aspace));
            expect_ok!(test.add_regions(&[
                ChildRegion { mapping: false, page_offset_begin: 0, page_offset_end: 10 },
                ChildRegion { mapping: false, page_offset_begin: 0, page_offset_end: 9 },
                ChildRegion { mapping: false, page_offset_begin: 0, page_offset_end: 8 },
                ChildRegion { mapping: false, page_offset_begin: 0, page_offset_end: 7 },
            ]));
            stack_pin_init!(let guard = unwrap_ok!(test.lock()).lock());
            let mut enumerator = unwrap_ok!(test.enumerator(0, 10, guard.token()));
            expect_true!(test.expect_regions(
                &mut enumerator,
                guard.token(),
                &[
                    ChildRegion { mapping: false, page_offset_begin: 0, page_offset_end: 10 },
                    ChildRegion { mapping: false, page_offset_begin: 0, page_offset_end: 9 },
                ],
            ));
            enumerator.pause(guard.token());
            expect_ok!(guard.as_mut().call_unlocked(|| -> Result<(), Status> {
                test.unmap(0, 8)?;
                test.add_regions(&[ChildRegion {
                    mapping: false,
                    page_offset_begin: 0,
                    page_offset_end: 7,
                }])?;
                Ok(())
            }));
            test.resume(&mut enumerator, guard.token());
            // Subtree was deleted and the new one will not be yielded.
            expect_false!(enumerator.next(guard.token()).is_some());
        }
        // Nested mapping enumeration.
        {
            let mut test = EnumeratorTestHelper::<MappingsOnly>::new();
            assert_ok!(test.init(&aspace));
            expect_ok!(test.add_regions(&[
                ChildRegion { mapping: false, page_offset_begin: 0, page_offset_end: 1000 },
                ChildRegion { mapping: false, page_offset_begin: 0, page_offset_end: 100 },
                ChildRegion { mapping: false, page_offset_begin: 100, page_offset_end: 200 },
                ChildRegion { mapping: false, page_offset_begin: 200, page_offset_end: 300 },
                ChildRegion { mapping: true, page_offset_begin: 10, page_offset_end: 20 },
                ChildRegion { mapping: true, page_offset_begin: 110, page_offset_end: 120 },
                ChildRegion { mapping: true, page_offset_begin: 210, page_offset_end: 220 },
            ]));
            stack_pin_init!(let guard = unwrap_ok!(test.lock()).lock());
            // Attempt to query for each mapping using its exact location.
            for probe in [10usize, 110, 210] {
                let mut enumerator = unwrap_ok!(test.enumerator(probe, probe + 5, guard.token()));
                // The enumerator will accurately yield only this mapping.
                // Furthermore, because mappings and VMARs are sorted, the enumerator naturally
                // short-circuits as soon as the cursor base reaches `max_addr` without iterating
                // the rest of the tree.
                expect_true!(test.expect_regions(
                    &mut enumerator,
                    guard.token(),
                    &[ChildRegion {
                        mapping: true,
                        page_offset_begin: probe,
                        page_offset_end: probe + 10,
                    }],
                ));
                expect_false!(enumerator.next(guard.token()).is_some());
            }
        }
        // Sub-VMAR entirely below `min_addr` is skipped.
        {
            let mut test = EnumeratorTestHelper::<MappingsOnly>::new();
            assert_ok!(test.init(&aspace));
            expect_ok!(test.add_regions(&[
                ChildRegion { mapping: false, page_offset_begin: 0, page_offset_end: 100 },
                ChildRegion { mapping: true, page_offset_begin: 10, page_offset_end: 20 },
                ChildRegion { mapping: false, page_offset_begin: 100, page_offset_end: 200 },
                ChildRegion { mapping: true, page_offset_begin: 110, page_offset_end: 120 },
            ]));
            stack_pin_init!(let guard = unwrap_ok!(test.lock()).lock());
            // Querying starting at 105. This should skip descending into the first sub-VMAR
            // (0..100) because all its children are < `min_addr`, and correctly fall through to
            // traverse the next sibling VMAR.
            let mut enumerator = unwrap_ok!(test.enumerator(105, 120, guard.token()));
            expect_true!(test.expect_regions(
                &mut enumerator,
                guard.token(),
                &[ChildRegion { mapping: true, page_offset_begin: 110, page_offset_end: 120 }],
            ));
            expect_false!(enumerator.next(guard.token()).is_some());
        }

        expect_ok!(DropGuard::dismiss(aspace).destroy());
    }

    /// Tests resuming after the mapping paused before, at the top of the address space, is gone.
    #[test]
    fn address_region_enumerator_top_of_address_space_test() {
        // Only the kernel aspace reaches the top of the address space, where `base() + size()`
        // does not fit in a `usize`.
        let _scanner_disable = AutoVmScannerDisable::new();

        let size = 4 * PAGE_SIZE_USIZE;
        // The last 4 pages of the kernel aspace, whose end is the end of the address space. They
        // are reserved in a private sub-VMAR, so nothing else allocates there.
        let (sub_vmar, base) = unwrap_some!(reserve_kernel_aspace_top(size));
        expect_eq!(base.wrapping_add(size), 0);
        // Destroy the sub-VMAR and its mappings, also if creating `top` or an assert below fails.
        let sub_vmar = DropGuard::new(sub_vmar, |sub_vmar| {
            let status = sub_vmar.destroy();
            debug_assert!(status.is_ok());
        });

        // The VMO has no pages, and the mappings never map any, so only the VMAR bookkeeping runs.
        let vmo = unwrap_ok!(VmObjectPaged::create(pmm::ALLOC_FLAG_ANY, 0, size as u64));
        let flags = vmar::flag::SPECIFIC
            | vmar::flag::DEBUG_DYNAMIC_KERNEL_MAPPING
            | vmar::flag::CAN_RWX_FLAGS;
        // Map the first and the last page.
        let bottom = unwrap_ok!(sub_vmar.create_vm_mapping_no_overwrite(
            0,
            PAGE_SIZE_USIZE,
            0,
            flags,
            VmObjectPaged::into_vm_object(vmo.clone()),
            0,
            ARCH_RW_FLAGS,
        ))
        .mapping;
        let top = unwrap_ok!(sub_vmar.create_vm_mapping_no_overwrite(
            size - PAGE_SIZE_USIZE,
            PAGE_SIZE_USIZE,
            0,
            flags,
            VmObjectPaged::into_vm_object(vmo),
            (size - PAGE_SIZE_USIZE) as u64,
            ARCH_RW_FLAGS,
        ))
        .mapping;
        expect_eq!(bottom.base().0, base);
        expect_eq!(top.base().0, base + (size - PAGE_SIZE_USIZE));

        {
            stack_pin_init!(let guard = sub_vmar.lock().lock());
            // SAFETY: The test holds the aspace lock, and modifies no region list, except while
            // the enumerator is paused.
            let mut enumerator = unsafe {
                VmAddressRegionEnumerator::<MappingsOnly>::new(
                    &sub_vmar,
                    base,
                    usize::MAX,
                    guard.token(),
                )
            };
            let first = unwrap_some!(enumerator.next(guard.token())).0;
            expect_eq!(first.base().0, base);

            // The enumerator is paused before the top mapping. Destroy it with the lock dropped.
            enumerator.pause(guard.token());
            expect_ok!(guard.as_mut().call_unlocked(|| {
                // SAFETY: Nothing accesses the mapping, which has no pages mapped in the
                // aspace, and no Rust reference into that memory is live.
                unsafe {
                    sub_vmar.unmap(
                        VAddr(top.base().0),
                        PAGE_SIZE_USIZE,
                        VmAddressRegionOpChildren::Yes,
                    )
                }
            }));
            // SAFETY: The test holds the aspace lock, and modifies no region list, until the
            // enumerator is dropped.
            unsafe { enumerator.resume(guard.token()) };
            // Nothing follows the destroyed mapping, and the first one is not visited again.
            expect_true!(enumerator.next(guard.token()).is_none());
        }

        expect_ok!(DropGuard::dismiss(sub_vmar).destroy());
    }
}
