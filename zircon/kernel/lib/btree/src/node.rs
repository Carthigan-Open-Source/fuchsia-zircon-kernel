// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use core::marker::PhantomData;
use core::mem::ManuallyDrop;
use core::ptr::{self, NonNull};
use core::slice;

use fbl::PackedPointer;

use super::util::{Item, Key, Position, btree_check};

/// BTree node implementation.
///
/// This is a B-tree variant that resembles a B+tree in that all values are stored in the leaf
/// nodes. Intermediate nodes store keys that represent the *minimum* possible key for each of
/// their child subtrees, rather than keys 'between' child pointers as in standard B-trees.
///
/// The first key (at index 0) of every intermediate node effectively represents -infinity, which
/// ensures that any key less than the first explicit key in the second slot traverses into the
/// first child. That first bound is inherited when splitting (`Key::MIN` on the leftmost path).
/// Because intermediate nodes store minimum keys rather than exact keys, a symmetric lower_bound
/// across both leaf and intermediate nodes is not possible, so searches always use upper_bound to
/// find the correct subtree.
///
/// Only the header is a Rust struct. The node is allocated in blocks of varying sizes, and its
/// items trail the header in the same block; the block size, stored packed in the `prev` link,
/// determines how many items follow (see `max_count`). Trailing items belong to the allocation,
/// not to a header reference. Every projection into that allocation starts from the original
/// allocation pointer.
// TODO(https://fxbug.dev/494059275): The node knows if it is a leaf node or not and could avoid
// using this extraneous left most key, avoiding the need to keep it consistent. Actually reusing
// that memory to store an additional pointer in intermediate nodes would be more challenging.
#[repr(C)]
struct Node<
    K,
    V,
    S,
    const NODE_SIZE: usize,
    const VALIDATE: bool,
    const PREV_DATA_BITS: usize,
    const NEXT_DATA_BITS: usize,
> {
    // Compile-time alignment checks on `Self` are disabled (`false`) because `align_of::<Self>()`
    // reflects only the header, whereas node blocks are aligned to their allocation size (at least
    // `SMALLEST_ONE_ITEM_NODE`). `check_layout()` validates the bit counts against that block
    // alignment.
    prev: PackedPointer<Self, PREV_DATA_BITS, false>,
    next: PackedPointer<Self, NEXT_DATA_BITS, false>,
    aug_state: S,
    marker: PhantomData<(K, V)>,
}

#[repr(transparent)]
pub(super) struct NodeRef<
    K,
    V,
    S,
    const NODE_SIZE: usize,
    const VALIDATE: bool,
    const PREV_DATA_BITS: usize,
    const NEXT_DATA_BITS: usize,
> {
    ptr: NonNull<Node<K, V, S, NODE_SIZE, VALIDATE, PREV_DATA_BITS, NEXT_DATA_BITS>>,
}
impl<K, V, S, const N: usize, const C: bool, const PB: usize, const NB: usize> Copy
    for NodeRef<K, V, S, N, C, PB, NB>
{
}
impl<K, V, S, const N: usize, const C: bool, const PB: usize, const NB: usize> Clone
    for NodeRef<K, V, S, N, C, PB, NB>
{
    fn clone(&self) -> Self {
        *self
    }
}
impl<K, V, S, const N: usize, const C: bool, const PB: usize, const NB: usize> PartialEq
    for NodeRef<K, V, S, N, C, PB, NB>
{
    fn eq(&self, other: &Self) -> bool {
        self.ptr == other.ptr
    }
}
impl<K, V, S, const N: usize, const C: bool, const PB: usize, const NB: usize> Eq
    for NodeRef<K, V, S, N, C, PB, NB>
{
}
impl<K, V, S, const N: usize, const C: bool, const PB: usize, const NB: usize>
    NodeRef<K, V, S, N, C, PB, NB>
{
    /// The address of this node's block, type-erased: what an intermediate slot stores as a child
    /// link and what goes back to the allocator. No `NodeRef` can be built from it outside this
    /// module, so handing it out does not let safe code forge a handle.
    #[inline]
    pub fn as_non_null(self) -> NonNull<()> {
        self.ptr.cast()
    }
}

impl<
    K: Key,
    V,
    S: Copy + Default,
    const NODE_SIZE: usize,
    const VALIDATE: bool,
    const PREV_DATA_BITS: usize,
    const NEXT_DATA_BITS: usize,
