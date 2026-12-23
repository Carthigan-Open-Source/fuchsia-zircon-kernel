// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use core::fmt;
use core::mem::{ManuallyDrop, MaybeUninit};
use core::ptr::{self, NonNull};

/// Plain ordered keys. `MIN` must compare less than or equal to every key.
/// Incorrect ordering can produce incorrect results or panics, but never memory unsafety.
pub trait Key: Copy + Ord {
    /// Minimum possible value of the key type, used as the sentinel lower bound on the leftmost
    /// path of intermediate nodes.
    const MIN: Self;
}
macro_rules! integer_keys {
    ($($t:ty),*) => { $(impl Key for $t { const MIN: Self = <$t>::MIN; })* };
}
integer_keys!(u8, u16, u32, u64, u128, usize, i8, i16, i32, i64, i128, isize);

/// Provides power-of-two sized blocks aligned to their size.
///
/// # Safety
/// Implementors must uphold all of the following:
///
/// * Every block returned by `allocate(size)` is exclusively owned, valid for reads and writes of
///   `size` bytes, aligned to `size`, and contained within a single allocated object. Live blocks
///   do not overlap.
/// * A returned block stays valid while the allocator is alive, until passed to `deallocate`,
///   however the allocator is used or moved in the meantime. In particular a block must not lie
///   inside the allocator value itself (the memory `&mut self` covers): storage held inline in
///   `Self` would be invalidated by the next `&mut self` call.
/// * Blocks need not outlive the allocator: dropping the allocator may release outstanding blocks
///   (for example in an arena allocator), so callers must not use a block after its allocator is
///   dropped.
/// * `allocate` is a safe method and must not cause undefined behavior for any `size`; for an
///   invalid `size` it may panic or return `None`.
/// * `deallocate` releases only the supplied block.
pub unsafe trait Allocator {
    /// Largest node size this allocator serves, for a container to check its `NODE_SIZE` against
    /// at compile time (instead of failing on its first allocation).
    const MAX_NODE_SIZE: usize = usize::MAX;
    /// Allocates a block of `size` bytes aligned to `size`, or returns `None` on failure.
    ///
    /// A valid `size` is a nonzero power of two no larger than `isize::MAX` or
    /// `Self::MAX_NODE_SIZE`. Callers may pass any `size`: for an invalid one this may panic or
    /// return `None`. Discarding a returned block leaks it.
    #[must_use]
    fn allocate(&mut self, size: usize) -> Option<NonNull<u8>>;
    /// Deallocates a block previously returned by `allocate(size)`.
    ///
    /// # Safety
    ///
    /// * `ptr` must be a live block returned by `allocate(size)` on this allocator with the same
    ///   `size`.
    /// * The caller must exclusively own the block (no live references into it and no concurrent
    ///   accesses during the call).
    /// * The block must not be used after the call, including being deallocated again.
    unsafe fn deallocate(&mut self, size: usize, ptr: NonNull<u8>);
}

/// Forwards allocation to an underlying allocator `A`.
///
/// A block's identity and lifetime are those of the underlying `A`, so it outlives this mutable
/// reference and may be deallocated through `A` or another mutable reference to it.
// SAFETY: All operations forward to the exclusively borrowed allocator unchanged, preserving
// ownership, alignment, lifetime, and non-overlap guarantees.
unsafe impl<A: Allocator + ?Sized> Allocator for &mut A {
    const MAX_NODE_SIZE: usize = A::MAX_NODE_SIZE;
    fn allocate(&mut self, size: usize) -> Option<NonNull<u8>> {
        (**self).allocate(size)
    }
    /// # Safety
    /// As for `Allocator::deallocate`, on the underlying `A`.
    unsafe fn deallocate(&mut self, size: usize, ptr: NonNull<u8>) {
        // SAFETY: The caller upholds `Allocator::deallocate`'s contract on the underlying `A`:
        // `ptr` is a live, exclusively owned block returned by `(**self).allocate(size)` that will
        // not be used or deallocated again.
        unsafe { (**self).deallocate(size, ptr) }
    }
}

