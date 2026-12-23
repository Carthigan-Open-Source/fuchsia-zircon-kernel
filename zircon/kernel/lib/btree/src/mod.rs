// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! # Design Notes
//!
//! BTree is an implementation of a variant of a b*+tree that aims to balance high density and
//! operational simplicity. B-trees are an associative container that support all the typical
//! key-centric operations. Unlike, for example, a hashtable, keys in a btree are ordered and can be
//! navigated between in constant time. The BTree is explicitly *not* intrusive, and as consequence
//! key insertion may perform allocations, and may therefore fail. As a reward the BTree has very
//! good cache locality making it quite efficient in practice to perform searches on.
//!
//! Like a typical b+tree data is only stored in leaf nodes, and all leaf nodes are the same depth
//! from the root. Unlike a common b-tree, intermediate nodes store a key per child node, instead of
//! storing a key 'between' each child node. This is a current implementation simplification (see
//! comments on the Node structure).
//!
//! Like a b*tree, nodes are re-balanced where possible on insertion and deletion to improve
//! density. Due to simplifications in the rebalancing process, as well as an optimization for tail
//! insertion, strict occupancy minimums are not observed, and nodes are allowed to be underfull
//! (i.e. have less than half occupancy) at times.
//!
//! Some additional implementation choices made in the BTree are:
//!
//!  * Leaf nodes are, as is common in b+tree variants, placed in their own linked list for
//!    efficient sequential traversal.
//!  * Root node is variable size, both when it is a leaf and intermediate node, allowing for
//!    efficiently storing small numbers of items.
//!  * The left most and right most leaf nodes are stored in the root node (unless the root node
//!    is the leaf node). This minimizes the size of the BTree structure itself, whilst still
//!    allowing efficient first() and end() traversals.
//!
//! A fundamental constraint of this implementation is that Nodes *must* be power of 2 size and size
//! aligned in memory as the low bits of their pointers are used for storing extra data. This
//! constraint is not considered onerous as an efficient implementation already would want Nodes to
//! be a cache line multiple in size and cache line aligned to minimize false sharing.
//!
//! Keys implement `Key` (Copy + Ord); values are owned inline and can have destructors. Node
//! searches are linear and the parent path is limited to eight entries. Node size must leave room
//! for at least ten items, so larger values or augmented states require a larger NODE_SIZE.
//!
//! # Implementation details
//!
//! The BTree container is optimized to be as small as possible, aiming to occupy only a single
//! machine word which stores a pointer to the root node.
//!
//! ## Key and Value Types
//!
//! Keys implement `Key`, whose `MIN` constant represents negative infinity. Values are stored
//! inline as `ManuallyDrop<V>` in the same union slot used for child pointers in intermediate
//! nodes. Bitwise node operations transfer ownership; remove, clear and Drop reclaim values.
//! No `alloc` crate is needed: callers supply an `Allocator`.
//! Intermediate keys are subtree lower bounds. A new root starts with `Key::MIN`; splitting an
//! intermediate node preserves the moved subtree's lower bound in its first slot.
//!
//! ## Node Layout and Metadata Packing
//!
//! Nodes store a set of key-value pairs (Items) based on their size class. To conserve space the
//! node's size class, its current item count and whether it is a leaf node or not is packed into
//! the lower bits of the 'prev' and 'next' pointers via `fbl::PackedPointer`. This packing is
//! possible because nodes are required to be power-of-two sized and aligned. `PREV_DATA_BITS` and
//! `NEXT_DATA_BITS` are const parameters giving the packed bit widths of those links and are
//! validated at compile time against the node layout and smallest block alignment; their default
//! (`DEFAULT_DATA_BITS = 5`) fits every layout with at most 31 items per node.
//!
//! Notably absent are any parent pointers. While a node can directly find its children, a node can
//! only find its parent by walking from the root.
//!
//! ## Pointer Semantics
//!
//! The 'prev' and 'next' pointers serve different roles based on the node's type:
//!
//!  * Leaf Nodes: These pointers form a doubly-linked list across all leaf nodes in the tree,
//!    allowing for O(1) sequential traversal in both directions.
//!  * Non-Leaf Root Node: The pointers are used to store direct links to the leftmost and
//!    rightmost leaf nodes. This allows `first()` and `end()` to be implemented in constant time
//!    by bypassing the tree traversal.
//!  * Intermediate Nodes: These pointers are currently not used for navigation.
//!
//! ## Variable-Sized Root
//!
//! To improve memory efficiency for small collections, the root node is variable-sized. It grows,
//! doubling in size at every step, through reallocation as items are added until it reaches the
//! maximum size. If the tree depth increases, the new root node is again initialized at the
//! smallest size class (on depth growth the new root will always contain two items, the old root
//! and its new sibling).
//!
//! All non-root nodes (both leaf and intermediate) are allocated at the maximum size, which can be
//! controlled through the NODE_SIZE const parameter. This simplifies balancing and merging logic
//! as it can be assumed that any time this is happening any nodes involved will be of the same
//! (maximum) size.
//!
//! ## Operational Optimizations
//!
//! The implementation includes several optimizations that prioritize performance and density over
//! strict B-tree invariants:
//!
//!  * Tail Insertion: When the tree detects strictly ascending insertions, it skips standard node
//!    rebalancing. This allows nodes to be filled to 100% capacity without the overhead of
//!    shifting items, maintaining high density for common sequential workloads.
//!  * Hinted Insertion: Providing a cursor as a hint allows the tree to attempt insertion
//!    directly into a non-full leaf node, potentially avoiding a full tree walk entirely.
//!
//! ## Depth Limitation
//!
//! For simplicity and to avoid dynamic memory usage for path tracking, the tree depth is capped at
//! a fixed constant (currently 8). This depth is sufficient to hold a vast number of items given
//! the branching factor of the nodes. A btree, in the kernel, that would exceed this branching
//! factor is, at least for all foreseeable use cases, just using too much kernel memory.
//!
//! ## Augmented State
//!
//! The BTree supports being augmented with custom state that is maintained and folded
//! hierarchically up the tree. This is done by providing an `Observer` type argument. The observer
//! defines the type of the augmented state and the functions to compute it for a leaf node and to
//! fold it between sibling nodes. Maintaining this state enables specialized efficient traversals,
//! such as finding a node by a cumulative sum or skipping entire subtrees during a `walk`
//! operation. When augmented, nodes reserve space for this state which reduces the maximum number
//! of items they can store.
//!
//! ## Validation
//!
//! VALIDATE is a const parameter, so that tests can always enable it whatever the build. With it,
//! the tree's internal consistency checks are assertions, including a search of the tree again
//! after every insert and remove, and debug_validate_tree (which checks ordering, leaf links and
//! depth, and augmented state) panics on an invalid tree instead of returning false. Without it,
//! none of these `btree_check!` checks are made in any build; only the key-ordering
//! `debug_assert!`s remain in debug builds.
//! Memory safety still does not depend on a correct Key implementation: key comparisons only pick
//! indexes within a node's count, the descent never compares an intermediate node's first bound
//! (a key below a wrong `Key::MIN` descends into the first child), and the two places where
//! comparisons choose a slot or a path (hinted insertion, and finding the path to an erased item)
//! check the result. Cursors borrow the tree, so the borrow checker rules out a cursor that
//! outlives a mutation; there is no generation tracking. `RawCursor` is the one exception: a
//! position without the borrow, whose `unsafe` methods make the caller responsible for that
//! instead.
//!
//! Shared cursors allow constant-time movement along the leaf list. Exclusive cursors support
//! hinted insertion, removal, replacement and modification. A past-end cursor uses MAX_VALUES on
//! the rightmost leaf; moving before the first item wraps the index to u32::MAX, and moving forward
//! from there returns to the first item.
//!
//! Insertions pre-reserve every allocation before modifying the tree. Allocation failure and
//! exhaustion of the fixed path depth return `InsertError::OutOfMemory`; duplicate keys return
//! `InsertError::DuplicateKey`. Both errors drop the supplied value and leave the tree
//! unchanged.
//!
//! Value destructors and observer callbacks must not unwind through tree mutations (the kernel
//! uses panic=abort). On an unexpected unwind, the detached allocations are leaked rather than
//! risking double destruction or accessing partially modified nodes. A modify callback has the
//! same no-unwind contract. Clear destroys each leaf's values from last to first, then empties the
//! leaf; if a destructor unwinds, the leaf's remaining values are leaked with the detached tree.