> NodeRef<K, V, S, NODE_SIZE, VALIDATE, PREV_DATA_BITS, NEXT_DATA_BITS>
{
    /// Size of the node header: the two packed link words plus the augmented state, rounded up to
    /// the item alignment. A zero-sized augmented state takes no space.
    pub const HEADER_SIZE: usize =
        size_of::<Node<K, V, S, NODE_SIZE, VALIDATE, PREV_DATA_BITS, NEXT_DATA_BITS>>()
            .next_multiple_of(align_of::<Item<K, V>>());
    /// Size of the smallest node (a power of two) that can hold the header and `count` items.
    pub const fn size_for_count(count: usize) -> usize {
        (Self::HEADER_SIZE + size_of::<Item<K, V>>() * count).next_power_of_two()
    }
    /// Size of the smallest node that can hold at least 1 item. It is invalid to attempt to create
    /// a node smaller than this.
    pub const SMALLEST_ONE_ITEM_NODE: usize = Self::size_for_count(1);
    /// Size of the smallest node that can hold at least 2 items.
    pub const SMALLEST_TWO_ITEM_NODE: usize = Self::size_for_count(2);
    /// Number of different node sizes possible.
    pub const NUM_SIZE_CLASSES: usize =
        (NODE_SIZE.ilog2() - Self::SMALLEST_ONE_ITEM_NODE.ilog2() + 1) as usize;
    /// Number of bits needed to represent the size classes `0..NUM_SIZE_CLASSES`: zero when there
    /// is only one.
    pub const SIZE_CLASS_BITS: u32 = usize::BITS - (Self::NUM_SIZE_CLASSES - 1).leading_zeros();
    /// Use the next bit as the 'is_leaf' flag. This is the 0-based index of the leaf bit.
    pub const IS_LEAF_BIT: u32 = Self::SIZE_CLASS_BITS;
    /// Minimum number of bits needed to store the size class and `is_leaf` flag with the `prev`
    /// link; `PREV_DATA_BITS` must be at least this.
    pub const MIN_PREV_DATA_BITS: u32 = Self::IS_LEAF_BIT + 1;
    /// The maximum count, which is stored with the `next` link. Similarly the maximum count must
    /// fit into a pointer to every size class. This requirement avoids having to dynamically size
    /// the mask of the count based on the current size class.
    pub const MAX_VALUES: u32 = Self::max_count_from_size(NODE_SIZE);
    /// Minimum number of bits needed to store the count (at most `MAX_VALUES`) with the `next`
    /// link; `NEXT_DATA_BITS` must be at least this.
    pub const MIN_NEXT_DATA_BITS: u32 = u32::BITS - Self::MAX_VALUES.leading_zeros();
    /// The target min values only applies to non-root nodes, and so is derived from `MAX_VALUES`.
    pub const TARGET_MIN_VALUES: u32 = Self::MAX_VALUES / 2;
    /// Calculates our maximum count given a size in bytes.
    pub const fn max_count_from_size(bytes: usize) -> u32 {
        (bytes as u32 - Self::HEADER_SIZE as u32) / size_of::<Item<K, V>>() as u32
    }
    /// Whether `max_count()` can compute `(base << size_class) - hdr` directly in `u32` instead of
    /// shifting `SMALLEST_ONE_ITEM_NODE` in `usize`, subtracting `HEADER_SIZE`, and dividing.
    const FAST_MAX_COUNT: bool = {
        let item = size_of::<Item<K, V>>();
        Self::NUM_SIZE_CLASSES <= u32::BITS as usize
            && Self::SMALLEST_ONE_ITEM_NODE.is_multiple_of(item)
            && Self::HEADER_SIZE.is_multiple_of(item)
            && (Self::SMALLEST_ONE_ITEM_NODE / item)
                <= (u32::MAX as usize) >> (Self::NUM_SIZE_CLASSES - 1)
    };
    /// The size class of a node of `bytes` bytes: 0 for `SMALLEST_ONE_ITEM_NODE`.
    ///
    /// Because node sizes are powers of two at least `SMALLEST_ONE_ITEM_NODE`, dividing and
    /// counting trailing zeros avoids a panic path even when `VALIDATE` is `false`.
    pub const fn size_bytes_to_class(bytes: usize) -> usize {
        (bytes / Self::SMALLEST_ONE_ITEM_NODE).trailing_zeros() as usize
    }
    /// Validates at compile time that this node configuration can be laid out and that
    /// `PREV_DATA_BITS` and `NEXT_DATA_BITS` both hold their packed metadata and fit within the
    /// alignment of `SMALLEST_ONE_ITEM_NODE`. Evaluate in a `const` block, as `init` does.
    pub const fn check_layout() {
        assert!(NODE_SIZE.is_power_of_two());
        assert!(Self::SMALLEST_ONE_ITEM_NODE <= NODE_SIZE);
        assert!(Self::SMALLEST_TWO_ITEM_NODE <= NODE_SIZE);
        // The byte offsets must fit `isize`, and `MAX_VALUES` must stay strictly below `u32::MAX`
        // (reserved as `Position`'s before-begin sentinel).
        assert!(NODE_SIZE <= isize::MAX as usize);
        assert!(NODE_SIZE <= u32::MAX as usize);
        assert!((NODE_SIZE - Self::HEADER_SIZE) / size_of::<Item<K, V>>() < u32::MAX as usize);
        // Ensure that the largest node can hold a 'decent' number of items. This ensures that a
        // tree is not accidentally built that will easily overflow the 8 depth limit.
        assert!(Self::MAX_VALUES >= 10);
        assert!(Self::size_bytes_to_class(Self::SMALLEST_ONE_ITEM_NODE) == 0);
        assert!(Self::size_bytes_to_class(NODE_SIZE) == Self::NUM_SIZE_CLASSES - 1);
        assert!(
            PREV_DATA_BITS >= Self::MIN_PREV_DATA_BITS as usize,
            "PREV_DATA_BITS cannot hold the size class and leaf flag"
        );
        assert!(
            PREV_DATA_BITS < usize::BITS as usize
                && (1usize << PREV_DATA_BITS) <= Self::SMALLEST_ONE_ITEM_NODE,
            "PREV_DATA_BITS exceeds the smallest node's alignment"
        );
        assert!(
            NEXT_DATA_BITS >= Self::MIN_NEXT_DATA_BITS as usize,
            "NEXT_DATA_BITS cannot hold the maximum count"
        );
        assert!(
            NEXT_DATA_BITS < usize::BITS as usize
                && (1usize << NEXT_DATA_BITS) <= Self::SMALLEST_ONE_ITEM_NODE,
            "NEXT_DATA_BITS exceeds the smallest node's alignment"
        );
        if Self::FAST_MAX_COUNT {
            let item = size_of::<Item<K, V>>();
            let base = (Self::SMALLEST_ONE_ITEM_NODE / item) as u32;
            let hdr = (Self::HEADER_SIZE / item) as u32;
            let mut c = 0;
            while c < Self::NUM_SIZE_CLASSES {
                assert!(
                    (base << c) - hdr
                        == Self::max_count_from_size(Self::SMALLEST_ONE_ITEM_NODE << c)
                );
                c += 1;
            }
        }
    }

    /// Initializes a node in `block` that holds `items` in strictly ascending key order (checked
    /// with `debug_assert!` by `push`). Every node is told its size and whether it is a leaf. The
    /// size gives the number of items that can follow the header, by telling us the total size of
    /// the allocation we are situated in; it is stored with the `prev` link along with whether or
    /// not this is a leaf node. `M <= MAX_VALUES` is checked at compile time.
    ///
    /// # Safety
    ///
    /// * `block` is an exclusively owned allocation of `size` bytes aligned to `size` (alignment
    ///   checked only with `VALIDATE`).
    /// * `size` is a power of two from `SMALLEST_ONE_ITEM_NODE` to `NODE_SIZE` (checked only with
    ///   `VALIDATE`).
    /// * `items` fit a node of that size (`M <= max_count_from_size(size)`, checked only with
    ///   `VALIDATE`), and each has the field appropriate to `leaf` initialized.
    pub unsafe fn init<const M: usize>(
        block: NonNull<u8>,
        size: usize,
        leaf: bool,
        items: [Item<K, V>; M],
    ) -> Self {
        const {
            Self::check_layout();
            assert!(M <= Self::MAX_VALUES as usize);
        }
        btree_check!(
            VALIDATE,
            size.is_power_of_two() && (Self::SMALLEST_ONE_ITEM_NODE..=NODE_SIZE).contains(&size)
        );
        btree_check!(VALIDATE, block.addr().get().is_multiple_of(size));
        btree_check!(VALIDATE, M <= Self::max_count_from_size(size) as usize);
        let node = Self { ptr: block.cast() };
        // SAFETY: The caller guarantees `block` is an exclusively owned `size`-byte, `size`-aligned
        // allocation with `size` a power of two in `SMALLEST_ONE_ITEM_NODE..=NODE_SIZE` (covering
        // `Node`'s size and alignment), large enough for the header and `M` trailing items with the
        // union field matching `leaf`. `check_layout()` guarantees the size class and leaf flag fit
        // `PREV_DATA_BITS`.
        unsafe {
            node.ptr.as_ptr().write(Node {
                prev: PackedPointer::new(
                    ptr::null_mut(),
                    Self::size_bytes_to_class(size) | if leaf { Self::IS_LEAF_MASK } else { 0 },
                ),
                next: PackedPointer::null(),
                aug_state: S::default(),
                marker: PhantomData,
            });
            for item in items {
                node.push(item);
            }
        }
        node
    }

    /// # Safety
    /// `src` is exclusively owned; `block` and `size` meet `init`'s requirements, `block` is
    /// distinct from `src`'s block, and `size` exceeds `src.size_bytes()` (checked only with
    /// `VALIDATE`). `index <= src.count()`, and `item` has the field appropriate to `src`'s kind.
    /// Ownership of the source's items moves to the new node, so the caller frees the source
    /// without touching its items.
    pub unsafe fn init_copy_insert(
        block: NonNull<u8>,
        size: usize,
        src: Self,
        item: Item<K, V>,
        index: u32,
    ) -> Self {
        // SAFETY: The caller guarantees `block` is a distinct fresh `size`-byte allocation larger
        // than `src`, `src` is exclusively owned, `index <= src.count()`, and `item` matches
        // `src`'s kind; all items move bitwise into `node`.
        unsafe {
            btree_check!(VALIDATE, size > src.size_bytes());
            let node = Self::init(block, size, src.is_leaf(), []);
            node.set_prev(src.prev());
            node.set_next(src.next());
            node.copy_insert(index, item, src);
            node.set_count(src.count() + 1);
            node
        }
    }

    /// # Safety
    /// The handle must reference a live initialized header whose `next` field (packing `count`) is
    /// not concurrently mutated (`aug_state` is not read). For the scalar accessors below, the
    /// `prev` and `next` link/count fields they read must not be concurrently mutated (`aug_state`
    /// is not read).
    #[inline]
    pub unsafe fn count(self) -> u32 {
        // SAFETY: The caller guarantees the header is live and its initialized `next` field is
        // not concurrently mutated; only `next` is read without borrowing the whole header or
        // items.
        unsafe {
            let next = &raw const (*self.ptr.as_ptr()).next;
            (*next).data() as u32
        }
    }
    /// # Safety
    /// The header must be live and exclusively accessible; `count` items must be initialized before
    /// any item access. Moving items may temporarily leave holes, which must not be observed.
    /// `count` must not exceed `max_count()` (checked only with `VALIDATE`).
    #[inline]
    pub unsafe fn set_count(self, count: u32) {
        // SAFETY: The caller guarantees exclusive access to the live header and
        // `count <= self.max_count()`; only the `next` field is mutated.
        unsafe {
            btree_check!(VALIDATE, count <= self.max_count());
            let next = &raw mut (*self.ptr.as_ptr()).next;
            (*next).set_data(count as usize);
        }
    }
    /// # Safety
    /// The header is live and its prev field is readable.
    #[inline]
    pub unsafe fn size_bytes(self) -> usize {
        // SAFETY: `size_class` reads only the header's `prev` field, which the caller guarantees
        // is live and readable.
        unsafe { Self::SMALLEST_ONE_ITEM_NODE << self.size_class() }
    }
    /// # Safety
    /// The header is live and its prev field is readable.
    #[inline]
    pub unsafe fn is_leaf(self) -> bool {
        // SAFETY: The caller guarantees the header is live and its `prev` field is readable; only
        // the initialized `prev` field is read.
        unsafe {
            let prev = &raw const (*self.ptr.as_ptr()).prev;
            ((*prev).data() & Self::IS_LEAF_MASK) != 0
        }
    }
    /// # Safety
    /// The header is live and readable.
    #[inline]
    pub unsafe fn max_count(self) -> u32 {
        // SAFETY: `size_class` reads only the header's `prev` field, which the caller guarantees
        // is live and readable.
        unsafe {
            if Self::FAST_MAX_COUNT {
                let base = (Self::SMALLEST_ONE_ITEM_NODE / size_of::<Item<K, V>>()) as u32;
                let hdr = (Self::HEADER_SIZE / size_of::<Item<K, V>>()) as u32;
                (base << self.size_class()) - hdr
            } else {
                Self::max_count_from_size(Self::SMALLEST_ONE_ITEM_NODE << self.size_class())
            }
        }
    }
    /// # Safety
    /// The header is live and readable.
    #[inline]
    pub unsafe fn is_full(self) -> bool {
        // SAFETY: `count` and `max_count` read only the header's link fields, which the caller
        // guarantees are live and readable.
        unsafe { self.count() == self.max_count() }
    }
    /// # Safety
    /// The header is live and readable.
    #[inline]
    pub unsafe fn is_empty(self) -> bool {
        // SAFETY: `count` reads only the header's `next` field, which the caller guarantees is
        // live and readable.
        unsafe { self.count() == 0 }
    }
    /// # Safety
    /// The header is live and its `next` field (packing `count`) is readable (not concurrently
    /// mutated; `aug_state` is not read).
    #[inline]
    pub unsafe fn valid_index(self, index: u32) -> bool {
        // SAFETY: `count` reads only the header's `next` field, which the caller guarantees is
        // live and not concurrently mutated.
        unsafe { index < self.count() }
    }
    /// # Safety
    /// The header and its link field are initialized; any returned link is used only while live.
    #[inline]
    pub unsafe fn prev(self) -> Option<Self> {
        // SAFETY: The caller guarantees the header and its `prev` link field are live and
        // readable; only `prev` is read without deriving a reference to the whole header.
        unsafe {
            let prev = &raw const (*self.ptr.as_ptr()).prev;
            NonNull::new((*prev).ptr()).map(|ptr| Self { ptr })
        }
    }
    /// # Safety
    /// As for `prev`.
    #[inline]
    pub unsafe fn next(self) -> Option<Self> {
        // SAFETY: The caller guarantees the header and its `next` link field are live and
        // readable; only `next` is read without deriving a reference to the whole header.
        unsafe {
            let next = &raw const (*self.ptr.as_ptr()).next;
            NonNull::new((*next).ptr()).map(|ptr| Self { ptr })
        }
    }
    /// # Safety
    /// The header's prev field is exclusively accessible; the link has compatible alignment.
    #[inline]
    pub unsafe fn set_prev(self, node: Option<Self>) {
        // SAFETY: The caller guarantees exclusive access to the live `prev` field and that `node`,
        // if present, is aligned to at least `1 << PREV_DATA_BITS`.
        unsafe {
            let prev = &raw mut (*self.ptr.as_ptr()).prev;
            (*prev).set_ptr(node.map_or(ptr::null_mut(), |n| n.ptr.as_ptr()));
        }
    }
    /// # Safety
    /// The header's next field is exclusively accessible; the link has compatible alignment.
    #[inline]
    pub unsafe fn set_next(self, node: Option<Self>) {
        // SAFETY: The caller guarantees exclusive access to the live `next` field and that `node`,
        // if present, is aligned to at least `1 << NEXT_DATA_BITS`.
        unsafe {
            let next = &raw mut (*self.ptr.as_ptr()).next;
            (*next).set_ptr(node.map_or(ptr::null_mut(), |n| n.ptr.as_ptr()));
        }
    }
    /// # Safety
    /// For all of `'a`, the node stays live (its block is not deallocated) and its augmented state
    /// is not written through any path (`aug_state_mut` or a raw pointer).
    #[inline]
    pub unsafe fn aug_state<'a>(self) -> &'a S {
        // SAFETY: The caller guarantees the node stays live and `aug_state` is initialized and not
        // written through any path for all of `'a`.
        unsafe {
            let state = &raw const (*self.ptr.as_ptr()).aug_state;
            &*state
        }
    }
    /// # Safety
    /// For all of `'a`, the node stays live (its block is not deallocated) and its augmented state
    /// is accessed only through the returned reference.
    #[inline]
    pub unsafe fn aug_state_mut<'a>(self) -> &'a mut S {
        // SAFETY: The caller guarantees the node stays live and `aug_state` is initialized and
        // accessed only through the returned reference for all of `'a`.
        unsafe {
            let state = &raw mut (*self.ptr.as_ptr()).aug_state;
            &mut *state
        }
    }
    /// # Safety
    /// For all of `'a`, the node stays live (its block is not deallocated) and no item in
    /// `0..count()` is written or mutably borrowed through any path: no `insert`, `push`, `erase`,
    /// rotate, merge, `update_key`, `value_mut`, `take_value`, or `set_count` on this node.
    #[inline]
    pub unsafe fn items<'a>(self) -> &'a [Item<K, V>] {
        // SAFETY: The caller guarantees the node stays live and no item in `0..count()` is written
        // or mutably borrowed for all of `'a`, and `0..count()` is the initialized prefix trailing
        // the header.
        unsafe { slice::from_raw_parts(self.items_ptr(), self.count() as usize) }
    }
    // The single-item accessors below take an `index` that must be below `count()`; it is checked
    // only with `VALIDATE` (`update_key` checks it only with debug assertions). Callers must
    // derive indexes from counts, or clamp comparison-derived ones, so that an inconsistent `Ord`
    // cannot produce an out-of-range index.

    /// # Safety
    /// `index` is below `count()`. For all of `'a`, the node stays live (its block is not
    /// deallocated) and the item at `index` is not written or mutably borrowed through any path
    /// (see `items`). When `VALIDATE` is true, the node's `next` link/count field must not be
    /// concurrently mutated during the call (read via `valid_index`).
    #[inline]
    pub unsafe fn get<'a>(self, index: u32) -> &'a Item<K, V> {
        // SAFETY: The caller guarantees `index < count()`, the slot is initialized, the node stays
        // live with no writes or mutable borrows of the item at `index` for all of `'a`, and
        // (when `VALIDATE` is true) its `next` link/count field is not concurrently mutated during
        // the call.
        unsafe {
            btree_check!(VALIDATE, self.valid_index(index));
            &*self.items_ptr().add(index as usize)
        }
    }
    /// # Safety
    /// The node is live and the key at `index` (below `count()`) is readable. Values in this node,
    /// including the one at `index`, may be mutably borrowed: only the key is read. When
    /// `VALIDATE` is true, the node's `next` link/count field must not be concurrently mutated
    /// during the call (read via `valid_index`).
    #[inline]
    pub unsafe fn key(self, index: u32) -> K {
        // SAFETY: The caller guarantees the node is live, the key at `index < count()` is
        // initialized and readable, and (when `VALIDATE` is true) its `next` link/count field is
        // not concurrently mutated during the call; projecting only `.key` avoids aliasing any
        // live `&mut V`.
        unsafe {
            btree_check!(VALIDATE, self.valid_index(index));
            ptr::read(&raw const (*self.items_ptr().add(index as usize)).key)
        }
    }
    /// Projects a read-only non-null pointer to the value at `index` without forming a reference.
    ///
    /// # Safety
    /// This is a leaf and `index` is below `count()`. The node is live, and when `VALIDATE` is
    /// true, its `prev` and `next` link/count fields must not be concurrently mutated during the
    /// call (read via `is_leaf` and `valid_index`). Values in this node, including the one at
    /// `index`, may be mutably borrowed or concurrently written: no reference to the value is
    /// formed.
    ///
    /// # Safety-usable invariant
    /// Returns a non-null pointer aligned to `V` pointing to the `V` in slot `index` of `self`
    /// (initialized unless moved out via `take_value`). Because no reference is formed, the
    /// pointer keeps the node allocation's raw provenance and survives finished in-place writes
    /// and mutable borrows of that `V`: as long as the node stays live and the item stays at
    /// `index` (no structural mutation or move-out), any shared read through it (for example via
    /// `NonNull::as_ref`) is valid whenever no write or mutable borrow of that `V` overlaps the
    /// read. It does not grant write permission (use `value_mut` for mutation).
    #[inline]
    pub unsafe fn value_ptr(self, index: u32) -> NonNull<V> {
        // SAFETY: The caller guarantees a live leaf, `index < count()`, and (when `VALIDATE` is
        // true) no concurrent mutation of the header's `prev` or `next` link/count fields,
        // discharging `is_leaf`, `valid_index`, and `items_ptr`. Since `index < count() <=
        // max_count()`, `items_ptr().add(index as usize)` stays in bounds of the live node block.
        // Because the block is aligned to its power-of-two size (`>= SMALLEST_ONE_ITEM_NODE >=
        // align_of::<Item<K, V>>()`), `HEADER_SIZE` is a positive multiple of
        // `align_of::<Item<K, V>>()`, `Item` and `Slot` are `#[repr(C)]`, and `ManuallyDrop<V>` is
        // `#[repr(transparent)]`, the projected pointer is aligned to `V` and non-null (it lies
        // inside a live allocation starting at the non-null `Node` header with `HEADER_SIZE > 0`,
        // including when `V` is a ZST). Projecting via `&raw const` forms no reference to the slot
        // or `V`.
        unsafe {
            btree_check!(VALIDATE, self.is_leaf() && self.valid_index(index));
            NonNull::new_unchecked(
                (&raw const (*self.items_ptr().add(index as usize)).slot.value)
                    .cast::<V>()
                    .cast_mut(),
            )
        }
    }
    /// # Safety
    /// This is a leaf and `index` is below `count()`. For all of `'a`, the node stays live (its
    /// block is not deallocated) and the indexed value is initialized and accessed only through
    /// the returned reference.
    #[inline]
    pub unsafe fn value_mut<'a>(self, index: u32) -> &'a mut V {
        // SAFETY: The caller guarantees a live leaf, `index < count()`, and exclusive access to
        // the initialized value at `index` for all of `'a`; only this value is borrowed, so keys
        // and other values in the node stay accessible.
        unsafe {
            btree_check!(VALIDATE, self.is_leaf() && self.valid_index(index));
            &mut *(&raw mut (*self.items_ptr().add(index as usize)).slot.value).cast::<V>()
        }
    }
    /// # Safety
    /// This is a leaf, `index` is below `count()`, and the indexed value is initialized and not
    /// borrowed. Ownership is transferred out exactly once, leaving moved-from bits in the value
    /// of a slot that is still within `0..count()`: the caller must erase the slot (or overwrite
    /// it with a new item) before that value can be read, borrowed, or dropped again, so before
    /// any `items()`, `get()`, `value_mut()`, or `take_value()` that covers it. The slot's key is
    /// not moved and stays readable (`key`, `upper_bound`) until then.
    #[inline]
    pub unsafe fn take_value(self, index: u32) -> V {
        // SAFETY: The caller guarantees an initialized, unborrowed leaf value at `index < count()`,
        // and that the moved-from value is not read, borrowed, or dropped again before the slot is
        // erased or overwritten, so this bitwise read makes the returned value its only owner.
        unsafe {
            btree_check!(VALIDATE, self.is_leaf() && self.valid_index(index));
            ManuallyDrop::into_inner(ptr::read(
                &raw const (*self.items_ptr().add(index as usize)).slot.value,
            ))
        }
    }
    /// Updates the key at the given index. It is the caller's responsibility to ensure this results
    /// in a valid tree.
    ///
    /// # Safety
    /// `index` is below `count()`, the key at `index` is exclusively accessible, and the keys of
    /// the neighbouring slots are readable. Values in this node may be mutably borrowed: only keys
    /// are accessed.
    #[inline]
    pub unsafe fn update_key(self, index: u32, key: K) {
        // SAFETY: The caller guarantees `index < count()`, exclusive access to the key at `index`,
        // and readable neighbouring keys; only key fields are read or written, so live `&mut V`
        // borrows are not aliased.
        unsafe {
            debug_assert!({
                let count = self.count();
                index < count
                    && (index == 0 || self.key(index - 1) < key)
                    && (index + 1 == count || key < self.key(index + 1))
            });
            (*self.items_ptr().add(index as usize)).key = key;
        }
    }
    /// # Safety
    /// This is a live intermediate node and `index` is below `count()`. The child link in that
    /// slot was produced by `as_non_null()` on a `NodeRef` of exactly this type (the same `K`,
    /// `V`, `S`, and const parameters), and that node is still live.
    #[inline]
    pub unsafe fn child(self, index: u32) -> Self {
        // SAFETY: The node kind selects the active union field. The caller guarantees
        // `index < count()` and that the slot holds what `as_non_null()` returned for a live node
        // of this exact `NodeRef` type, so the cast restores the erased pointer type.
        unsafe {
            btree_check!(VALIDATE, !self.is_leaf() && self.valid_index(index));
            Self { ptr: (*self.items_ptr().add(index as usize)).slot.child.cast() }
        }
    }
    /// Returns the index of the upper bound of `key`, or `count()` if `key` is beyond this node.
    /// Due to how intermediate nodes are represented there is no lower_bound operation on
    /// intermediate nodes as it does not have a symmetric implementation for both intermediate and
    /// leaf nodes; [`lower_bound`](Self::lower_bound) is leaf-only.
    ///
    /// # Safety
    /// This is a live node whose keys in `0..count()` are readable. Its values may be mutably
    /// borrowed: only keys are read.
    #[inline]
    pub unsafe fn upper_bound(self, key: K) -> u32 {
        // SAFETY: `key(i)` is called only with `i < count()` and reads just that slot's key field,
        // which the caller guarantees is readable. No reference to an item or value is formed.
        unsafe {
            let count = self.count();
            (0..count).find(|&i| key < self.key(i)).unwrap_or(count)
        }
    }
    /// Returns the index of the first item of this leaf whose key is not below `key`, or
    /// `count()` if there is none.
    ///
    /// # Safety
    /// This is a live leaf whose keys in `0..count()` are readable. Its values may be mutably
    /// borrowed: only keys are read.
    #[inline]
    pub unsafe fn lower_bound(self, key: K) -> u32 {
        // SAFETY: `key(i)` is called only with `i < count()` and reads just that slot's key field,
        // which the caller guarantees is readable. No reference to an item or value is formed.
        unsafe {
            btree_check!(VALIDATE, self.is_leaf());
            let count = self.count();
            (0..count).find(|&i| !(self.key(i) < key)).unwrap_or(count)
        }
    }
    /// The child of this intermediate node whose subtree covers `key`: the upper bound minus one.
    /// Slot 0 holds the subtree's lower bound (`Key::MIN` on the leftmost path), which every key
    /// that reaches this node is at least, so it is never compared. The result is a valid child
    /// index whatever `Ord` does, and a key below a wrong `Key::MIN` descends into child 0.
    ///
    /// # Safety
    /// This is a live intermediate node with at least two children (`count() >= 2`, which every
    /// valid intermediate node has, and which is checked only with `VALIDATE`) whose keys in
    /// `0..count()` are readable.
    #[inline(always)]
    pub unsafe fn child_index(self, key: K) -> u32 {
        // SAFETY: `key(i)` is called only with `1 <= i < count()` and reads just that slot's key
        // field, which the caller guarantees is readable. No reference to an item or value is
        // formed.
        unsafe {
            let count = self.count();
            btree_check!(VALIDATE, !self.is_leaf() && count >= 2);
            // SAFETY: The caller guarantees `count >= 2`. Telling the optimizer lets the loop below
            // start without a `count >= 2` test at every level of a search.
            core::hint::assert_unchecked(count >= 2);
            // The first slot whose key is above `key` is one past the covering child; with none,
            // it is the last child. The loop starts at 1 and `i` never decreases, so `i - 1` cannot
            // underflow. With `count >= 2` known, the first iteration needs no `count >= 2` test,
            // which an iterator over `1..count` would repeat at every level.
            let mut i = 1;
            while i < count && !(key < self.key(i)) {
                i += 1;
            }
            i - 1
        }
    }
    /// Inserts an item at the specified index, which must either be a valid_index, or at the end
    /// of the valid indexes and shifts the rest of the items up and updates the count.
    ///
    /// # Safety
    /// Node is exclusively accessible; `index <= count()` and the node is not full (checked only
    /// with `VALIDATE`); `item` has the appropriate active union field.
    #[inline]
    pub unsafe fn insert(self, index: u32, item: Item<K, V>) {
        // SAFETY: The caller guarantees exclusive access, `index <= count()`, spare capacity
        // (checked by `expand_at` when `VALIDATE` is set), and a matching union variant in `item`;
        // the ordering check reads only keys, and the opened slot is initialized before return.
        unsafe {
            // Catches most accidental duplicate or misordered insertions (not all: the neighbour
            // could live in an adjacent full node).
            debug_assert!({
                let count = self.count();
                index <= count
                    && (index == 0 || self.key(index - 1) < item.key)
                    && (index == count || item.key < self.key(index))
            });
            self.expand_at(index, 1);
            self.items_ptr().add(index as usize).write(item);
        }
    }
    /// Erase the range items, shifting down the remainder and updating the count.
    ///
    /// # Safety
    /// The node is live and exclusively accessible. `amount` is nonzero and `index + amount` is at
    /// most `count()` (checked only with `VALIDATE`). The removed slots have already had their
    /// ownership transferred out or their values destroyed.
    #[inline]
    pub unsafe fn erase(self, index: u32, amount: u32) {
        // SAFETY: The caller guarantees exclusive access and a nonzero in-bounds range whose items
        // have already been destroyed or moved out. `move_down` shifts the suffix
        // `index + amount..count` down to `index`: `index < index + amount` as `amount > 0`, the
        // source ends at `count()`, so it is initialized and in bounds, and the slots it overwrites
        // are the erased ones. Reducing the count then leaves `0..count - amount` initialized.
        unsafe {
            let count = self.count();
            btree_check!(VALIDATE, amount > 0 && index <= count && amount <= count - index);
            self.move_down(index, index + amount, count - index - amount);
            self.set_count(count - amount);
        }
    }
    /// Pushes a single item onto the end of the node.
    ///
    /// # Safety
    /// The node is live, exclusively accessible, and not full (checked only with `VALIDATE`), and
    /// `item` has the appropriate active union field.
    #[inline]
    pub unsafe fn push(self, item: Item<K, V>) {
        // SAFETY: The caller guarantees exclusive access, spare capacity (`count < max_count()`),
        // and a matching union variant in `item`; the trailing slot is initialized before the count
        // is incremented.
        unsafe {
            let count = self.count();
            btree_check!(VALIDATE, count < self.max_count());
            debug_assert!(count == 0 || self.key(count - 1) < item.key);
            self.items_ptr().add(count as usize).write(item);
            self.set_count(count + 1);
        }
    }
    /// Moves all the items from `other` onto the end of `self`.
    ///
    /// # Safety
    /// Nodes are distinct, exclusive and of the same kind; the combined count is at most
    /// `self.max_count()` (checked only with `VALIDATE`); ownership moves from `other`.
    #[inline]
    pub unsafe fn merge_from(self, other: Self) {
        // SAFETY: The caller guarantees distinct exclusive nodes of the same kind whose combined
        // items fit in `self`; bitwise copying moves ownership to `self` and setting `other`'s
        // count to 0 prevents double-drop.
        unsafe {
            let count = self.count();
            let other_count = other.count();
            debug_assert!(count == 0 || other_count == 0 || self.key(count - 1) < other.key(0));
            self.copy(count, other, 0, other_count);
            self.set_count(count + other_count);
            other.set_count(0);
        }
    }
    /// Moves `amount` items from the start of this node onto the end of `left`.
    ///
    /// # Safety
    /// Both nodes are live, distinct, exclusively accessible, and of the same kind. `amount` is at
    /// most `self.count()` and at most the free slots in `left`
    /// (`left.max_count() - left.count()`); both are checked only with `VALIDATE`.
    #[inline]
    pub unsafe fn rotate_left(self, left: Self, amount: u32) {
        // SAFETY: The caller guarantees live, distinct, exclusive nodes of the same kind with
        // `amount <= self.count()` and at least `amount` free slots in `left`; items are copied
        // bitwise to `left` and then erased from `self`.
        unsafe {
            // Moving nothing is a valid request, and insertion makes it: a full node whose left
            // sibling has one free slot gives up a single item, and when that item is the one being
            // inserted there is nothing left to rotate. `erase` requires a nonzero amount.
            if amount == 0 {
                return;
            }
            let count = left.count();
            left.copy(count, self, 0, amount);
            left.set_count(count + amount);
            self.erase(0, amount);
        }
    }
    /// Moves as many items as possible from the start of this node onto the end of `left`.
    ///
    /// # Safety
    /// Both nodes are live, distinct, exclusively accessible, and of the same kind.
    #[inline]
    pub unsafe fn rotate_left_max(self, left: Self) {
        // SAFETY: The caller guarantees live, distinct, exclusive nodes of the same kind;
        // `available.min(self.count())` is within `self`'s items and `left`'s free slots by
        // construction. A full `left` is rejected only with `VALIDATE`; otherwise nothing moves.
        unsafe {
            let available = left.max_count() - left.count();
            btree_check!(VALIDATE, available > 0);
            self.rotate_left(left, available.min(self.count()));
        }
    }
    /// Moves `amount` items from the end of this node into the start of `right`.
    ///
    /// # Safety
    /// Both nodes are live, distinct, exclusively accessible, and of the same kind. `amount` is at
    /// most `self.count()` and at most the free slots in `right`
    /// (`right.max_count() - right.count()`); both are checked only with `VALIDATE`.
    #[inline]
    pub unsafe fn rotate_right(self, right: Self, amount: u32) {
        // SAFETY: The caller guarantees live, distinct, exclusive nodes of the same kind,
        // `amount <= self.count()`, and at least `amount` free slots in `right`; the suffix is
        // copied into the opened prefix before `self`'s count is reduced.
        unsafe {
            // Checked before `expand_at` grows `right` over an uninitialized hole.
            btree_check!(VALIDATE, self != right);
            btree_check!(VALIDATE, amount <= self.count());
            let count = self.count();
            right.expand_at(0, amount);
            right.copy(0, self, count - amount, amount);
            self.set_count(count - amount);
        }
    }
    /// As `rotate_right`, for an empty `right`: the suffix is copied straight in, with no shift of
    /// `right`'s existing items (there are none), so no zero-length move is emitted.
    ///
    /// # Safety
    /// As for `rotate_right`, and `right.count() == 0`.
    #[inline]
    pub unsafe fn move_suffix_to_empty(self, right: Self, amount: u32) {
        // SAFETY: The caller guarantees live, distinct, exclusive nodes of the same kind,
        // `amount <= self.count()`, `right` empty with at least `amount` slots; the suffix is
        // copied into `right` before either count is set.
        unsafe {
            btree_check!(VALIDATE, self != right);
            btree_check!(VALIDATE, amount <= self.count() && right.count() == 0);
            let count = self.count();
            right.copy(0, self, count - amount, amount);
            right.set_count(amount);
            self.set_count(count - amount);
        }
    }
    /// Mask selecting the size class stored in the `prev` link.
    const SIZE_CLASS_MASK: usize = (1 << Self::SIZE_CLASS_BITS) - 1;
    /// Mask selecting the `is_leaf` flag stored in the `prev` link.
    const IS_LEAF_MASK: usize = 1 << Self::IS_LEAF_BIT;

    /// The size class of this node: 0 for `SMALLEST_ONE_ITEM_NODE`.
    ///
    /// # Safety
    /// The header is live and its prev field is readable.
    #[inline]
    unsafe fn size_class(self) -> usize {
        // SAFETY: The caller guarantees the header is live and its `prev` field is readable; only
        // the initialized `prev` field is read.
        unsafe {
            let prev = &raw const (*self.ptr.as_ptr()).prev;
            (*prev).data() & Self::SIZE_CLASS_MASK
        }
    }
    /// # Safety
    /// The allocation is live. The pointer is derived from the allocation, never a header borrow.
    #[inline]
    unsafe fn items_ptr(self) -> *mut Item<K, V> {
        // SAFETY: The caller guarantees the allocation is live; `HEADER_SIZE` lies within the block
        // (validated by `check_layout`) and is aligned to `Item<K, V>`.
        unsafe { self.ptr.as_ptr().byte_add(Self::HEADER_SIZE).cast() }
    }
    /// Creates `amount` uninitialized slots at `index` by shifting up the existing items. Also
    /// updates the count. Caller is responsible for filling in the slots.
    ///
    /// # Safety
    /// Node is exclusive, `index <= count()` and `amount` slots are free. The caller fills the
    /// newly created hole before any items are borrowed.
    #[inline]
    unsafe fn expand_at(self, index: u32, amount: u32) {
        // SAFETY: The caller guarantees exclusive access, `index <= count()`, and `amount` free
        // slots within the block; `ptr::copy` supports overlapping source and destination ranges.
        unsafe {
            let count = self.count();
            btree_check!(VALIDATE, index <= count && amount <= self.max_count() - count);
            // An empty range (an append at the count) is not copied.
            if index < count {
                ptr::copy(
                    self.items_ptr().add(index as usize),
                    self.items_ptr().add((index + amount) as usize),
                    (count - index) as usize,
                );
            }
            self.set_count(count + amount);
        }
    }
    /// Shift a range of slots down. This does not update the count and will overwrite target slots
    /// and leave src slots as duplicated. Caller is responsible for updating the src slots with new
    /// items.
    ///
    /// # Safety
    /// Node is exclusive, `dst < src`, the source range `src..src + amount` is initialized and
    /// `src + amount <= count()` (so `dst..dst + amount` is within the initialized items too), and
    /// ownership of overwritten slots has been transferred out.
    #[inline]
    unsafe fn move_down(self, dst: u32, src: u32, amount: u32) {
        // SAFETY: The caller guarantees exclusive access, `dst < src`, an initialized source range
        // within `count()`, and that overwritten slots have already had ownership moved out;
        // `ptr::copy` supports overlap.
        unsafe {
            btree_check!(
                VALIDATE,
                dst < src && src <= self.count() && amount <= self.count() - src
            );
            // An empty range (erasing a suffix) is not copied.
            if amount > 0 {
                ptr::copy(
                    self.items_ptr().add(src as usize),
                    self.items_ptr().add(dst as usize),
                    amount as usize,
                );
            }
        }
    }
    /// # Safety
    /// Distinct exclusive nodes; the source range is initialized and the destination range fits.
    /// Caller updates counts so there is only one owner of each item.
    #[inline]
    unsafe fn copy(self, dst: u32, src: Self, start: u32, amount: u32) {
        // SAFETY: The caller guarantees distinct exclusive allocations (`self != src`), an
        // initialized source range within `src.count()`, and a destination range within
        // `self.max_count()`.
        unsafe {
            btree_check!(VALIDATE, self != src);
            btree_check!(VALIDATE, dst <= self.max_count() && amount <= self.max_count() - dst);
            btree_check!(VALIDATE, start <= src.count() && amount <= src.count() - start);
            ptr::copy_nonoverlapping(
                src.items_ptr().add(start as usize),
                self.items_ptr().add(dst as usize),
                amount as usize,
            );
        }
    }
    /// # Safety
    /// Fresh destination, distinct exclusive source, with capacity for its items plus one, and
    /// `index <= src.count()`.
    #[inline]
    unsafe fn copy_insert(self, index: u32, item: Item<K, V>, src: Self) {
        // SAFETY: The caller guarantees `self` is a distinct fresh allocation with capacity for
        // `src.count() + 1` items and `index <= src.count()`; the prefix and suffix copy without
        // overlap and the hole at `index` is initialized with `item`.
        unsafe {
            btree_check!(VALIDATE, index <= src.count() && src.count() < self.max_count());
            self.copy(0, src, 0, index);
            self.items_ptr().add(index as usize).write(item);
            self.copy(index + 1, src, index, src.count() - index);
        }
    }
}