/// An observer allows augmenting the BTree with custom state that is maintained at each node.
/// Computes and combines augmented state. This is a safe trait, so memory safety never depends on
/// its callbacks: one that unwinds out of a tree operation may leak the tree's nodes and values,
/// leaving the tree empty, but is memory-safe.
pub trait Observer<K, V> {
    /// Augmented state stored in each node.
    type State: Copy + PartialEq + Default;
    /// Set only by observers that maintain no state at all, such as `NoopObserver`: the tree then
    /// skips every augmented state update without calling `calculate` or `fold`. This is an
    /// explicit opt-in; an observer whose `State` is zero-sized keeps its callbacks, and any side
    /// effects they have, unless it sets this.
    const IS_NOOP: bool = false;
    /// Calculates the augmented state for a leaf node from its `(key, value)` items.
    fn calculate<'a>(items: impl Iterator<Item = (K, &'a V)> + Clone) -> Self::State
    where
        K: 'a,
        V: 'a;
    /// Combines the augmented states of two adjacent child subtrees, `left` and `right`, in their
    /// natural key order.
    fn fold(left: Self::State, right: Self::State) -> Self::State;
}

/// Default observer that maintains no augmented state (`State = ()`).
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopObserver;
impl<K, V> Observer<K, V> for NoopObserver {
    type State = ();
    const IS_NOOP: bool = true;
    fn calculate<'a>(_: impl Iterator<Item = (K, &'a V)> + Clone)
    where
        K: 'a,
        V: 'a,
    {
    }
    fn fold(_: (), _: ()) {}
}

/// Reason an insertion failed. The supplied value is dropped on failure so
/// `Result<(), InsertError>` stays 1 byte: returning a large value would need an `sret` pointer.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InsertError {
    /// Allocation failed, or the fixed eight-entry path would overflow.
    OutOfMemory,
    /// An entry with the same key already exists in the tree.
    DuplicateKey,
}

impl fmt::Display for InsertError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutOfMemory => f.write_str("out of memory or tree depth limit reached"),
            Self::DuplicateKey => f.write_str("duplicate key"),
        }
    }
}

impl core::error::Error for InsertError {}

/// A key and its slot: a custom type rather than a pair, for readability. The slot holds
/// the value in a leaf node and the child link in an intermediate node. `Item` has no `Drop` and
/// a leaf's value is held as `ManuallyDrop<V>`, so dropping a leaf item leaks its value: the owner
/// of a leaf item must extract the value, as `NodeRef::take_value` does.
#[repr(C)]
pub(super) struct Item<K, V> {
    pub key: K,
    pub slot: Slot<V>,
}
#[repr(C)]
pub(super) union Slot<V> {
    /// The child node's block, in an intermediate node.
    pub child: NonNull<()>,
    /// The owned value, in a leaf node.
    pub value: ManuallyDrop<V>,
}
impl<K, V> Item<K, V> {
    pub fn new(key: K, value: V) -> Self {
        Self { key, slot: Slot { value: ManuallyDrop::new(value) } }
    }
    pub fn branch(key: K, child: NonNull<()>) -> Self {
        Self { key, slot: Slot { child } }
    }
    /// # Safety
    /// This must be a leaf item whose value has not been moved out.
    #[cfg(test)]
    pub unsafe fn into_value(self) -> V {
        // SAFETY: The caller guarantees this is a leaf item whose owned value has not been moved
        // out.
        unsafe { ManuallyDrop::into_inner(self.slot.value) }
    }
}

/// Base cursor type that is just a convenience wrapper around a node, index pair.
#[derive(Clone, Copy)]
pub(super) struct Position<N> {
    pub node: Option<N>,
    pub index: u32,
}
impl<N> Default for Position<N> {
    fn default() -> Self {
        Self { node: None, index: 0 }
    }
}
// Compares the index first, then the node. Iteration compares against an end whose index is
// usually the MAX_VALUES sentinel or 0, so the per-item test is one index compare; the derived
// comparison would compare the nodes first.
impl<N: PartialEq> PartialEq for Position<N> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.index == other.index && self.node == other.node
    }
}
impl<N: Eq> Eq for Position<N> {}

const MAX_PATH: usize = 8;