#![deny(missing_docs)]

#[cfg(is_kernel)]
mod global_slab_allocator;
#[cfg(is_kernel)]
pub use global_slab_allocator::GlobalSlabAllocator;
mod node;
mod tree;
mod util;

#[cfg(not(is_kernel))]
pub use tree::{BTree, Cursor, CursorMut, Iter, IterMut};
pub use tree::{
    DEFAULT_DATA_BITS, DEFAULT_NODE_SIZE, LeafAction, LeafIter, RawCursor, SubtreeAction,
    Utilization,
};
pub use util::{Allocator, InsertError, Key, NoopObserver, Observer};

/// A dense ordered container with inline owned values and fallible node allocation, defaulting to
/// [`NoopObserver`] and [`GlobalSlabAllocator`].
#[cfg(is_kernel)]
pub type BTree<
    K,
    V,
    O = NoopObserver,
    A = GlobalSlabAllocator,
    const NODE_SIZE: usize = DEFAULT_NODE_SIZE,
    const VALIDATE: bool = false,
    const PREV_DATA_BITS: usize = DEFAULT_DATA_BITS,
    const NEXT_DATA_BITS: usize = DEFAULT_DATA_BITS,
> = tree::BTree<K, V, O, A, NODE_SIZE, VALIDATE, PREV_DATA_BITS, NEXT_DATA_BITS>;