impl<K: Key, V, S: Copy + Default, const N: usize, const C: bool, const PB: usize, const NB: usize>
    Position<NodeRef<K, V, S, N, C, PB, NB>>
{
    /// Ensures that the position is pointing to a valid item or the end sentinel. If the current
    /// index is past the last item in the current node, it advances the position to the start of
    /// the next node in the linked list. If no more nodes exist, it sets the index to the end
    /// sentinel. A position without a node is left unchanged.
    ///
    /// # Safety
    /// The position's node, if any, is live and its `next` link/count field is readable (not
    /// concurrently mutated; `aug_state` is not read).
    #[inline]
    pub unsafe fn wrap_to_next(&mut self) {
        // SAFETY: `wrap_in` reads only `node`'s `next` link/count field, which the caller
        // guarantees is live and not concurrently mutated.
        unsafe {
            if let Some(node) = self.node {
                self.wrap_in(node);
            }
        }
    }
    /// Returns whether this position is at either sentinel: the past-end sentinel (`MAX_VALUES`)
    /// or the before-begin sentinel (`u32::MAX`).
    ///
    /// # Safety-usable invariant
    /// Returns `true` iff `self.index >= NodeRef::<K, V, S, N, C, PB, NB>::MAX_VALUES` (covering
    /// both `MAX_VALUES` and `u32::MAX`), and returns `false` only when
    /// `self.index < NodeRef::<K, V, S, N, C, PB, NB>::MAX_VALUES`.
    #[inline]
    pub fn end_sentinel(self) -> bool {
        self.index >= NodeRef::<K, V, S, N, C, PB, NB>::MAX_VALUES
    }
    /// # Safety
    /// As for `wrap_to_next`: the position's node, if any, is live and its `next` link/count field
    /// is readable (not concurrently mutated; `aug_state` is not read).
    ///
    /// # Safety-usable invariant
    /// Leaves `self.node == None` unchanged. Otherwise, with
    /// `next_idx = self.index.wrapping_add(1)`: if `next_idx < node.count()`, sets
    /// `self.index = next_idx` on `node`; otherwise advances to
    /// `Position { node: Some(next), index: 0 }` when `node.next()` is `Some(next)`, or sets
    /// `self.index = NodeRef::<K, V, S, N, C, PB, NB>::MAX_VALUES` on `node` when `node.next()` is
    /// `None`.
    #[inline]
    pub unsafe fn move_next(&mut self) {
        // SAFETY: `node` is `self.node` and the caller guarantees it is live with a readable
        // `next` link/count field, which `move_next_in` requires.
        unsafe {
            if let Some(node) = self.node {
                self.move_next_in(node);
            }
        }
    }
    /// `move_next` for a position whose node is known to be `node`, as when iterating, so that
    /// the `None` test is not repeated per item.
    ///
    /// # Safety
    /// As for `move_next`, and `self.node == Some(node)`.
    #[inline]
    pub unsafe fn move_next_in(&mut self, node: NodeRef<K, V, S, N, C, PB, NB>) {
        // SAFETY: `node` is this position's node and the caller guarantees it is live with a
        // readable `next` link/count field, which `wrap_in` requires.
        unsafe {
            // If this was the before-begin sentinel (`u32::MAX`), adding 1 wraps around to 0,
            // landing on the first item of the leftmost leaf.
            self.index = self.index.wrapping_add(1);
            self.wrap_in(node);
        }
    }
    /// # Safety
    /// The position's node, if any, is live with readable `prev` and `next` link/count fields (not
    /// concurrently mutated; `aug_state` is not read), and any node its `prev` link points to is
    /// live with a readable `next` link/count field as well.
    ///
    /// # Safety-usable invariant
    /// Leaves `self.node == None` and `self.index == u32::MAX` unchanged. Otherwise, for
    /// `self.index == 0`, moves to `Some(prev)` at `prev.count().wrapping_sub(1)` when
    /// `node.prev()` is `Some(prev)` or sets `self.index = u32::MAX` on `node` when `node.prev()`
    /// is `None`; for `1 <= self.index < MAX_VALUES`, decrements `self.index` by 1 on `node`; and
    /// for `MAX_VALUES <= self.index < u32::MAX`, sets `self.index = node.count().wrapping_sub(1)`
    /// on `node`.
    #[inline]
    pub unsafe fn move_prev(&mut self) {
        // SAFETY: The caller guarantees `node` has live, readable `prev` and `next` link/count
        // fields and any `node.prev()` has a live, readable `next` link/count field; only those
        // fields are read (`aug_state` is not read).
        unsafe {
            if let Some(node) = self.node {
                // The common case, an item after the first of its leaf, takes one compare.
                if self.index.wrapping_sub(1) >= NodeRef::<K, V, S, N, C, PB, NB>::MAX_VALUES - 1 {
                    core::hint::cold_path();
                    if self.index == 0 {
                        if let Some(prev) = node.prev() {
                            self.node = Some(prev);
                            self.index = prev.count();
                        }
                        // If no prev we intentionally allow the index decrement and wrap around to
                        // u32::MAX to indicate the reverse end position.
                    } else if self.index == u32::MAX {
                        // Already before the first item: stay there instead of wrapping further,
                        // so that a following move_next lands on the first item again.
                        return;
                    } else {
                        self.index = node.count();
                    }
                }
                self.index = self.index.wrapping_sub(1);
            }
        }
    }
    /// `move_prev` for a position whose node is known to be `node` and that has an item before
    /// it, as when iterating backwards over a nonempty range, so that the `None` test and the
    /// reload of the node are not repeated per item. Returns the node holding the item moved to.
    ///
    /// # Safety
    /// - `self.node == Some(node)` and `node` is live with a readable header.
    /// - `self.index` is an item index of `node` or `MAX_VALUES`, not the before-begin sentinel
    ///   `u32::MAX`.
    /// - There is an item before the position: `0 < self.index && self.index < node.count()`,
    ///   `self.index == MAX_VALUES && node.count() > 0`, or `self.index == 0` and `node.prev()`
    ///   is `Some(prev)` where `prev` is live with a readable header and at least one item.
    #[inline]
    pub unsafe fn move_prev_in(
        &mut self,
        mut node: NodeRef<K, V, S, N, C, PB, NB>,
    ) -> NodeRef<K, V, S, N, C, PB, NB> {
        // SAFETY: Only the `prev` link and `count` of `node` and of its predecessor are read; the
        // caller guarantees both are live and readable, and that the predecessor exists when the
        // index is 0, so `unwrap_unchecked` is sound.
        unsafe {
            if self.index.wrapping_sub(1) >= NodeRef::<K, V, S, N, C, PB, NB>::MAX_VALUES - 1 {
                core::hint::cold_path();
                if self.index == 0 {
                    let prev = node.prev();
                    btree_check!(C, prev.is_some());
                    node = prev.unwrap_unchecked();
                    self.node = Some(node);
                }
                // From index 0 this is the last item of the previous leaf; from `MAX_VALUES`, the
                // last item of `node`.
                self.index = node.count();
                btree_check!(C, self.index > 0);
            }
            self.index = self.index.wrapping_sub(1);
            node
        }
    }
    /// `wrap_to_next` for a position whose node is known to be `node`.
    ///
    /// # Safety
    /// `node` is live with a readable `next` link/count field (not concurrently mutated;
    /// `aug_state` is not read), and `self.node == Some(node)`.
    #[inline]
    pub unsafe fn wrap_in(&mut self, node: NodeRef<K, V, S, N, C, PB, NB>) {
        // SAFETY: Only `node`'s `next` link/count field is read (via `valid_index` and `next`),
        // which the caller guarantees is live and not concurrently mutated.
        unsafe {
            if !node.valid_index(self.index) {
                core::hint::cold_path();
                *self = Self::advance_leaf_from(node);
            }
        }
    }

    /// Slow path of `wrap_in` when advancing past the last item of `node`.
    ///
    /// # Safety
    ///
    /// `node` is live and its `next` link field is readable (not concurrently mutated).
    #[cold]
    #[cfg_attr(debug_assertions, inline(never))]
    unsafe fn advance_leaf_from(node: NodeRef<K, V, S, N, C, PB, NB>) -> Self {
        // SAFETY: The caller guarantees `node`'s header and `next` link field are live and
        // readable, which `NodeRef::next` requires.
        unsafe {
            if let Some(next) = node.next() {
                Self { node: Some(next), index: 0 }
            } else {
                Self { node: Some(node), index: NodeRef::<K, V, S, N, C, PB, NB>::MAX_VALUES }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::alloc::{self, Layout};
    use std::rc::Rc;
    use std::vec::Vec;

    struct Block {
        ptr: NonNull<u8>,
        layout: Layout,
    }

    impl Block {
        fn new(size: usize) -> Self {
            let layout = Layout::from_size_align(size, size).unwrap();
            // SAFETY: `layout` has non-zero power-of-two size and alignment.
            let ptr = NonNull::new(unsafe { alloc::alloc(layout) }).unwrap();
            Self { ptr, layout }
        }
    }

    impl Drop for Block {
        fn drop(&mut self) {
            // SAFETY: `self.ptr` was allocated with `alloc::alloc(self.layout)`.
            unsafe { alloc::dealloc(self.ptr.as_ptr(), self.layout) };
        }
    }

    type TestNode = NodeRef<u64, u64, (), 256, true, 4, 4>;
    type AugTestNode<S> = NodeRef<u64, u64, S, 256, true, 3, 4>;

    /// # Safety
    /// `block` must be an exclusively owned `size`-byte, `size`-aligned allocation with capacity
    /// for `keys.len()` items.
    unsafe fn leaf(block: &Block, size: usize, keys: &[u64]) -> TestNode {
        // SAFETY: Caller provides a `size`-aligned block and keys that fit in ascending order.
        unsafe {
            let node = TestNode::init(block.ptr, size, true, []);
            for &key in keys {
                node.push(Item::new(key, key * 10));
            }
            node
        }
    }

    /// # Safety
    /// `node` must be live and valid for reading its items (see `NodeRef::items`).
    unsafe fn keys(node: TestNode) -> Vec<u64> {
        // SAFETY: The caller guarantees `node` is live and valid for reading its items.
        unsafe { node.items().iter().map(|item| item.key).collect() }
    }

    #[test]
    fn layout_constants() {
        assert_eq!(TestNode::HEADER_SIZE, 16);
        assert_eq!(TestNode::SMALLEST_ONE_ITEM_NODE, 32);
        assert_eq!(TestNode::SMALLEST_TWO_ITEM_NODE, 64);
        assert_eq!(TestNode::NUM_SIZE_CLASSES, 4);
        assert_eq!(TestNode::SIZE_CLASS_BITS, 2);
        assert_eq!(TestNode::IS_LEAF_BIT, 2);
        assert_eq!(TestNode::MIN_PREV_DATA_BITS, 3);
        assert_eq!(TestNode::MAX_VALUES, 15);
        assert_eq!(TestNode::MIN_NEXT_DATA_BITS, 4);
        assert_eq!(TestNode::TARGET_MIN_VALUES, 7);
        assert_eq!(TestNode::max_count_from_size(32), 1);
        assert_eq!(TestNode::max_count_from_size(64), 3);
        assert_eq!(TestNode::max_count_from_size(128), 7);
        assert_eq!(TestNode::max_count_from_size(256), 15);
        assert_eq!(TestNode::size_bytes_to_class(32), 0);
        assert_eq!(TestNode::size_bytes_to_class(64), 1);
        assert_eq!(TestNode::size_bytes_to_class(128), 2);
        assert_eq!(TestNode::size_bytes_to_class(256), 3);
        const {
            NodeRef::<u64, u64, (), 256, true, 5, 5>::check_layout();
        }

        assert_eq!(AugTestNode::<[u64; 2]>::HEADER_SIZE, 32);
        assert_eq!(AugTestNode::<[u64; 2]>::MAX_VALUES, 14);

        #[repr(align(32))]
        #[derive(Clone, Copy, Default)]
        struct AlignedState([u64; 4]);
        let s = AlignedState::default();
        assert_eq!(s.0, [0; 4]);
        type AlignedNode = NodeRef<u64, u128, AlignedState, 512, true, 3, 4>;
        assert_eq!(AlignedNode::HEADER_SIZE % align_of::<Item<u64, u128>>(), 0);
        const {
            AlignedNode::check_layout();
        }
    }

    #[test]
    fn init_empty_node() {
        for size in [32, 64, 128, 256] {
            for is_leaf in [true, false] {
                let block = Block::new(size);
                // SAFETY: `block` is exclusively owned, `size`-byte aligned, and `size` is valid.
                unsafe {
                    let node = TestNode::init(block.ptr, size, is_leaf, []);
                    assert_eq!(node.count(), 0);
                    assert_eq!(node.size_bytes(), size);
                    assert_eq!(node.is_leaf(), is_leaf);
                    assert_eq!(node.max_count(), TestNode::max_count_from_size(size));
                    assert!(node.is_empty());
                    assert!(!node.is_full());
                    assert!(node.prev().is_none());
                    assert!(node.next().is_none());
                    assert_eq!(node.as_non_null(), block.ptr.cast());
                }
            }
        }
    }

    #[test]
    fn init_with_items() {
        let block32 = Block::new(32);
        let block64 = Block::new(64);
        let child_a = Block::new(32);
        let child_b = Block::new(32);
        // SAFETY: All blocks are sized and aligned properly; items match node kinds.
        unsafe {
            let leaf_node = TestNode::init(block32.ptr, 32, true, [Item::new(5, 50)]);
            assert_eq!(leaf_node.count(), 1);
            assert!(leaf_node.is_full());
            assert_eq!(leaf_node.key(0), 5);
            assert_eq!(*leaf_node.value_mut(0), 50);

            let a = TestNode::init(child_a.ptr, 32, true, []);
            let b = TestNode::init(child_b.ptr, 32, true, []);
            let branch = TestNode::init(
                block64.ptr,
                64,
                false,
                [Item::branch(0, a.as_non_null()), Item::branch(9, b.as_non_null())],
            );
            assert_eq!(branch.count(), 2);
            assert!(branch.child(0) == a);
            assert!(branch.child(1) == b);
            assert_eq!(branch.key(1), 9);
        }
    }

    #[test]
    fn links_and_metadata_are_independent() {
        let block_a = Block::new(32);
        let block_b = Block::new(64);
        let block_c = Block::new(128);
        for is_leaf in [true, false] {
            // SAFETY: Blocks match sizes and alignment.
            unsafe {
                let a = TestNode::init(block_a.ptr, 32, is_leaf, []);
                let b = TestNode::init(block_b.ptr, 64, is_leaf, []);
                let c = TestNode::init(block_c.ptr, 128, is_leaf, []);

                b.set_count(2);
                b.set_prev(Some(a));
                b.set_next(Some(c));
                assert!(b.prev() == Some(a));
                assert!(b.next() == Some(c));
                assert_eq!(b.size_bytes(), 64);
                assert_eq!(b.is_leaf(), is_leaf);
                assert_eq!(b.count(), 2);

                b.set_count(3);
                assert!(b.prev() == Some(a));
                assert!(b.next() == Some(c));
                assert_eq!(b.size_bytes(), 64);
                assert_eq!(b.is_leaf(), is_leaf);
                assert_eq!(b.count(), 3);

                b.set_prev(None);
                b.set_next(None);
                assert!(b.prev().is_none());
                assert!(b.next().is_none());
                assert_eq!(b.size_bytes(), 64);
                assert_eq!(b.is_leaf(), is_leaf);
                assert_eq!(b.count(), 3);
            }
        }
    }

    #[test]
    fn aug_state_round_trips() {
        let prev_block = Block::new(64);
        let block = Block::new(64);
        let next_block = Block::new(64);
        // SAFETY: Exclusive blocks with valid items and links (`SMALLEST_ONE_ITEM_NODE == 64`).
        unsafe {
            let prev = AugTestNode::<[u64; 2]>::init(prev_block.ptr, 64, true, []);
            let next = AugTestNode::<[u64; 2]>::init(next_block.ptr, 64, true, []);
            let node = AugTestNode::<[u64; 2]>::init(
                block.ptr,
                64,
                true,
                [Item::new(10, 100), Item::new(20, 200)],
            );
            node.set_prev(Some(prev));
            node.set_next(Some(next));

            assert_eq!(*node.aug_state(), [0, 0]);
            *node.aug_state_mut() = [11, 22];
            assert_eq!(*node.aug_state(), [11, 22]);
            assert!(node.prev() == Some(prev));
            assert!(node.next() == Some(next));
            assert_eq!(node.count(), 2);
            assert_eq!(node.key(0), 10);
            assert_eq!(node.key(1), 20);
        }
    }

    #[test]
    fn push_insert_erase() {
        let block = Block::new(128);
        // SAFETY: 128-byte block holds 7 items.
        unsafe {
            let node = TestNode::init(block.ptr, 128, true, []);
            node.push(Item::new(20, 200));
            node.push(Item::new(40, 400));
            assert_eq!(keys(node), [20, 40]);
            assert_eq!(node.count(), 2);
            assert!(node.valid_index(0) && node.valid_index(1) && !node.valid_index(2));
            assert!(!node.is_full());

            // Insert at front, middle, and end.
            node.insert(0, Item::new(10, 100));
            node.insert(2, Item::new(30, 300));
            node.insert(4, Item::new(50, 500));
            assert_eq!(keys(node), [10, 20, 30, 40, 50]);
            assert_eq!(node.count(), 5);

            node.push(Item::new(60, 600));
            node.push(Item::new(70, 700));
            assert!(node.is_full());

            // Erase front (1 item), middle (2 items), and tail (2 items).
            node.erase(0, 1);
            assert_eq!(keys(node), [20, 30, 40, 50, 60, 70]);
            assert!(!node.is_full());

            node.erase(1, 2);
            assert_eq!(keys(node), [20, 50, 60, 70]);

            node.erase(2, 2);
            assert_eq!(keys(node), [20, 50]);
            assert_eq!(node.count(), 2);
            assert!(node.valid_index(1) && !node.valid_index(2));
        }
    }

    #[test]
    fn value_access_and_ownership() {
        type RcNode = NodeRef<u64, Rc<()>, (), 256, true, 4, 4>;
        let block = Block::new(64);
        let a = Rc::new(());
        let b = Rc::new(());
        let c = Rc::new(());
        // SAFETY: 64-byte node holds 3 `Item<u64, Rc<()>>` entries.
        unsafe {
            let node = RcNode::init(
                block.ptr,
                64,
                true,
                [
                    Item::new(10, Rc::clone(&a)),
                    Item::new(20, Rc::clone(&b)),
                    Item::new(30, Rc::clone(&c)),
                ],
            );
            assert_eq!(Rc::strong_count(&a), 2);
            assert_eq!(Rc::strong_count(&b), 2);
            assert_eq!(Rc::strong_count(&c), 2);

            let slot_b = node.value_mut(1);
            assert_eq!(Rc::strong_count(slot_b), 2);
            node.update_key(1, 25);
            assert_eq!(node.key(1), 25);

            let out_b = node.take_value(1);
            node.erase(1, 1);
            assert_eq!(Rc::strong_count(&b), 2);
            drop(out_b);
            assert_eq!(Rc::strong_count(&b), 1);

            let out_a = node.take_value(0);
            node.erase(0, 1);
            let out_c = node.take_value(0);
            node.erase(0, 1);
            drop((out_a, out_c));
            assert_eq!(Rc::strong_count(&a), 1);
            assert_eq!(Rc::strong_count(&c), 1);
        }
    }

    #[test]
    fn upper_bound_and_child_index() {
        let leaf_block = Block::new(64);
        let branch_block = Block::new(64);
        // SAFETY: 64-byte blocks hold 3 items.
        unsafe {
            let leaf_node = leaf(&leaf_block, 64, &[10, 20, 30]);
            assert_eq!(leaf_node.upper_bound(5), 0);
            assert_eq!(leaf_node.upper_bound(10), 1);
            assert_eq!(leaf_node.upper_bound(15), 1);
            assert_eq!(leaf_node.upper_bound(30), 3);
            assert_eq!(leaf_node.upper_bound(35), 3);

            let branch = TestNode::init(
                branch_block.ptr,
                64,
                false,
                [
                    Item::branch(10, NonNull::dangling()),
                    Item::branch(20, NonNull::dangling()),
                    Item::branch(30, NonNull::dangling()),
                ],
            );
            assert_eq!(branch.child_index(5), 0);
            assert_eq!(branch.child_index(10), 0);
            assert_eq!(branch.child_index(19), 0);
            assert_eq!(branch.child_index(20), 1);
            assert_eq!(branch.child_index(29), 1);
            assert_eq!(branch.child_index(30), 2);
            assert_eq!(branch.child_index(1000), 2);
        }
    }

    #[test]
    fn init_copy_insert_moves_items() {
        let prev_block = Block::new(32);
        let next_block = Block::new(32);
        for (insert_idx, insert_key, expected) in
            [(0, 5, [5, 10, 20, 30]), (1, 15, [10, 15, 20, 30]), (3, 35, [10, 20, 30, 35])]
        {
            let src_block = Block::new(64);
            let dst_block = Block::new(128);
            // SAFETY: Source is full 64-byte leaf with links; destination is 128-byte block.
            unsafe {
                let prev = TestNode::init(prev_block.ptr, 32, true, []);
                let next = TestNode::init(next_block.ptr, 32, true, []);
                let src = leaf(&src_block, 64, &[10, 20, 30]);
                src.set_prev(Some(prev));
                src.set_next(Some(next));

                let dst = TestNode::init_copy_insert(
                    dst_block.ptr,
                    128,
                    src,
                    Item::new(insert_key, insert_key * 10),
                    insert_idx,
                );
                assert!(dst.is_leaf());
                assert!(dst.prev() == Some(prev));
                assert!(dst.next() == Some(next));
                assert_eq!(dst.count(), 4);
                assert_eq!(keys(dst), expected);
            }
        }
    }

    #[test]
    fn merge_from_appends() {
        let left_block = Block::new(128);
        let right_block = Block::new(64);
        // SAFETY: Left (128B, cap 7) holds 5 items after merging 2 from right.
        unsafe {
            let left = leaf(&left_block, 128, &[1, 2, 3]);
            let right = leaf(&right_block, 64, &[4, 5]);
            left.merge_from(right);
            assert_eq!(keys(left), [1, 2, 3, 4, 5]);
            assert_eq!(right.count(), 0);
        }
    }

    #[test]
    fn rotate_left_and_right() {
        let left_block = Block::new(128);
        let right_block = Block::new(128);
        // SAFETY: Both 128-byte blocks have capacity 7.
        unsafe {
            let left = leaf(&left_block, 128, &[1, 2]);
            let right = leaf(&right_block, 128, &[3, 4, 5, 6, 7]);
            right.rotate_left(left, 2);
            assert_eq!(keys(left), [1, 2, 3, 4]);
            assert_eq!(keys(right), [5, 6, 7]);

            right.rotate_left(left, 0);
            assert_eq!(keys(left), [1, 2, 3, 4]);
            assert_eq!(keys(right), [5, 6, 7]);

            right.rotate_left_max(left);
            assert_eq!(keys(left), [1, 2, 3, 4, 5, 6, 7]);
            assert_eq!(keys(right), []);

            left.rotate_right(right, 2);
            assert_eq!(keys(left), [1, 2, 3, 4, 5]);
            assert_eq!(keys(right), [6, 7]);

            left.rotate_right(right, 0);
            assert_eq!(keys(left), [1, 2, 3, 4, 5]);
            assert_eq!(keys(right), [6, 7]);
        }
    }

    #[test]
    fn position_moves_across_leaves() {
        let block_a = Block::new(64);
        let block_b = Block::new(32);
        let block_c = Block::new(64);
        // SAFETY: Three linked leaves with live links.
        unsafe {
            let a = leaf(&block_a, 64, &[1, 2]);
            let b = leaf(&block_b, 32, &[3]);
            let c = leaf(&block_c, 64, &[4, 5]);
            a.set_next(Some(b));
            b.set_prev(Some(a));
            b.set_next(Some(c));
            c.set_prev(Some(b));

            let mut pos = Position { node: Some(a), index: 0 };
            let mut forward = Vec::new();
            while !pos.end_sentinel() {
                forward.push(pos.node.unwrap().key(pos.index));
                pos.move_next();
            }
            assert_eq!(forward, [1, 2, 3, 4, 5]);
            assert!(pos.end_sentinel());
            // Sticky at end sentinel.
            let end_pos = pos;
            pos.move_next();
            assert!(pos == end_pos);

            // Walk backward to before-begin.
            let mut backward = Vec::new();
            pos.move_prev();
            while pos.index != u32::MAX {
                backward.push(pos.node.unwrap().key(pos.index));
                pos.move_prev();
            }
            assert_eq!(backward, [5, 4, 3, 2, 1]);
            assert!(pos.node == Some(a));

            // Sticky at before-begin.
            let before_begin = pos;
            pos.move_prev();
            assert!(pos == before_begin);

            // `move_next` from before-begin returns to `(a, 0)`.
            pos.move_next();
            assert!(pos == Position { node: Some(a), index: 0 });

            let mut wrap_a = Position { node: Some(a), index: 2 };
            wrap_a.wrap_to_next();
            assert!(wrap_a == Position { node: Some(b), index: 0 });

            let mut wrap_c = Position { node: Some(c), index: 2 };
            wrap_c.wrap_to_next();
            assert!(wrap_c.end_sentinel());
            assert!(wrap_c == end_pos);

            let mut empty_pos: Position<TestNode> = Position { node: None, index: 0 };
            empty_pos.wrap_to_next();
            assert!(empty_pos == Position { node: None, index: 0 });
        }
    }

    #[test]
    #[should_panic(expected = "self.valid_index(index)")]
    fn get_out_of_range_panics() {
        let block = Block::new(32);
        // SAFETY: Deliberately violates the index precondition; with VALIDATE set, `btree_check!`
        // panics before the out-of-range slot is touched.
        unsafe {
            let node = TestNode::init(block.ptr, 32, true, [Item::new(1, 10)]);
            let _ = node.get(1);
        }
    }

    #[test]
    #[should_panic(expected = "count < self.max_count()")]
    fn push_to_full_node_panics() {
        let block = Block::new(32);
        // SAFETY: Deliberately violates the capacity precondition on a full 32-byte leaf; with
        // VALIDATE set, `btree_check!` panics before the out-of-range slot is touched.
        unsafe {
            let node = TestNode::init(block.ptr, 32, true, [Item::new(1, 10)]);
            node.push(Item::new(2, 20));
        }
    }

    #[test]
    #[should_panic(expected = "size.is_power_of_two()")]
    fn init_rejects_bad_size() {
        let block = Block::new(64);
        // SAFETY: Deliberately violates the power-of-two size precondition with 48; with VALIDATE
        // set, `btree_check!` panics before the block is touched.
        unsafe {
            let _ = TestNode::init(block.ptr, 48, true, []);
        }
    }

    #[test]
    #[should_panic(expected = "self != right")]
    fn rotate_right_onto_self_panics() {
        let block = Block::new(128);
        // SAFETY: Deliberately violates the distinct-node precondition by rotating onto self; with
        // VALIDATE set, `btree_check!` panics before `expand_at` mutates the node.
        unsafe {
            let node = leaf(&block, 128, &[1, 2]);
            node.rotate_right(node, 1);
        }
    }

    #[test]
    fn key_only_paths_do_not_alias_value_borrows() {
        let block = Block::new(64);
        // SAFETY: 64-byte leaf holds 3 items; key-only reads and `update_key` never form a
        // reference covering the live `&mut u64` value borrow at slot 1.
        unsafe {
            let node = leaf(&block, 64, &[10, 20, 30]);
            let value = node.value_mut(1);
            assert_eq!(node.key(1), 20);
            assert_eq!(node.upper_bound(20), 2);
            node.update_key(0, 5);
            node.update_key(1, 25);
            *value += 1;
            assert_eq!(*value, 201);
            assert_eq!(keys(node), [5, 25, 30]);
        }
    }

    #[test]
    fn header_encoding_invariant_across_data_bits() {
        /// # Safety
        /// `block`, `prev_block`, and `next_block` must be valid, distinct, size-aligned
        /// allocations of 64, 32, and 32 bytes respectively.
        unsafe fn header_words<const PB: usize, const NB: usize>(
            block: &Block,
            prev_block: &Block,
            next_block: &Block,
        ) -> [usize; 2] {
            type N<const P: usize, const Q: usize> = NodeRef<u64, u64, (), 256, true, P, Q>;
            // SAFETY: Caller provides distinct, properly aligned allocations for the three nodes;
            // `set_count(3)` is within the 64-byte node's capacity of 3 items. `Node` is
            // `#[repr(C)]` with `prev` and `next` first, and `fbl::PackedPointer` is
            // `#[repr(transparent)]` over a raw pointer.
            unsafe {
                let prev = N::<PB, NB>::init(prev_block.ptr, 32, true, []);
                let next = N::<PB, NB>::init(next_block.ptr, 32, true, []);
                let node = N::<PB, NB>::init(block.ptr, 64, true, []);
                node.set_prev(Some(prev));
                node.set_next(Some(next));
                node.set_count(3);
                block.ptr.cast::<[*const (); 2]>().read().map(|p| p.addr())
            }
        }

        let block = Block::new(64);
        let prev_block = Block::new(32);
        let next_block = Block::new(32);
        let expected = [prev_block.ptr.addr().get() | 0b101, next_block.ptr.addr().get() | 3];
        // SAFETY: Distinct allocations sized 64, 32, and 32 bytes.
        unsafe {
            assert_eq!(header_words::<3, 4>(&block, &prev_block, &next_block), expected);
            assert_eq!(header_words::<4, 4>(&block, &prev_block, &next_block), expected);
            assert_eq!(header_words::<5, 5>(&block, &prev_block, &next_block), expected);
        }
    }

    #[test]
    fn single_size_class_layout() {
        type OneClassNode = NodeRef<u64, u64, [u64; 30], 512, true, 1, 5>;
        const {
            OneClassNode::check_layout();
        }
        assert_eq!(OneClassNode::NUM_SIZE_CLASSES, 1);
        assert_eq!(OneClassNode::SIZE_CLASS_BITS, 0);
        assert_eq!(OneClassNode::IS_LEAF_BIT, 0);
        assert_eq!(OneClassNode::MIN_PREV_DATA_BITS, 1);

        for is_leaf in [true, false] {
            let block = Block::new(512);
            // SAFETY: `block` is an exclusively owned 512-byte, 512-aligned allocation.
            unsafe {
                let node = OneClassNode::init(block.ptr, 512, is_leaf, []);
                assert_eq!(node.size_bytes(), 512);
                assert_eq!(node.is_leaf(), is_leaf);
                assert_eq!(node.max_count(), 16);
            }
        }
    }

    #[test]
    #[should_panic(expected = "is_multiple_of(size)")]
    fn init_rejects_misaligned_block() {
        let block = Block::new(128);
        // SAFETY: `add(32)` stays within the 128-byte allocation and yields a 32-aligned pointer
        // for a 64-byte node; with VALIDATE set, `btree_check!` panics before the block is
        // touched.
        unsafe {
            let _ = TestNode::init(block.ptr.add(32), 64, true, []);
        }
    }

    #[test]
    #[should_panic(expected = "max_count_from_size(size)")]
    fn init_rejects_too_many_items() {
        let block = Block::new(32);
        // SAFETY: Deliberately passes 2 items for a 32-byte node (max_count == 1); with VALIDATE
        // set, `btree_check!` panics before the block is touched.
        unsafe {
            let _ = TestNode::init(block.ptr, 32, true, [Item::new(1, 10), Item::new(2, 20)]);
        }
    }
}