/// Used to remember a path to a node. This allows for efficient upwards traversal, as parent
/// pointers are not otherwise stored in the nodes.
///
/// This implementation has a fixed maximum depth (`MAX_PATH`). If an operation would exceed this
/// depth, it must be detected and failed before it occurs.
pub(super) struct PathTracker<N: Copy> {
    // Safety invariant: `next <= nodes <= MAX_PATH as u32`, and `path[..nodes as usize]` are
    // initialized.
    nodes: u32,
    next: u32,
    path: [MaybeUninit<Position<N>>; MAX_PATH],
}
impl<N: Copy> Default for PathTracker<N> {
    fn default() -> Self {
        Self::new()
    }
}
impl<N: Copy> PathTracker<N> {
    pub const MAX_PATH: usize = MAX_PATH;
    #[inline]
    pub fn new() -> Self {
        Self { nodes: 0, next: 0, path: [const { MaybeUninit::uninit() }; MAX_PATH] }
    }
    #[inline]
    pub fn push(&mut self, position: Position<N>) {
        // Out of line so the panic setup stays off the hot callers; cold as it only runs on a bug.
        #[cold]
        #[inline(never)]
        fn path_overflow() -> ! {
            panic!("path overflow");
        }
        // `next` is read once: the write below would otherwise force a reload.
        let next = self.next;
        if (next as usize) >= MAX_PATH {
            path_overflow();
        }
        self.path[next as usize].write(position);
        let new_next = next + 1;
        self.next = new_next;
        self.nodes = new_next;
    }
    #[inline]
    pub fn try_pop(&mut self) -> Option<Position<N>> {
        // One compare: an empty path wraps to u32::MAX, and the proven `i < MAX_PATH` makes the
        // array access below check-free.
        let i = self.next.wrapping_sub(1);
        if i < MAX_PATH as u32 {
            self.next = i;
            // SAFETY: `push` initializes slot `i` before raising `nodes` above it, and `next`
            // never exceeds `nodes`. `self.next` was just set to `i`, which is the old `next`
            // minus one, so `i < old next <= nodes` and slot `i` is initialized. `Position<N>` is
            // `Copy`, so `assume_init` copies the value out and leaves slot `i` initialized for a
            // later `reset_path`.
            Some(unsafe { self.path[i as usize].assume_init() })
        } else {
            None
        }
    }
    #[inline]
    pub fn pop(&mut self) -> Position<N> {
        // Out of line so the panic setup stays off the hot callers; cold as it only runs on a bug.
        #[cold]
        #[inline(never)]
        fn missing_ancestor() -> ! {
            panic!("missing ancestor");
        }
        match self.try_pop() {
            Some(position) => position,
            None => missing_ancestor(),
        }
    }
    #[inline]
    pub fn is_full(&self) -> bool {
        self.nodes as usize == Self::MAX_PATH
    }
    /// Resets back to the start of the path, allowing it to be popped again.
    #[inline]
    pub fn reset_path(&mut self) {
        self.next = self.nodes;
    }
}

#[repr(C)]
struct Allocation {
    next: Option<NonNull<Allocation>>,
    size: usize,
}

