// Copyright 2025 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! # VmMapping Augmented Binary Search Tree Support
//!
//! The following types provide the state and tree maintenance hooks to implement an augmented
//! binary search tree for VmMappings. The augmentation maintains information about the largest
//! mapping end address in the subregion, allowing for efficiently finding all mappings that
//! overlap with a given range.
//!
//! ## General Approach
//!
//! VmObject maintains an ordered set of possibly overlapping mappings sorted by base offset, with
//! the object heap address used as a secondary sorting key for mappings that share the base offset.
//! The mappings, characterized by base offset and size, are instances of a VmMapping. Many
//! different mappings might reference the same offset.
//!
//! The set of mappings is stored in a BTree and the approach described here takes advantage of the
//! augmented tree subtree information that can be stored as part of the tree nodes to improve the
//! time complexity of finding the set of mappings that might contain a range of offsets.
//!
//! ### Base Representation
//!
//! The following diagram is a linear representation of the offsets covering addresses 0 to 20
//! with six mappings (small numbers are used for simplicity) across two lines due to overlap. The
//! boxes represent mappings labeled `<first offset>,<last offset>`.
//!
//! ```text
//!   +-------+       +---------------------------+                +-----------------------+
//!   | [0,1] |       |          [4,10]           |                |        [15,20]        |
//!   +-------+       +---------------------------+                +-----------------------+
//!               +-----------+---------------+--------------------------------+
//!               |   [3,5]   |     [6,8]     |              [9,17]            |
//!               +-----------+---------------+--------------------------------+
//!     0   1   2   3   4   5   6   7   8   9   10  11  12  13  14  15  16  17  18  19  20
//! ```
//!
//! The following diagram illustrates the same mappings in a btree representation, sorted by
//! `<first offset>`. The actual structure would vary depending on insertion order of leaf node
//! size.
//!
//! ```text
//!                                            +-----------+
//!                                            | [ ] 9 [ ] |
//!                                            +--^-----^--+
//!                                               |     |
//!                      +------------------------+     +---------------------+
//!                      |                                                    |
//!      +-------+-------+----------+-----+                          +--------+---------+
//!      | [0,1] | [3,5] | [4,10] | [6,8] |                          | [9,17] | [15,20] |
//!      +-------+-------+----------+-----+                          +--------+---------+
//! ```
//!
//! This structure supports efficient searches for mappings that begin at a particular offset in
//! O(log n) time. However, finding all mappings that cover a particular offset requires, in the
//! worst case, a full tree walk, since no information about the size of the mappings is encoded in
//! the tree. Therefore as long as the base offset is below the search offset, any mapping
//! somewhere in the subtree could extend into the search offset.
//!
//! ### Augmented Representation
//!
//! The augmented representation builds on the base by storing and maintaining the small and
//! largest offset of subtree of each node. This allows for skipping subtrees that cannot have a
//! mapping that might contain the search offset.
//!
//! The following diagram illustrates the augmented BTree representation for the same allocated
//! regions as the previous illustration.
//!
//! ```text
//!                                         +-----------------+
//!                                         | min: 0, max: 20 |
//!                                         | [ ] 9 [ ]       |
//!                                         +--^-----^--------+
//!                                            |     |
//!                      +---------------------+     +---------------------+
//!                      |                                                 |
//!      +-------+-------+----------+-----+                       +--------+---------+
//!      | min: 0, max: 11 (exclusive)    |                       | min: 9, max: 21  |
//!      | [0,1] | [3,5] | [4,10] | [6,8] |                       | [9,17] | [15,20] |
//!      +-------+-------+----------+-----+                       +--------+---------+
//! ```
//!
//! The new row in each node is the minimum start offset and the exclusive end offset (inclusive)
//! for that nodes subtree.

use core::convert::Infallible;
use core::ptr::{self, NonNull};

use zx_status::Status;

use super::vm_mapping::VmMapping;
use crate::btree::{
    BTree, GlobalSlabAllocator, InsertError, Key, LeafAction, LeafIter, Observer, SubtreeAction,
};

/// Mappings are keyed in the btree primarily by their offset, however as there can be
/// multiple mappings starting at the same base offset the address of the mapping object is used
/// as a tiebreaker. The derived order compares the fields in declaration order, so
/// `object_offset` must stay the first field.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct MappingKey {
    /// Offset of the mapping's start in the VMO.
    object_offset: u64,
    /// Address of the mapping, used only as the tiebreaker; never turned back into a pointer.
    mapping: usize,
}

impl Key for MappingKey {
    const MIN: Self = Self { object_offset: 0, mapping: 0 };
}

impl MappingKey {
    /// Returns the key of `mapping`.
    #[inline]
    fn new(mapping: &VmMapping) -> Self {
        Self { object_offset: mapping.object_offset(), mapping: ptr::from_ref(mapping).addr() }
    }
}

/// `btree::BTree` of the mappings of a [`VmObject`](super::vm_object::VmObject).
pub(super) struct MappingTree(
    /// # Safety
    ///
    /// Every value points to a live, aligned, initialized `VmMapping` that stays at that address,
    /// with an unchanged `object_offset` and no mutation of its non-`UnsafeCell` bytes, until it is
    /// erased from this tree or the tree is dropped. Only `MappingTree::insert` adds values.
    BTree<MappingKey, NonNull<VmMapping>, VmMappingObserver, GlobalSlabAllocator, 512>,
);

impl MappingTree {
    /// Creates an empty mapping tree.
    #[inline]
    pub(super) const fn new() -> Self {
        Self(BTree::new(GlobalSlabAllocator))
    }