/// A copyable shared cursor into a [`BTree`], defaulting to [`NoopObserver`] and
/// [`GlobalSlabAllocator`].
#[cfg(is_kernel)]
pub type Cursor<
    'a,
    K,
    V,
    O = NoopObserver,
    A = GlobalSlabAllocator,
    const NODE_SIZE: usize = DEFAULT_NODE_SIZE,
    const VALIDATE: bool = false,
    const PREV_DATA_BITS: usize = DEFAULT_DATA_BITS,
    const NEXT_DATA_BITS: usize = DEFAULT_DATA_BITS,
> = tree::Cursor<'a, K, V, O, A, NODE_SIZE, VALIDATE, PREV_DATA_BITS, NEXT_DATA_BITS>;

/// An exclusive cursor into a [`BTree`], defaulting to [`NoopObserver`] and
/// [`GlobalSlabAllocator`].
#[cfg(is_kernel)]
pub type CursorMut<
    'a,
    K,
    V,
    O = NoopObserver,
    A = GlobalSlabAllocator,
    const NODE_SIZE: usize = DEFAULT_NODE_SIZE,
    const VALIDATE: bool = false,
    const PREV_DATA_BITS: usize = DEFAULT_DATA_BITS,
    const NEXT_DATA_BITS: usize = DEFAULT_DATA_BITS,
> = tree::CursorMut<'a, K, V, O, A, NODE_SIZE, VALIDATE, PREV_DATA_BITS, NEXT_DATA_BITS>;

/// A double-ended shared iterator over a [`BTree`], defaulting to [`NoopObserver`] and
/// [`GlobalSlabAllocator`].
#[cfg(is_kernel)]
pub type Iter<
    'a,
    K,
    V,
    O = NoopObserver,
    A = GlobalSlabAllocator,
    const NODE_SIZE: usize = DEFAULT_NODE_SIZE,
    const VALIDATE: bool = false,
    const PREV_DATA_BITS: usize = DEFAULT_DATA_BITS,
    const NEXT_DATA_BITS: usize = DEFAULT_DATA_BITS,
> = tree::Iter<'a, K, V, O, A, NODE_SIZE, VALIDATE, PREV_DATA_BITS, NEXT_DATA_BITS>;

/// A double-ended mutable iterator over an unaugmented [`BTree`], defaulting to
/// [`GlobalSlabAllocator`].
#[cfg(is_kernel)]
pub type IterMut<
    'a,
    K,
    V,
    A = GlobalSlabAllocator,
    const NODE_SIZE: usize = DEFAULT_NODE_SIZE,
    const VALIDATE: bool = false,
    const PREV_DATA_BITS: usize = DEFAULT_DATA_BITS,
    const NEXT_DATA_BITS: usize = DEFAULT_DATA_BITS,
> = tree::IterMut<'a, K, V, A, NODE_SIZE, VALIDATE, PREV_DATA_BITS, NEXT_DATA_BITS>;