/// Helper object for gathering all the allocations needed to perform an insert. Internally places
/// the allocations in an intrusively linked list until needed. Allocations must be registered, via
/// `reserve`, in the same order (i.e. size) that they are then retrieved with `take_next`. Unused
/// blocks are freed on drop.
pub(super) struct Allocations<'a, A: Allocator + ?Sized> {
    allocator: &'a mut A,
    // Safety invariant: `head` starts an acyclic list, linked through `Allocation::next`, of
    // distinct blocks that this queue exclusively owns. Each is a live allocation from `allocator`
    // of its recorded `size` (a power of two at least `size_of::<Allocation>()` and
    // `align_of::<Allocation>()`, to which the block is aligned), with an initialized `Allocation`
    // at its start. `tail` is the last entry (with `next == None`), and is `None` exactly when
    // `head` is.
    head: Option<NonNull<Allocation>>,
    tail: Option<NonNull<Allocation>>,
}
impl<'a, A: Allocator + ?Sized> Allocations<'a, A> {
    pub fn new(allocator: &'a mut A) -> Self {
        Self { allocator, head: None, tail: None }
    }
    /// Register another allocation. This will attempt the allocation and return false if it
    /// failed. The allocation is added to the internal list.
    #[must_use]
    pub fn reserve(&mut self, size: usize) -> bool {
        // This is a safe fn, so the `Allocation` header write below must be sound for every `size`:
        // a block is aligned to `size`, which satisfies `Allocation`'s alignment only if `size` is
        // a power of two at least `align_of::<Allocation>()`. Kept as a release assert because
        // soundness depends on it.
        assert!(
            size.is_power_of_two()
                && size >= size_of::<Allocation>()
                && size >= align_of::<Allocation>()
        );
        let Some(block) = self.allocator.allocate(size) else {
            core::hint::cold_path();
            return false;
        };
        let block = block.cast::<Allocation>();
        // SAFETY: The assert above guarantees `size` is a power of two covering `Allocation`'s
        // size and alignment. By `Allocator`'s contract, `block` is exclusively owned, valid for
        // `size` bytes, `size`-aligned, and overlaps no other live block, so it can hold an
        // `Allocation` header, is distinct from every queued entry, and appending it with
        // `next: None` keeps the list acyclic. By the queue's safety invariant, any existing
        // `tail` points to a live, exclusively owned `Allocation` in this queue.
        unsafe {
            block.as_ptr().write(Allocation { next: None, size });
            if let Some(tail) = self.tail {
                (*tail.as_ptr()).next = Some(block);
            } else {
                self.head = Some(block);
            }
        }
        self.tail = Some(block);
        true
    }
    /// Retrieves the next allocation in order. It is an error to call this if a matching reserve
    /// was not already performed.
    ///
    /// # Safety-usable invariant
    /// The returned pointer is a live, exclusively owned allocation of `size` bytes aligned to
    /// `size` from this queue's allocator, and is no longer tracked by the queue.
    #[must_use]
    pub fn take_next(&mut self, size: usize) -> NonNull<u8> {
        // Out of line so the panic setup stays off the hot callers; cold as it only runs on a bug.
        #[cold]
        #[inline(never)]
        fn missing_reservation() -> ! {
            panic!("insertion must reserve before modifying the tree");
        }
        // Out of line so the panic setup stays off the hot callers; cold as it only runs on a bug.
        #[cold]
        #[inline(never)]
        fn reservation_size_mismatch() -> ! {
            panic!("reservation size mismatch");
        }
        let Some(block) = self.head else { missing_reservation() };
        // SAFETY: By the queue's safety invariant, `block` is a live, exclusively owned allocation
        // starting with an initialized `Allocation` header.
        unsafe {
            if (*block.as_ptr()).size != size {
                reservation_size_mismatch();
            }
            self.head = (*block.as_ptr()).next;
        }
        if self.head.is_none() {
            self.tail = None;
        }
        block.cast()
    }
    /// Returns a block to this queue's allocator.
    ///
    /// # Safety
    /// As for `Allocator::deallocate`: `ptr` must be a live, exclusively owned block (no live
    /// references or concurrent accesses) returned by this queue's allocator for `size` bytes,
    /// must not be held by this queue, and must not be used or deallocated again.
    pub(super) unsafe fn deallocate(&mut self, size: usize, ptr: NonNull<u8>) {
        // SAFETY: The caller guarantees the block contract of `Allocator::deallocate` for
        // `self.allocator`.
        unsafe { self.allocator.deallocate(size, ptr) }
    }
    /// Ends the queue after a successful insert, in which every reservation was taken, so there is
    /// nothing for `drop` to free.
    pub(super) fn finish(self) {
        debug_assert!(self.head.is_none(), "an insertion left reservations untaken");
        core::mem::forget(self);
    }
}
impl<A: Allocator + ?Sized> Drop for Allocations<'_, A> {
    fn drop(&mut self) {
        // Free any remaining allocations.
        while let Some(block) = self.head {
            // SAFETY: By the queue's safety invariant, the remaining entries starting at `head`
            // form an acyclic list of distinct, live, exclusively owned allocations from
            // `self.allocator`, each with an initialized `Allocation` header recording its exact
            // `size`, so each block is deallocated exactly once.
            unsafe {
                let Allocation { next, size } = ptr::read(block.as_ptr());
                self.head = next;
                self.allocator.deallocate(size, block.cast());
            }
        }
    }
}

/// An internal consistency check: an assertion made only when `VALIDATE` is set, and compiled out
/// otherwise. Tests set `VALIDATE` to enable these checks in every build.
macro_rules! btree_check {
    ($validate:expr, $($args:tt)*) => {
        if $validate {
            assert!($($args)*);
        }
    };
}
pub(super) use btree_check;