    /// Returns `true` if the mapping tree has no entries.
    #[inline]
    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Inserts `mapping` into the tree. Fails with `Status::NO_MEMORY` if node allocation fails.
    ///
    /// # Panics
    ///
    /// Panics if `mapping` is already in the tree.
    ///
    /// # Safety
    ///
    /// - If this call returns `Ok(())`, `mapping` must remain pinned and live at its current
    ///   address (initialized, with an unchanged `object_offset`, no `&mut VmMapping` formed, and
    ///   no mutation of its non-`UnsafeCell` bytes) until erased from this tree or `self` is
    ///   dropped.
    #[inline]
    pub(super) unsafe fn insert(&mut self, mapping: &VmMapping) -> Result<(), Status> {
        // The value upholds the `# Safety` of `self.0` by this function's `# Safety`.
        match self.0.insert_value(MappingKey::new(mapping), NonNull::from_ref(mapping)) {
            Ok(()) => Ok(()),
            Err(InsertError::OutOfMemory(_)) => {
                core::hint::cold_path();
                Err(Status::NO_MEMORY)
            }
            Err(InsertError::DuplicateKey(_)) => panic!("mapping must not already be in the tree"),
        }
    }

    /// Looks up `mapping` by `(mapping.object_offset(), mapping)` and erases it if present.
    /// Returns `true` if `mapping` was found and erased, or `false` otherwise.
    #[inline]
    pub(super) fn erase(&mut self, mapping: &VmMapping) -> bool {
        self.0.remove_key(MappingKey::new(mapping))
    }

    /// Returns the `(min_offset, max_offset)` span of all mappings, or `None` if empty.
    #[inline]
    pub(super) fn mapped_range(&self) -> Option<(u64, u64)> {
        let mut range = None;
        let Ok(()) = self.0.walk(
            &mut range,
            |range, state| {
                *range = Some((state.min_offset, state.max_offset));
                Ok::<_, Infallible>(SubtreeAction::Stop)
            },
            |range, state, _items| {
                *range = Some((state.min_offset, state.max_offset));
                Ok(LeafAction::Stop)
            },
        );
        range
    }

    /// Returns a forward iterator over all mappings in the tree.
    #[inline]
    pub(super) fn iter(&self) -> impl Iterator<Item = &VmMapping> {
        // SAFETY: By the `# Safety` of `self.0`, the value points to a live, aligned,
        // initialized `VmMapping` that is not mutated outside `UnsafeCell`s, and which stays in
        // the tree, and so live, while `self` is borrowed (erasing it needs `&mut self`).
        self.0.iter().map(|(_, mapping)| unsafe { mapping.as_ref() })
    }

    /// Walks the augmented mapping tree, invoking `subtree` on internal nodes and `leaf` on the
    /// mappings of leaf nodes.
    #[inline]
    pub(super) fn walk<'a>(
        &'a self,
        mut subtree: impl FnMut(&'a State) -> SubtreeAction,
        mut leaf: impl FnMut(&'a State, MappingLeafIter<'a>) -> LeafAction,
    ) {
        let Ok(()) = self.0.walk(
            &mut (),
            |_, state| Ok::<_, Infallible>(subtree(state)),
            |_, state, items| Ok(leaf(state, MappingLeafIter(items))),
        );
    }
}

/// The mappings of one leaf of a [`MappingTree`], in order.
pub(super) struct MappingLeafIter<'a>(LeafIter<'a, MappingKey, NonNull<VmMapping>>);

impl<'a> Iterator for MappingLeafIter<'a> {
    type Item = &'a VmMapping;

    #[inline]
    fn next(&mut self) -> Option<&'a VmMapping> {
        let (_, mapping) = self.0.next()?;
        // SAFETY: The leaf belongs to a `MappingTree` borrowed for `'a`, so by the `# Safety`
        // of its tree's field the value points to a live, aligned, initialized `VmMapping`
        // that is not mutated outside `UnsafeCell`s and stays in the tree while it is borrowed.
        Some(unsafe { mapping.as_ref() })
    }
}

/// Observer that keeps the smallest and largest object offsets of the mappings in each subtree.
struct VmMappingObserver;

/// The offset range [`VmMappingObserver`] keeps for each subtree.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct State {
    /// Inclusive smallest object offset.
    pub(super) min_offset: u64,
    /// Exclusive largest object offset.
    pub(super) max_offset: u64,
}

impl Observer<MappingKey, NonNull<VmMapping>> for VmMappingObserver {
    type State = State;

    /// Implementation of `Observer::calculate` for `BTree`. Find the min_offset and max_offset for
    /// the provided iterator range.
    #[inline]
    fn calculate<'a>(
        node: impl Iterator<Item = (MappingKey, &'a NonNull<VmMapping>)> + Clone,
    ) -> State {
        let mut it = node;
        let (_, first) = it.next().expect("leaf is not empty");
        // SAFETY: The tree only calls `calculate` on its own values, which by the `# Safety`
        // of `MappingTree`'s field point to live, aligned, initialized `VmMapping`s.
        let first = unsafe { first.as_ref() };
        let min_offset = first.object_offset();
        let mut max_last = first.object_offset() + first.size() as u64;
        for (_, mapping) in it {
            // SAFETY: As for `first` above.
            let mapping = unsafe { mapping.as_ref() };
            max_last = max_last.max(mapping.object_offset() + mapping.size() as u64);
        }
        State { min_offset, max_offset: max_last }
    }

    /// Implementation of `Observer::fold` for `BTree`. Determines the min_offset and max_offset of
    /// two adjacent subtrees based on their provided State.
    #[inline]
    fn fold(left: State, right: State) -> State {
        debug_assert!(left.min_offset <= right.min_offset);
        State { min_offset: left.min_offset, max_offset: left.max_offset.max(right.max_offset) }
    }
}
