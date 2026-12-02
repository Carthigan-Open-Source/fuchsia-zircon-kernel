// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Node, trait, path-tracking, and reservation primitives for a non-intrusive B*+-tree.
//!
//! This library defines the public traits and error type (`Key`, `Allocator`, `Observer`,
//! `NoopObserver`, and `InsertError`) together with the internal node layout, bit-packed link
//! metadata, leaf position stepping, ancestor path tracking, and block pre-reservation primitives.
//!
//! # Public Traits and Error Type
//!
//! * `Key`: `Copy + Ord` keys with a `MIN` constant representing negative infinity on the leftmost
//!   path of intermediate nodes. Incorrect `Ord` implementations cannot cause memory unsafety.
//! * `Allocator`: supplies and frees power-of-two sized blocks aligned to their size, up to
//!   `Allocator::MAX_NODE_SIZE`, so no `alloc` crate dependency is required.
//! * `Observer` and `NoopObserver`: compute per-leaf augmented state (`calculate`) and combine
//!   adjacent sibling states (`fold`). Setting `Observer::IS_NOOP` compiles out state updates;
//!   zero-sized states without `IS_NOOP` still invoke callbacks.
//! * `InsertError<V>`: returns ownership of the caller's value on allocation or path-depth
//!   exhaustion (`OutOfMemory`) or when an equal key is already present (`DuplicateKey`).
//!
//! # Node Layout, Size Classes, and Metadata Packing
//!
//! Every node (`Node` / `NodeRef`) occupies a power-of-two sized and size-aligned allocation from
//! `SMALLEST_ONE_ITEM_NODE` up to `NODE_SIZE` (which must hold at least `MAX_VALUES >= 10` items).
//! Size classes double at each step (`0..NUM_SIZE_CLASSES`), allowing a variable-sized root node
//! to grow in small power-of-two increments while non-root nodes use the full `NODE_SIZE`.
//!
//! Only the fixed header (`prev`, `next`, and `aug_state`, rounded up to `Item<K, V>` alignment as
//! `HEADER_SIZE`) is a Rust struct; no parent pointers are stored. Because node blocks are aligned
//! to at least `SMALLEST_ONE_ITEM_NODE`, low pointer bits are free for metadata via
//! `fbl::PackedPointer` while preserving pointer provenance (`map_addr` / `with_addr`). Because
//! Rust cannot compute a const generic argument from other generic parameters without
//! `generic_const_exprs`, `PREV_DATA_BITS` and `NEXT_DATA_BITS` are const parameters on the node
//! type validated at compile time by `check_layout` (each at least `MIN_PREV_DATA_BITS` /
//! `MIN_NEXT_DATA_BITS` and fitting within the alignment of `SMALLEST_ONE_ITEM_NODE`):
//!
//! * `prev` packs the size class and the `is_leaf` bit (`PREV_DATA_BITS`). Its pointer links leaf
//!   nodes backward or, on a non-leaf root, points to the leftmost leaf.
//! * `next` packs the initialized item count (`0..=MAX_VALUES`, `NEXT_DATA_BITS`). Its pointer
//!   links leaf nodes forward or, on a non-leaf root, points to the rightmost leaf.
//!
//! # Trailing `Item` and `Slot` Storage
//!
//! Up to `max_count_from_size(size)` `Item<K, V>` entries trail the header inside the same block
//! allocation; every projection into the trailing item array starts from the block's raw pointer.
//! Each `Item<K, V>` pairs a key `K` with a `Slot<V>` union holding either `ManuallyDrop<V>` (an
//! inline owned value in a leaf node) or `NonNull<()>` (a child node block in an intermediate
//! node, where each slot's key stores that child subtree's minimum key bound and slot `0` acts as
//! negative infinity). `NodeRef` provides initialization (`init`, `init_copy_insert`), linear
//! upper-bound search and child index lookup, and bitwise item moves (`push`, `insert`, `erase`,
//! `rotate_left`, `rotate_right`, and `merge_from`) that transfer ownership without running `Drop`.
//!
//! # Position, Path Tracking, and Pre-Reservation
//!
//! * `Position`: pairs an optional node handle with a slot index and steps forward or backward
//!   across linked leaves, using `MAX_VALUES` on the rightmost leaf for past-end and a sticky
//!   `u32::MAX` sentinel before the first item.
//! * `PathTracker`: fixed-capacity stack (`MAX_PATH = 8`) of ancestor `Position`s for upward
//!   walks, with `reset_path` to replay a recorded path across a dry-run reservation pass and an
//!   execution pass without dynamic allocation.
//! * `Allocations`: pre-reserves power-of-two node blocks from an `Allocator` into an intrusive
//!   FIFO linked list stored inside the blocks themselves, returning blocks in reservation order
//!   via `take_next` and freeing any unused blocks on `Drop`.
//!
//! # Validation
//!
//! `VALIDATE` is a `bool` const parameter on `NodeRef`. Constant-time internal invariant checks
//! (`btree_check!`, covering block size, capacity, and slot bounds) run only when `VALIDATE` is
//! `true` and compile out otherwise; tests set `VALIDATE` to enable them. Key-ordering assertions
//! are `debug_assert!`s and run when debug assertions are enabled.

#![deny(missing_docs)]

// Kernel-only global node slabs; host builds of this library supply their own allocators.
#[cfg(is_kernel)]
mod global_slab_allocator;
mod node;
mod util;

pub use util::{Allocator, InsertError, Key, NoopObserver, Observer};