#[cfg(test)]
mod tests {
    use super::*;
    use std::alloc::{self, Layout};
    use std::rc::Rc;

    #[derive(Default)]
    struct CountingAllocator {
        live: usize,
        fail: bool,
    }

    // SAFETY: Allocates power-of-two `size`-aligned blocks using the system allocator and
    // deallocates using the matching layout.
    unsafe impl Allocator for CountingAllocator {
        fn allocate(&mut self, size: usize) -> Option<NonNull<u8>> {
            if self.fail {
                return None;
            }
            let layout = Layout::from_size_align(size, size).unwrap();
            // SAFETY: `layout` has non-zero size and power-of-two alignment.
            let ptr = NonNull::new(unsafe { alloc::alloc(layout) })?;
            self.live += 1;
            Some(ptr)
        }

        /// # Safety
        /// As for `Allocator::deallocate`: `ptr` must be a live, exclusively owned block returned
        /// by `allocate(size)` on this allocator with the same `size`, with no live references or
        /// concurrent accesses, and must not be used or deallocated again.
        unsafe fn deallocate(&mut self, size: usize, ptr: NonNull<u8>) {
            let layout = Layout::from_size_align(size, size).unwrap();
            self.live -= 1;
            // SAFETY: The caller guarantees `ptr` is a live, exclusively owned block allocated
            // with `alloc::alloc(layout)` that will not be used or deallocated again.
            unsafe { alloc::dealloc(ptr.as_ptr(), layout) };
        }
    }

    #[test]
    fn path_tracker_push_pop_reset() {
        for mut tracker in [PathTracker::<u32>::new(), PathTracker::<u32>::default()] {
            assert!(!tracker.is_full());
            assert!(tracker.try_pop().is_none());

            for i in 0..PathTracker::<u32>::MAX_PATH as u32 {
                tracker.push(Position { node: Some(i), index: i * 10 });
            }
            assert!(tracker.is_full());

            for i in (0..PathTracker::<u32>::MAX_PATH as u32).rev() {
                let pos = tracker.pop();
                assert_eq!(pos.node, Some(i));
                assert_eq!(pos.index, i * 10);
            }
            assert!(tracker.try_pop().is_none());

            tracker.reset_path();
            assert!(tracker.is_full());
            for i in (0..PathTracker::<u32>::MAX_PATH as u32).rev() {
                let pos = tracker.try_pop().expect("reset path holds all pushed entries");
                assert_eq!(pos.node, Some(i));
                assert_eq!(pos.index, i * 10);
            }
            assert!(tracker.try_pop().is_none());
        }
    }

    #[test]
    #[should_panic(expected = "missing ancestor")]
    fn path_tracker_pop_empty_panics() {
        let mut tracker = PathTracker::<u32>::new();
        let _ = tracker.pop();
    }

    #[test]
    fn item_holds_value_or_child() {
        let rc = Rc::new(123u64);
        let item = Item::new(7u64, Rc::clone(&rc));
        assert_eq!(item.key, 7);
        assert_eq!(Rc::strong_count(&rc), 2);
        // SAFETY: `item` is a leaf item whose value has not been moved out.
        let value = unsafe { item.into_value() };
        assert_eq!(*value, 123);
        drop(value);
        assert_eq!(Rc::strong_count(&rc), 1);

        let target = NonNull::dangling();
        let branch: Item<u64, Rc<()>> = Item::branch(99, target);
        assert_eq!(branch.key, 99);
        // SAFETY: `branch` was constructed with `Item::branch`.
        assert_eq!(unsafe { branch.slot.child }, target);
    }

    #[test]
    fn allocations_take_in_reservation_order() {
        let mut alloc = CountingAllocator::default();
        let (p1, p2, p3);
        {
            let mut allocations = Allocations::new(&mut alloc);
            assert!(allocations.reserve(64));
            assert!(allocations.reserve(128));
            assert!(allocations.reserve(64));
            assert_eq!(allocations.allocator.live, 3);

            p1 = allocations.take_next(64);
            p2 = allocations.take_next(128);
            p3 = allocations.take_next(64);
        }
        assert_eq!(p1.addr().get() % 64, 0);
        assert_eq!(p2.addr().get() % 128, 0);
        assert_eq!(p3.addr().get() % 64, 0);
        assert_ne!(p1, p2);
        assert_ne!(p1, p3);
        assert_ne!(p2, p3);
        // SAFETY: By `take_next`'s safety-usable invariant, `p1`, `p2`, and `p3` are distinct,
        // live, exclusively owned allocations from `alloc` with their matching sizes, have no live
        // references, and are not used or deallocated again.
        unsafe {
            alloc.deallocate(64, p1);
            alloc.deallocate(128, p2);
            alloc.deallocate(64, p3);
        }
        assert_eq!(alloc.live, 0);
    }

    #[test]
    fn allocations_reserve_failure() {
        let mut alloc = CountingAllocator::default();
        {
            let mut allocations = Allocations::new(&mut alloc);
            assert!(allocations.reserve(64));
            allocations.allocator.fail = true;
            assert!(!allocations.reserve(128));
            assert_eq!(allocations.allocator.live, 1);
        }
        assert_eq!(alloc.live, 0);
    }

    #[test]
    fn allocations_deallocate_and_finish() {
        let mut alloc = CountingAllocator::default();
        let mut allocations = Allocations::new(&mut alloc);
        assert!(allocations.reserve(64));
        assert!(allocations.reserve(128));
        assert_eq!(allocations.allocator.live, 2);
        let first = allocations.take_next(64);
        let second = allocations.take_next(128);
        // SAFETY: By `take_next`'s safety-usable invariant, `first` is a live, exclusively owned
        // 64-byte allocation from `allocations`'s allocator that the queue no longer tracks. It
        // has no live references and is not used or deallocated again.
        unsafe { allocations.deallocate(64, first) };
        assert_eq!(allocations.allocator.live, 1);
        // SAFETY: As above for `second`, a 128-byte allocation.
        unsafe { allocations.deallocate(128, second) };
        assert_eq!(allocations.allocator.live, 0);
        // Every reservation was taken, so finishing leaves nothing to free.
        allocations.finish();
        assert_eq!(alloc.live, 0);
    }

    #[test]
    fn allocations_drop_frees_unused() {
        let mut alloc = CountingAllocator::default();
        {
            let mut allocations = Allocations::new(&mut alloc);
            assert!(allocations.reserve(64));
            assert!(allocations.reserve(128));
            assert!(allocations.reserve(256));
            assert_eq!(allocations.allocator.live, 3);
        }
        assert_eq!(alloc.live, 0);
    }

    #[test]
    #[should_panic(expected = "reservation size mismatch")]
    fn allocations_take_wrong_size_panics() {
        let mut alloc = CountingAllocator::default();
        let mut allocations = Allocations::new(&mut alloc);
        assert!(allocations.reserve(64));
        let _ = allocations.take_next(128);
    }

    #[test]
    #[should_panic(expected = "size.is_power_of_two()")]
    fn allocations_reserve_rejects_non_power_of_two() {
        let mut alloc = CountingAllocator::default();
        let mut allocations = Allocations::new(&mut alloc);
        let _ = allocations.reserve(24);
    }

    #[test]
    fn position_equality_compares_index_and_node() {
        fn assert_eq_impl<T: Eq>() {}
        assert_eq_impl::<Position<u32>>();

        let a = Position { node: Some(1u32), index: 2 };
        let a_dup = Position { node: Some(1u32), index: 2 };
        let diff_index = Position { node: Some(1u32), index: 3 };
        let diff_node = Position { node: Some(2u32), index: 2 };
        let none_same_index = Position { node: None, index: 2 };
        let none_dup = Position { node: None, index: 2 };

        assert!(a == a_dup);
        assert!(a != diff_index);
        assert!(a != diff_node);
        assert!(a != none_same_index);
        assert!(none_same_index == none_dup);
    }

    #[test]
    fn allocations_accept_unsized_allocators() {
        fn reserve_and_drop<A: Allocator + ?Sized>(a: &mut A) -> bool {
            Allocations::new(a).reserve(64)
        }

        let mut alloc = CountingAllocator::default();
        assert!(reserve_and_drop(&mut alloc));
        assert_eq!(alloc.live, 0);
    }
}
